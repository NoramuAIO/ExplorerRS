//! File selection, marquee selection, fast Win32 file transfers & deletes, Recycle Bin safe
//! operations, native Windows Quick Access pinning, Fluent 2 Properties & Access Denied modals,
//! context menu dispatch, and OLE drop handling.

use std::collections::HashSet;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use compact_str::CompactString;
use crossbeam_channel::{TryRecvError as CrossbeamTryRecvError, unbounded};
use explorer_core::{
    ClipboardIntent, ClipboardOp, SortColumn, SortDirection, TextKey, current_unix_epoch_s,
    default_settings_path, save_settings_atomic, sort_and_group_entries_by_key, tr,
};
use explorer_fs::{
    DropEffect, ExtId, FileEntry, Location, ShellOpKind, SystemClipboardOp,
    clear_clipboard_if_sequence, clipboard_sequence_number, create_new_custom_file,
    create_new_from_template, create_windows_shortcut, delete_recycle_bin_items_parallel,
    discover_new_item_templates, discover_shell_tools, download_remote_file_to_temp,
    empty_recycle_bin, extract_archive_all, extract_archive_entry_to_temp,
    extract_exe_path_from_command, fast_copy_paths_with_copy_label, fast_delete_permanent,
    fast_move_paths, find_most_recent_recycled_entry, format_remote_uri, has_clipboard_files,
    invoke_shell_item_verb, invoke_shell_item_verb_async, is_filesystem_parsing_name,
    is_supported_archive_ext, join_remote_path, launch_context_command, launch_with_shell_verb,
    local_utc_offset_secs, open_folder_as_admin, open_path_default_async,
    open_properties_dialog_async, open_shell_target_async, pin_to_windows_quick_access,
    read_clipboard_files, resolve_powershell_icon_spec, resolve_shortcut_target,
    resolve_terminal_icon_spec, restore_most_recent_recycled_path, restore_recycle_bin_item_fast,
    save_remote_password, set_file_read_only_hidden, stage_archive_entries_for_transfer,
    unpin_from_windows_quick_access, write_clipboard_files,
};
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, ClipboardItem, Context, Entity, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Point, StatefulInteractiveElement, Styled, Window, deferred, div, px,
    rgb, rgba,
};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

use crate::access_denied_modal::{
    AccessDeniedContext, AccessDeniedModalState, render_access_denied_modal,
};
use crate::file_list::{
    ContextMenuAction, ContextMenuState, DraggedEntries, ShellMenuRequestPayload,
    ShellPropertiesRequestPayload, UndoAction, filename_stem_selection_range, open_in_powershell,
    open_in_terminal, rgba_to_render_image, run_shell_menu_helper, spawn_shell_properties_helper,
    validate_windows_filename,
};
use crate::icons::{AppIcon, palette, render_tinted_badge};
use crate::properties_modal::{
    PropertiesModalCallbacks, PropertiesModalState, SizeProgress, compute_recursive_size,
    render_properties_modal,
};
use crate::remote_modal::{RemoteAuthCallbacks, render_remote_auth_modal};
use crate::sidebar::{collect_sidebar_snapshot, normalize_pin_key};

use super::{
    BusyOperationState, DeleteTarget, ExplorerWindow, PendingDeleteConfirmation, window_hwnd,
};

fn is_recycle_bin_location(loc: &Location) -> bool {
    matches!(
        loc,
        Location::Shell { parsing_name, .. }
            if parsing_name.eq_ignore_ascii_case("shell:RecycleBinFolder")
    )
}

impl ExplorerWindow {
    pub(super) fn active_location(&self) -> Option<Location> {
        self.pane_location(self.active_pane)
    }

    pub(super) fn selected_paths(&self) -> Vec<PathBuf> {
        let pane_idx = self.active_pane;
        let sel = self.pane_selection(pane_idx);
        if self.search_active {
            let hits = self.search_results.hits();
            return sel
                .into_iter()
                .filter_map(|idx| hits.get(idx).map(|h| h.path.clone()))
                .collect();
        }
        let Some(Location::Fs(dir)) = self.pane_location(pane_idx) else {
            return Vec::new();
        };
        let entries = self.pane_entries(pane_idx);
        sel.into_iter()
            .filter_map(|idx| entries.get(idx).map(|e| dir.join(e.name.as_str())))
            .collect()
    }

    pub(super) fn selected_archive_entries(&self) -> Option<(PathBuf, Vec<String>)> {
        let pane_idx = self.active_pane;
        if self.search_active {
            return None;
        }
        let Location::ZipArchive {
            archive_path,
            inner_dir,
        } = self.pane_location(pane_idx)?
        else {
            return None;
        };
        let sel = self.pane_selection(pane_idx);
        let entries = self.pane_entries(pane_idx);
        let inner_paths: Vec<String> = sel
            .into_iter()
            .filter_map(|idx| entries.get(idx))
            .map(|e| {
                if inner_dir.is_empty() {
                    e.name.to_string()
                } else {
                    format!("{inner_dir}/{}", e.name)
                }
            })
            .collect();
        if inner_paths.is_empty() {
            None
        } else {
            Some((archive_path, inner_paths))
        }
    }

    /// Synchronizes our lightweight cached clipboard state with the Windows system clipboard
    /// whenever `GetClipboardSequenceNumber()` changes, and returns whether pasteable file paths
    /// are currently available (from `ExplorerRS` or any external app such as Windows Explorer).
    pub(super) fn sync_system_clipboard_cache(&mut self) -> bool {
        let seq = clipboard_sequence_number();
        if seq != self.cached_clipboard_seq {
            self.cached_clipboard_seq = seq;
            self.cached_has_clipboard_files = has_clipboard_files();
            if self.clipboard_owned_seq != Some(seq) {
                self.clipboard_owned_seq = None;
                self.app_state.borrow_mut().set_clipboard(None);
                self.cached_external_cut_paths.clear();
                if self.cached_has_clipboard_files
                    && let Some(sys_files) = read_clipboard_files(None)
                    && sys_files.op == SystemClipboardOp::Cut
                {
                    self.cached_external_cut_paths = sys_files.paths.into_iter().collect();
                }
            }
        }
        self.cached_has_clipboard_files || self.app_state.borrow().clipboard().is_some()
    }

    /// Returns paths that should appear visually dimmed (items staged with Cut `Ctrl+X` in
    /// `ExplorerRS` or Windows Explorer, or currently in flight during a transfer).
    pub(super) fn dimmed_paths_snapshot(&self) -> Arc<HashSet<PathBuf>> {
        let mut set = self.active_transfer_paths.clone();
        set.extend(self.cached_external_cut_paths.iter().cloned());
        if let Some(intent) = self.app_state.borrow().clipboard()
            && intent.op == ClipboardOp::Cut
        {
            set.extend(intent.paths.iter().cloned());
        }
        Arc::new(set)
    }

    pub(super) fn sort_by_column_for_pane(
        &mut self,
        pane_idx: usize,
        col: SortColumn,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        self.active_pane = pane_idx;
        let (col, dir) = if pane_idx == 0 {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };
            if tab.sort_column == col {
                tab.sort_direction = match tab.sort_direction {
                    SortDirection::Ascending => SortDirection::Descending,
                    SortDirection::Descending => SortDirection::Ascending,
                };
            } else {
                tab.sort_column = col;
                tab.sort_direction = SortDirection::Ascending;
            }
            tab.clear_selection();
            (tab.sort_column, tab.sort_direction)
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            if p.tab.sort_column == col {
                p.tab.sort_direction = match p.tab.sort_direction {
                    SortDirection::Ascending => SortDirection::Descending,
                    SortDirection::Descending => SortDirection::Ascending,
                };
            } else {
                p.tab.sort_column = col;
                p.tab.sort_direction = SortDirection::Ascending;
            }
            p.tab.clear_selection();
            (p.tab.sort_column, p.tab.sort_direction)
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

    pub(super) fn clear_selection_for_pane(
        &mut self,
        pane_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        self.active_pane = pane_idx;
        self.file_list.context_menu = None;
        let fl = self.pane_file_list_mut(pane_idx);
        fl.selection_anchor = None;
        fl.typeahead.clear();
        let had_selection = self.clear_pane_selection(pane_idx);
        let focus = self.pane_file_list(pane_idx).focus_handle.clone();
        window.focus(&focus, cx);
        if had_selection {
            self.sync_preview(cx);
            self.sync_selection_size(window, cx);
        }
        cx.notify();
    }

    pub(super) fn handle_select_entry_for_pane(
        &mut self,
        pane_idx: usize,
        idx: usize,
        ctrl: bool,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        self.active_pane = pane_idx;
        self.file_list.context_menu = None;
        let focus = self.pane_file_list(pane_idx).focus_handle.clone();
        window.focus(&focus, cx);

        if shift {
            let anchor = self
                .pane_file_list(pane_idx)
                .selection_anchor
                .unwrap_or(idx);
            let (start, end) = if anchor <= idx {
                (anchor, idx)
            } else {
                (idx, anchor)
            };
            self.set_pane_selection(pane_idx, start..=end);
        } else if ctrl {
            let mut current = self.pane_selection(pane_idx);
            if let Some(pos) = current.iter().position(|&v| v == idx) {
                current.remove(pos);
            } else {
                current.push(idx);
            }
            self.set_pane_selection(pane_idx, current);
            self.pane_file_list_mut(pane_idx).selection_anchor = Some(idx);
        } else {
            self.set_pane_selection(pane_idx, std::iter::once(idx));
            self.pane_file_list_mut(pane_idx).selection_anchor = Some(idx);
        }
        self.sync_preview(cx);
        self.sync_selection_size(window, cx);
        cx.notify();
    }

    /// Updates a pane's live selection from a mouse rubber-band (marquee) drag gesture.
    pub(super) fn handle_marquee_select_for_pane(
        &mut self,
        pane_idx: usize,
        indices: Vec<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        self.active_pane = pane_idx;
        self.file_list.context_menu = None;
        if let Some(&first) = indices.first() {
            self.pane_file_list_mut(pane_idx).selection_anchor = Some(first);
        }
        self.set_pane_selection(pane_idx, indices);
        self.sync_preview(cx);
        self.sync_selection_size(window, cx);
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Dispatches opening entries across search hits, filesystem, archives, shortcuts, and virtual shell namespaces"
    )]
    pub(super) fn handle_open_index_for_pane(
        &mut self,
        pane_idx: usize,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        self.active_pane = pane_idx;
        if self.search_active {
            let Some(hit) = self.search_results.hits().get(idx).cloned() else {
                return;
            };
            if crate::windows_settings_search::is_windows_settings_uri(&hit.path) {
                let uri = hit.path.to_string_lossy().into_owned();
                let hwnd = window_hwnd(window);
                open_shell_target_async(uri, hwnd);
                return;
            }
            if hit.flags.is_dir() {
                self.navigate_pane(pane_idx, Location::Fs(hit.path), window, cx);
            } else if hit
                .path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(is_supported_archive_ext)
            {
                self.navigate_pane(
                    pane_idx,
                    Location::ZipArchive {
                        archive_path: hit.path,
                        inner_dir: CompactString::default(),
                    },
                    window,
                    cx,
                );
            } else if hit
                .path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
            {
                Self::open_shortcut_safe(hit.path, window, cx);
            } else {
                let hwnd = window_hwnd(window);
                open_path_default_async(hit.path, hwnd);
            }
            return;
        }
        let Some(entry) = self.pane_entries(pane_idx).get(idx).cloned() else {
            return;
        };
        let Some(loc) = self.pane_location(pane_idx) else {
            return;
        };
        match loc {
            Location::ThisPc | Location::Linux | Location::NetworkLocations => {}
            Location::Fs(dir) => {
                let target = dir.join(entry.name.as_str());
                if entry.flags.is_dir() {
                    self.navigate_pane(pane_idx, Location::Fs(target), window, cx);
                } else if self
                    .interner
                    .resolve(entry.ext_id)
                    .is_some_and(|ext| is_supported_archive_ext(ext.as_str()))
                {
                    self.navigate_pane(
                        pane_idx,
                        Location::ZipArchive {
                            archive_path: target,
                            inner_dir: CompactString::default(),
                        },
                        window,
                        cx,
                    );
                } else if self
                    .interner
                    .resolve(entry.ext_id)
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
                {
                    Self::open_shortcut_safe(target, window, cx);
                } else {
                    let hwnd = window_hwnd(window);
                    open_path_default_async(target, hwnd);
                }
            }
            Location::ZipArchive {
                archive_path,
                inner_dir,
            } => {
                let next_inner = if inner_dir.is_empty() {
                    entry.name
                } else {
                    compact_str::format_compact!("{inner_dir}/{}", entry.name)
                };
                if entry.flags.is_dir() {
                    self.navigate_pane(
                        pane_idx,
                        Location::ZipArchive {
                            archive_path,
                            inner_dir: next_inner,
                        },
                        window,
                        cx,
                    );
                } else {
                    let hwnd = window_hwnd(window);
                    let inner_owned = next_inner.to_string();
                    cx.background_executor()
                        .spawn(async move {
                            match extract_archive_entry_to_temp(&archive_path, &inner_owned) {
                                Ok(extracted) => open_path_default_async(extracted, hwnd),
                                Err(err) => {
                                    tracing::warn!(
                                        ?err,
                                        entry = %inner_owned,
                                        "failed to extract archive entry to open"
                                    );
                                }
                            }
                        })
                        .detach();
                }
            }
            Location::Shell {
                ref parsing_name, ..
            } => {
                // Inside Recycle Bin, Windows Explorer opens Properties instead of navigating into
                // raw `C:\$Recycle.Bin\S-1-5-...\ $R...` filesystem paths (which would expose
                // `$R...` / `$I...` internal NTFS names on click and on Back/Up navigation).
                if parsing_name.eq_ignore_ascii_case("shell:RecycleBinFolder") {
                    self.set_pane_selection(pane_idx, std::iter::once(idx));
                    self.open_properties_selected(window, cx);
                    return;
                }

                let Some(child_parsing) = self.pane_shell_parsing_at(pane_idx, idx) else {
                    return;
                };
                if child_parsing.is_empty() {
                    return;
                }
                if entry.flags.is_dir() {
                    if is_filesystem_parsing_name(&child_parsing) {
                        self.navigate_pane(
                            pane_idx,
                            Location::Fs(PathBuf::from(child_parsing)),
                            window,
                            cx,
                        );
                    } else {
                        self.navigate_pane(
                            pane_idx,
                            Location::Shell {
                                parsing_name: child_parsing,
                                display_name: entry.name,
                            },
                            window,
                            cx,
                        );
                    }
                } else {
                    let hwnd = window_hwnd(window);
                    open_shell_target_async(child_parsing, hwnd);
                }
            }
            Location::Remote {
                scheme,
                host,
                port,
                username,
                path,
            } => {
                let next_remote = join_remote_path(&path, entry.name.as_str());
                if entry.flags.is_dir() {
                    self.navigate_pane(
                        pane_idx,
                        Location::Remote {
                            scheme,
                            host,
                            port,
                            username,
                            path: CompactString::new(next_remote),
                        },
                        window,
                        cx,
                    );
                } else {
                    let hwnd = window_hwnd(window);
                    let _ = std::thread::Builder::new()
                        .name("explorer-remote-download".to_owned())
                        .spawn(move || {
                            match download_remote_file_to_temp(
                                scheme,
                                &host,
                                port,
                                username.as_deref().unwrap_or(""),
                                None,
                                &next_remote,
                            ) {
                                Ok(local) => open_path_default_async(local, hwnd),
                                Err(err) => {
                                    tracing::warn!(
                                        ?err,
                                        remote = %next_remote,
                                        "failed to download remote file"
                                    );
                                }
                            }
                        });
                }
            }
        }
    }

    /// Safely resolves a `.lnk` shortcut off the UI thread: navigates in-app when the target is a
    /// directory, or launches it via an async STA thread so `ShellExecuteExW` never pumps messages
    /// inside an active GPUI `Entity::update` borrow.
    fn open_shortcut_safe(lnk_path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let hwnd = window_hwnd(window);
        cx.spawn_in(window, async move |this, cx| {
            let dir_target = cx
                .background_executor()
                .spawn(async move {
                    let target_dir = resolve_shortcut_target(&lnk_path).filter(|p| p.is_dir());
                    (lnk_path, target_dir)
                })
                .await;
            match dir_target {
                (_, Some(dir)) => {
                    let _ = this.update_in(cx, |view, window, cx| {
                        view.navigate_active_tab(Location::Fs(dir), window, cx);
                    });
                }
                (lnk_path, None) => {
                    open_path_default_async(lnk_path, hwnd);
                }
            }
        })
        .detach();
    }

    pub(super) fn begin_inline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_active {
            return;
        }
        let pane_idx = self.active_pane;
        let Some(Location::Fs(_)) = self.pane_location(pane_idx) else {
            return;
        };
        let Some(idx) = self.pane_selection(pane_idx).first().copied() else {
            return;
        };
        let Some(entry) = self.pane_entries(pane_idx).get(idx) else {
            return;
        };
        let current_name = entry.name.to_string();
        let stem_range = filename_stem_selection_range(&current_name, entry.flags.is_dir());
        let fl = self.pane_file_list_mut(pane_idx);
        fl.renaming_index = Some(idx);
        fl.rename_error = None;
        fl.rename_input.update(cx, |input, cx| {
            input.set_value(current_name, window, cx);
            input.focus(window, cx);
            input.set_selected_range(stem_range, cx);
        });
        cx.notify();
    }

    pub(super) fn commit_inline_rename(
        &mut self,
        new_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.search_active {
            self.cancel_inline_rename(window, cx);
            return;
        }
        let pane_idx = self.active_pane;
        let Some(idx) = self.pane_file_list(pane_idx).renaming_index else {
            return;
        };
        if let Err(err) = validate_windows_filename(new_name) {
            self.pane_file_list_mut(pane_idx).rename_error = Some(err.to_text_key());
            cx.notify();
            return;
        }
        let Some(Location::Fs(dir)) = self.pane_location(pane_idx) else {
            self.cancel_inline_rename(window, cx);
            return;
        };
        let Some(entry) = self.pane_entries(pane_idx).get(idx).cloned() else {
            self.cancel_inline_rename(window, cx);
            return;
        };
        if entry.name.as_str() == new_name {
            self.cancel_inline_rename(window, cx);
            let focus = self.pane_file_list(pane_idx).focus_handle.clone();
            window.focus(&focus, cx);
            return;
        }

        let src = dir.join(entry.name.as_str());
        let dst = dir.join(new_name);
        let new_name_owned = new_name.to_owned();
        let hwnd = window_hwnd(window);
        let Some(worker) = self.services.shell_op_worker.clone() else {
            self.cancel_inline_rename(window, cx);
            return;
        };

        let fl = self.pane_file_list_mut(pane_idx);
        fl.renaming_index = None;
        fl.rename_error = None;
        let focus = fl.focus_handle.clone();
        window.focus(&focus, cx);

        cx.spawn_in(window, async move |this, cx| {
            let src_bg = src.clone();
            let dst_bg = dst.clone();
            let res = cx
                .background_executor()
                .spawn(async move {
                    if std::fs::rename(&src_bg, &dst_bg).is_ok() {
                        return Ok(());
                    }
                    worker.submit(
                        ShellOpKind::Rename {
                            src: src_bg,
                            new_name: new_name_owned,
                        },
                        hwnd,
                    )
                })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if let Err(err) = res {
                    tracing::warn!(?err, "inline rename failed");
                    if err.is_access_denied() {
                        view.access_denied_modal = Some(AccessDeniedModalState {
                            context: AccessDeniedContext::FileOperation {
                                path: src,
                                detail: err.to_string(),
                            },
                        });
                        cx.notify();
                    }
                    if view.pending_refresh {
                        view.pending_refresh = false;
                        view.refresh_active_tab(window, cx);
                    }
                } else {
                    view.file_list
                        .undo_stack
                        .push(UndoAction::Rename { from: src, to: dst });
                    view.pending_refresh = false;
                    view.refresh_active_tab(window, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn cancel_inline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let fl = self.pane_file_list_mut(pane_idx);
        if fl.renaming_index.is_some() || fl.rename_error.is_some() {
            fl.renaming_index = None;
            fl.rename_error = None;
            let had_pending = if pane_idx == 0 {
                std::mem::take(&mut self.pending_refresh)
            } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                std::mem::take(&mut p.pending_refresh)
            } else {
                false
            };
            if had_pending {
                self.refresh_active_tab(window, cx);
            } else {
                cx.notify();
            }
        }
    }

    pub(super) fn create_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let Some(Location::Fs(dir)) = self.pane_location(pane_idx) else {
            return;
        };
        let base_name = tr(self.locale, TextKey::NewFolder);
        let mut candidate = base_name.to_owned();
        let mut suffix = 2u32;
        while dir.join(&candidate).exists() {
            candidate = format!("{base_name} ({suffix})");
            suffix += 1;
        }
        let target = dir.join(&candidate);
        if let Err(err) = std::fs::create_dir(&target) {
            tracing::warn!(?err, path = %target.display(), "failed to create new folder");
            if err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(5) {
                self.access_denied_modal = Some(AccessDeniedModalState {
                    context: AccessDeniedContext::FileOperation {
                        path: target,
                        detail: err.to_string(),
                    },
                });
                cx.notify();
            }
            return;
        }

        let now_secs = i64::try_from(current_unix_epoch_s()).unwrap_or(0);
        let now_ns = now_secs.saturating_mul(1_000_000_000);
        let mut new_entries = (**self.pane_entries(pane_idx)).clone();
        new_entries.push(FileEntry {
            name: CompactString::from(candidate.as_str()),
            name_fold: CompactString::from(candidate.to_lowercase()),
            ext_id: explorer_fs::ExtId::NONE,
            size: 0,
            modified_ns: now_ns,
            created_ns: now_ns,
            flags: explorer_fs::EntryFlags::DIR,
        });
        let (col, dir_sort) = self.pane_sort(pane_idx);
        let group_by = self.pane_group_by(pane_idx);
        let interner = Arc::clone(&self.interner);
        sort_and_group_entries_by_key(
            &mut new_entries,
            |e| e,
            col,
            dir_sort,
            group_by,
            true,
            &interner,
            self.sort_seed,
            now_secs,
            local_utc_offset_secs(),
        );
        let created_idx = new_entries
            .iter()
            .position(|e| e.name.as_str() == candidate)
            .unwrap_or(0);
        *self.pane_entries_mut(pane_idx) = Arc::new(new_entries);
        self.set_pane_selection(pane_idx, std::iter::once(created_idx));
        self.begin_inline_rename(window, cx);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Dispatches Ctrl+Z undo for Rename, Move, and Recycle Bin restoration with elevated fallback"
    )]
    pub(super) fn undo_last_op(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.file_list.undo_stack.pop() else {
            return;
        };
        let worker = self.services.shell_op_worker.clone();
        let hwnd = window_hwnd(window);
        match action {
            UndoAction::Rename { from, to } => {
                let Some(orig_name) = from.file_name().map(|n| n.to_string_lossy().into_owned())
                else {
                    return;
                };
                cx.spawn_in(window, async move |this, cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            if std::fs::rename(&to, &from).is_ok() {
                                return Ok(());
                            }
                            if let Some(w) = worker {
                                w.submit(
                                    ShellOpKind::Rename {
                                        src: to,
                                        new_name: orig_name,
                                    },
                                    hwnd,
                                )
                            } else {
                                Ok(())
                            }
                        })
                        .await;
                    let _ = this.update_in(cx, |view, window, cx| {
                        if let Err(err) = res {
                            tracing::warn!(?err, "undo rename failed");
                        } else {
                            view.refresh_all_panes(window, cx);
                        }
                    });
                })
                .detach();
            }
            UndoAction::Move { moves } => {
                if moves.is_empty() {
                    return;
                }
                cx.spawn_in(window, async move |this, cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            for (orig_src, moved_dst) in moves {
                                let Some(orig_parent) = orig_src.parent() else {
                                    continue;
                                };
                                let fast =
                                    fast_move_paths(std::slice::from_ref(&moved_dst), orig_parent);
                                if !fast.fallback.is_empty()
                                    && let Some(ref w) = worker
                                {
                                    w.submit(
                                        ShellOpKind::Move {
                                            srcs: fast.fallback,
                                            dst_dir: orig_parent.to_path_buf(),
                                        },
                                        hwnd,
                                    )?;
                                }
                            }
                            Ok::<(), explorer_fs::FsError>(())
                        })
                        .await;
                    let _ = this.update_in(cx, |view, window, cx| {
                        if let Err(err) = res {
                            tracing::warn!(?err, "undo move failed");
                        } else {
                            view.refresh_all_panes(window, cx);
                        }
                    });
                })
                .detach();
            }
            UndoAction::Recycle { orig_paths } => {
                if orig_paths.is_empty() {
                    return;
                }
                cx.spawn_in(window, async move |this, cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            for orig in orig_paths {
                                match restore_most_recent_recycled_path(&orig) {
                                    Ok(Some(_)) => {}
                                    Ok(None) => {
                                        tracing::debug!(
                                            path = %orig.display(),
                                            "no matching Recycle Bin entry found for undo"
                                        );
                                    }
                                    Err(err) => {
                                        // Elevated / protected folders (e.g. System32): fall back
                                        // to Windows Shell `"undelete"` verb on the `$R` item so
                                        // UAC prompts cleanly and restores the original name.
                                        if let Some((r_path, _)) =
                                            find_most_recent_recycled_entry(&orig)
                                        {
                                            let parsing = r_path.to_string_lossy().into_owned();
                                            invoke_shell_item_verb(&parsing, "undelete", hwnd)?;
                                        } else {
                                            return Err(err);
                                        }
                                    }
                                }
                            }
                            Ok::<(), explorer_fs::FsError>(())
                        })
                        .await;
                    let _ = this.update_in(cx, |view, window, cx| {
                        if let Err(err) = res {
                            tracing::warn!(?err, "undo recycle failed");
                            if err.is_access_denied() {
                                view.access_denied_modal = Some(AccessDeniedModalState {
                                    context: AccessDeniedContext::FileOperation {
                                        path: PathBuf::from(r"C:\$Recycle.Bin"),
                                        detail: err.to_string(),
                                    },
                                });
                                cx.notify();
                            }
                        } else {
                            view.refresh_all_panes(window, cx);
                        }
                    });
                })
                .detach();
            }
        }
    }

    pub(super) fn copy_or_cut_selected(
        &mut self,
        op: ClipboardOp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((archive_path, inner_paths)) = self.selected_archive_entries() {
            if op != ClipboardOp::Copy {
                return;
            }
            let hwnd = window_hwnd(window);
            let total = inner_paths.len();
            let done = Arc::new(AtomicUsize::new(0));
            self.busy_op = Some(BusyOperationState {
                label_key: TextKey::ExtractingProgress,
                done: Arc::clone(&done),
                total,
            });
            cx.notify();
            cx.spawn_in(window, async move |this, cx| {
                let staged = cx
                    .background_executor()
                    .spawn(async move {
                        let res = stage_archive_entries_for_transfer(&archive_path, &inner_paths);
                        done.store(total, Ordering::Relaxed);
                        res
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    view.busy_op = None;
                    match staged {
                        Ok(paths) if !paths.is_empty() => {
                            match write_clipboard_files(&paths, SystemClipboardOp::Copy, hwnd) {
                                Ok(seq) => {
                                    view.clipboard_owned_seq = Some(seq);
                                    view.cached_clipboard_seq = seq;
                                    view.cached_has_clipboard_files = true;
                                    view.cached_external_cut_paths.clear();
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        ?err,
                                        "failed to publish staged archive entries to Windows clipboard"
                                    );
                                }
                            }
                            view.app_state
                                .borrow_mut()
                                .set_clipboard(Some(ClipboardIntent {
                                    op: ClipboardOp::Copy,
                                    paths,
                                }));
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::warn!(?err, "failed to extract archive entries for copy");
                        }
                    }
                    cx.notify();
                });
            })
            .detach();
            return;
        }

        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let sys_op = match op {
            ClipboardOp::Copy => SystemClipboardOp::Copy,
            ClipboardOp::Cut => SystemClipboardOp::Cut,
        };
        match write_clipboard_files(&paths, sys_op, window_hwnd(window)) {
            Ok(seq) => {
                self.clipboard_owned_seq = Some(seq);
                self.cached_clipboard_seq = seq;
                self.cached_has_clipboard_files = true;
                self.cached_external_cut_paths.clear();
            }
            Err(err) => {
                tracing::warn!(
                    ?err,
                    count = paths.len(),
                    "failed to publish selected files to Windows system clipboard"
                );
            }
        }
        self.app_state
            .borrow_mut()
            .set_clipboard(Some(ClipboardIntent { op, paths }));
        cx.notify();
    }

    pub(super) fn paste_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Location::Fs(dst_dir)) = self.active_location() else {
            return;
        };
        self.paste_clipboard_into(dst_dir, window, cx);
    }

    pub(super) fn paste_clipboard_into(
        &mut self,
        dst_dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let hwnd = window_hwnd(window);
        if let Some(sys_files) = read_clipboard_files(hwnd) {
            if sys_files.paths.is_empty() {
                return;
            }
            let is_copy = sys_files.op == SystemClipboardOp::Copy;
            if !is_copy {
                self.app_state.borrow_mut().set_clipboard(None);
                self.clipboard_owned_seq = None;
                self.cached_external_cut_paths.clear();
                clear_clipboard_if_sequence(sys_files.sequence, hwnd);
                self.cached_clipboard_seq = u32::MAX;
            }
            self.transfer_paths_to_folder(dst_dir, sys_files.paths, is_copy, window, cx);
            return;
        }

        // Only fall back to in-process clipboard intent if the system clipboard has not been
        // replaced by another app since we wrote it (e.g., if `OpenClipboard` failed earlier).
        if self.clipboard_owned_seq.is_some()
            && self.clipboard_owned_seq != Some(clipboard_sequence_number())
        {
            self.app_state.borrow_mut().set_clipboard(None);
            self.clipboard_owned_seq = None;
            return;
        }
        let Some(intent) = self.app_state.borrow().clipboard().cloned() else {
            return;
        };
        if intent.paths.is_empty() {
            return;
        }
        let is_copy = intent.op == ClipboardOp::Copy;
        if !is_copy {
            self.app_state.borrow_mut().set_clipboard(None);
        }
        self.transfer_paths_to_folder(dst_dir, intent.paths, is_copy, window, cx);
    }

    /// Dispatches an in-app drop of either regular filesystem paths or browsed archive entries
    /// (`.zip`, `.rar`, `.7z`, `.tar`) onto `dst_dir`.
    pub(super) fn handle_dropped_entries(
        &mut self,
        dst_dir: PathBuf,
        dragged: DraggedEntries,
        is_copy: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((archive_path, inner_paths)) = dragged.archive_source {
            let total = inner_paths.len();
            let done = Arc::new(AtomicUsize::new(0));
            self.busy_op = Some(BusyOperationState {
                label_key: TextKey::ExtractingProgress,
                done: Arc::clone(&done),
                total,
            });
            cx.notify();
            cx.spawn_in(window, async move |this, cx| {
                let staged = cx
                    .background_executor()
                    .spawn(async move {
                        let res = stage_archive_entries_for_transfer(&archive_path, &inner_paths);
                        done.store(total, Ordering::Relaxed);
                        res
                    })
                    .await;
                let _ = this.update_in(cx, |view, window, cx| {
                    view.busy_op = None;
                    match staged {
                        Ok(paths) if !paths.is_empty() => {
                            // Move staged temp items directly into destination folder (fast atomic
                            // rename on same volume, safe cross-volume fallback on different drive).
                            view.transfer_paths_to_folder(dst_dir, paths, false, window, cx);
                        }
                        Ok(_) => cx.notify(),
                        Err(err) => {
                            tracing::warn!(?err, "failed to extract dragged archive entries");
                            cx.notify();
                        }
                    }
                });
            })
            .detach();
        } else {
            self.transfer_paths_to_folder(dst_dir, dragged.paths, is_copy, window, cx);
        }
    }

    /// High-speed file/folder move or copy used by Paste, sidebar drops (Downloads, Videos,
    /// drives, Linux distros), subfolder drops, cross-pane drops, and external OLE drops.
    ///
    /// Dims in-flight items immediately, executes the fast Win32 path (`MoveFileExW` / `CopyFileW`)
    /// first, silently ignores no-op self-drops into the same parent folder, falls back to
    /// `IFileOperation` only for conflicts or cross-volume transfers, and surfaces our Fluent 2
    /// Access Denied modal on `ERROR_ACCESS_DENIED`.
    #[expect(
        clippy::too_many_lines,
        reason = "Orchestrates dimmed transfer state, fast Win32 batch move/copy, fallback IFileOperation, undo, and Access Denied modal"
    )]
    pub(super) fn transfer_paths_to_folder(
        &mut self,
        dst_dir: PathBuf,
        srcs: Vec<PathBuf>,
        is_copy: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if srcs.is_empty() {
            return;
        }
        let dst_key = normalize_pin_key(&dst_dir);
        let filtered: Vec<PathBuf> = srcs
            .into_iter()
            .filter(|src| {
                let src_key = normalize_pin_key(src);
                if dst_key == src_key || dst_key.starts_with(&format!("{src_key}\\")) {
                    return false;
                }
                if !is_copy
                    && let Some(parent) = src.parent()
                    && normalize_pin_key(parent) == dst_key
                {
                    // Same-folder move is a silent no-op (prevents phantom "same filename" popup).
                    return false;
                }
                true
            })
            .collect();
        if filtered.is_empty() {
            return;
        }

        let in_flight = filtered.clone();
        for p in &in_flight {
            self.active_transfer_paths.insert(p.clone());
        }
        cx.notify();

        let move_undo: Vec<(PathBuf, PathBuf)> = if is_copy {
            Vec::new()
        } else {
            filtered
                .iter()
                .filter_map(|src| {
                    src.file_name()
                        .map(|name| (src.clone(), dst_dir.join(name)))
                })
                .collect()
        };

        let worker = self.services.shell_op_worker.clone();
        let hwnd = window_hwnd(window);
        let copy_word = tr(self.locale, TextKey::CopySuffixWord);

        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let outcome = if is_copy {
                        fast_copy_paths_with_copy_label(&filtered, &dst_dir, copy_word)
                    } else {
                        fast_move_paths(&filtered, &dst_dir)
                    };

                    if outcome.fallback.is_empty() {
                        return (
                            Ok::<(), explorer_fs::FsError>(()),
                            outcome.succeeded > 0,
                            outcome.access_denied_path,
                        );
                    }

                    // If every remaining fallback item failed with Access Denied, surface our
                    // Fluent 2 Access Denied dialog directly instead of legacy white Shell UI.
                    if let Some(denied_path) = outcome.access_denied_path.clone()
                        && outcome.fallback.len() == 1
                    {
                        return (
                            Err(explorer_fs::FsError::Win32 {
                                api: if is_copy { "CopyFileW" } else { "MoveFileExW" },
                                code: 5,
                                path: Some(denied_path.clone()),
                            }),
                            outcome.succeeded > 0,
                            Some(denied_path),
                        );
                    }

                    let fallback_res = if let Some(w) = worker {
                        let op = if is_copy {
                            ShellOpKind::Copy {
                                srcs: outcome.fallback,
                                dst_dir,
                            }
                        } else {
                            ShellOpKind::Move {
                                srcs: outcome.fallback,
                                dst_dir,
                            }
                        };
                        w.submit(op, hwnd)
                    } else {
                        Ok(())
                    };
                    let any_changed = outcome.succeeded > 0 || fallback_res.is_ok();
                    (fallback_res, any_changed, outcome.access_denied_path)
                })
                .await;

            let _ = this.update_in(cx, |view, window, cx| {
                for p in &in_flight {
                    view.active_transfer_paths.remove(p);
                }
                let (res, any_changed, denied_hint) = result;
                if let Err(err) = res {
                    tracing::warn!(?err, "file transfer failed");
                    if err.is_access_denied() || denied_hint.is_some() {
                        let path = denied_hint
                            .or_else(|| in_flight.first().cloned())
                            .unwrap_or_default();
                        view.access_denied_modal = Some(AccessDeniedModalState {
                            context: AccessDeniedContext::FileOperation {
                                path,
                                detail: err.to_string(),
                            },
                        });
                    }
                } else if !move_undo.is_empty() {
                    view.file_list
                        .undo_stack
                        .push(UndoAction::Move { moves: move_undo });
                }
                if any_changed {
                    view.refresh_all_panes(window, cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_all_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.pane_count();
        for idx in 0..count {
            self.refresh_pane_background(idx, window, cx);
        }
    }

    pub(super) fn delete_selected(
        &mut self,
        permanent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane_idx = self.active_pane;
        if let Some(loc) = self.pane_location(pane_idx)
            && is_recycle_bin_location(&loc)
        {
            let sel = self.pane_selection(pane_idx);
            let entries = self.pane_entries(pane_idx);
            let items: Vec<(CompactString, String)> = sel
                .into_iter()
                .filter_map(|idx| {
                    let entry = entries.get(idx)?;
                    let parsing = self.pane_shell_parsing_at(pane_idx, idx)?;
                    Some((entry.name.clone(), parsing))
                })
                .collect();
            if items.is_empty() {
                return;
            }
            self.file_list.context_menu = None;
            let confirm_rb = self
                .app_state
                .borrow()
                .settings()
                .confirm_recycle_bin_delete;
            self.pending_delete = Some(PendingDeleteConfirmation {
                target: DeleteTarget::RecycleBinItems(items),
                permanent: true,
            });
            let focus = self.pane_file_list(pane_idx).focus_handle.clone();
            window.focus(&focus, cx);
            if confirm_rb {
                cx.notify();
            } else {
                self.execute_confirmed_delete(window, cx);
            }
            return;
        }

        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        self.file_list.context_menu = None;
        let confirm_recycle = self
            .app_state
            .borrow()
            .settings()
            .confirm_move_to_recycle_bin;
        self.pending_delete = Some(PendingDeleteConfirmation {
            target: DeleteTarget::FsPaths(paths),
            permanent,
        });
        let focus = self.pane_file_list(pane_idx).focus_handle.clone();
        window.focus(&focus, cx);
        if !permanent && !confirm_recycle {
            self.execute_confirmed_delete(window, cx);
        } else {
            cx.notify();
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Drives parallel Recycle Bin & filesystem deletion with live progress toast and instant UI removal"
    )]
    pub(super) fn execute_confirmed_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_delete.take() else {
            return;
        };

        let hwnd = window_hwnd(window);
        match pending.target {
            DeleteTarget::RecycleBinItems(items) => {
                let total = items.len();
                let parsing_names: Vec<String> = items.into_iter().map(|(_, p)| p).collect();
                let progress_done = Arc::new(AtomicUsize::new(0));
                self.busy_op = Some(BusyOperationState {
                    label_key: TextKey::DeletingProgress,
                    done: Arc::clone(&progress_done),
                    total,
                });
                cx.notify();

                let (done_tx, done_rx) = crossbeam_channel::bounded(1);
                let progress_bg = Arc::clone(&progress_done);
                let _ = std::thread::Builder::new()
                    .name("explorer-recycle-delete".to_owned())
                    .spawn(move || {
                        let outcome =
                            delete_recycle_bin_items_parallel(&parsing_names, &progress_bg, hwnd);
                        let _ = done_tx.send(outcome);
                    });

                cx.spawn_in(window, async move |this, cx| {
                    loop {
                        match done_rx.try_recv() {
                            Ok(outcome) => {
                                let _ = this.update_in(cx, |view, window, cx| {
                                    view.busy_op = None;
                                    if !outcome.deleted_parsing_names.is_empty() {
                                        let deleted_set: HashSet<String> =
                                            outcome.deleted_parsing_names.into_iter().collect();
                                        view.remove_shell_entries_by_parsing(&deleted_set);
                                    }
                                    if let Some(err) = outcome.first_error {
                                        tracing::warn!(
                                            ?err,
                                            failed = outcome.failed_count,
                                            "Recycle Bin permanent delete had errors"
                                        );
                                        if err.is_access_denied() {
                                            view.access_denied_modal =
                                                Some(AccessDeniedModalState {
                                                    context: AccessDeniedContext::FileOperation {
                                                        path: PathBuf::from(r"C:\$Recycle.Bin"),
                                                        detail: err.to_string(),
                                                    },
                                                });
                                        }
                                    }
                                    view.sync_preview(cx);
                                    view.sync_selection_size(window, cx);
                                    cx.notify();
                                });
                                break;
                            }
                            Err(CrossbeamTryRecvError::Empty) => {
                                let alive = this
                                    .update(cx, |_, cx| {
                                        cx.notify();
                                    })
                                    .is_ok();
                                if !alive {
                                    break;
                                }
                                cx.background_executor()
                                    .timer(Duration::from_millis(45))
                                    .await;
                            }
                            Err(CrossbeamTryRecvError::Disconnected) => {
                                let _ = this.update(cx, |view, cx| {
                                    view.busy_op = None;
                                    cx.notify();
                                });
                                break;
                            }
                        }
                    }
                })
                .detach();
            }
            DeleteTarget::FsPaths(paths) => {
                let total = paths.len();
                let progress_done = Arc::new(AtomicUsize::new(0));
                self.busy_op = Some(BusyOperationState {
                    label_key: TextKey::DeletingProgress,
                    done: Arc::clone(&progress_done),
                    total,
                });
                cx.notify();

                let worker = self.services.shell_op_worker.clone();
                let first_path = paths.first().cloned().unwrap_or_default();
                let undo_orig_paths = if pending.permanent {
                    Vec::new()
                } else {
                    paths.clone()
                };
                let permanent = pending.permanent;

                cx.spawn_in(window, async move |this, cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move {
                            if permanent {
                                let fast = fast_delete_permanent(&paths);
                                progress_done.store(fast.succeeded, Ordering::Relaxed);
                                if fast.fallback.is_empty() {
                                    return Ok::<(), explorer_fs::FsError>(());
                                }
                                if let Some(denied) = fast.access_denied_path {
                                    return Err(explorer_fs::FsError::Win32 {
                                        api: "DeleteFileW",
                                        code: 5,
                                        path: Some(denied),
                                    });
                                }
                                if let Some(w) = worker {
                                    return w.submit(
                                        ShellOpKind::DeletePermanent {
                                            paths: fast.fallback,
                                        },
                                        hwnd,
                                    );
                                }
                                return Ok(());
                            }
                            if let Some(w) = worker {
                                w.submit(ShellOpKind::Recycle { paths }, hwnd)
                            } else {
                                Ok(())
                            }
                        })
                        .await;
                    let _ = this.update_in(cx, |view, window, cx| {
                        view.busy_op = None;
                        if let Err(err) = res {
                            tracing::warn!(?err, "delete failed");
                            if err.is_access_denied() {
                                view.access_denied_modal = Some(AccessDeniedModalState {
                                    context: AccessDeniedContext::FileOperation {
                                        path: first_path,
                                        detail: err.to_string(),
                                    },
                                });
                            }
                        } else if !undo_orig_paths.is_empty() {
                            view.file_list.undo_stack.push(UndoAction::Recycle {
                                orig_paths: undo_orig_paths,
                            });
                        }
                        view.refresh_all_panes(window, cx);
                    });
                })
                .detach();
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Fluent 2 Delete Confirmation modal builds header, item summary pill, and action buttons with .occlude()"
    )]
    pub(super) fn render_delete_confirm_overlay(
        &self,
        entity: &Entity<Self>,
    ) -> Option<AnyElement> {
        let pending = self.pending_delete.as_ref()?;
        let theme = self.theme;
        let locale = self.locale;
        let (count, first_name) = match &pending.target {
            DeleteTarget::FsPaths(paths) => {
                let name = paths
                    .first()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .or_else(|| paths.first().map(|p| p.to_string_lossy().into_owned()))
                    .unwrap_or_default();
                (paths.len(), name)
            }
            DeleteTarget::RecycleBinItems(items) => {
                let name = items
                    .first()
                    .map(|(display, _)| display.to_string())
                    .unwrap_or_default();
                (items.len(), name)
            }
        };

        let (title_key, msg_key, confirm_key, accent_color) = if pending.permanent {
            (
                TextKey::DeleteConfirmTitlePermanent,
                TextKey::DeleteConfirmMessagePermanent,
                TextKey::DeleteConfirmButtonPermanent,
                theme.danger,
            )
        } else {
            (
                TextKey::DeleteConfirmTitleRecycle,
                TextKey::DeleteConfirmMessageRecycle,
                TextKey::DeleteConfirmButtonRecycle,
                palette::RECYCLE,
            )
        };

        let summary_text = if count <= 1 {
            first_name
        } else {
            format!(
                "{first_name} (+{} {})",
                count - 1,
                tr(locale, TextKey::StatusItems)
            )
        };

        let e_backdrop = entity.clone();
        let e_backdrop_r = entity.clone();
        let e_cancel = entity.clone();
        let e_confirm = entity.clone();

        let confirm_bg = if pending.permanent {
            theme.danger
        } else {
            theme.accent
        };
        let confirm_text_color = if pending.permanent || !theme.dwm_dark {
            0x00FF_FFFF
        } else {
            0x000F_172A
        };

        Some(
            deferred(
                div()
                    .id("delete-confirm-backdrop")
                    .occlude()
                    .absolute()
                    .inset_0()
                    .bg(rgba(0x0000_0088))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                        cx.stop_propagation();
                        e_backdrop_r.update(cx, |this, cx| {
                            this.pending_delete = None;
                            cx.notify();
                        });
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        e_backdrop.update(cx, |this, cx| {
                            this.pending_delete = None;
                            cx.notify();
                        });
                    })
                    .child(
                        div()
                            .id("delete-confirm-dialog")
                            .w(px(420.0))
                            .p(px(20.0))
                            .rounded(px(12.0))
                            .bg(rgb(theme.surface))
                            .border_1()
                            .border_color(rgb(theme.border))
                            .shadow_lg()
                            .flex()
                            .flex_col()
                            .gap(px(14.0))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(12.0))
                                    .child(render_tinted_badge(
                                        AppIcon::Trash,
                                        36.0,
                                        18.0,
                                        accent_color,
                                        theme.dwm_dark,
                                    ))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_semibold()
                                            .text_color(rgb(theme.text_primary))
                                            .child(tr(locale, title_key)),
                                    ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(theme.text_secondary))
                                    .child(tr(locale, msg_key)),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(px(7.0))
                                    .bg(theme.bg_input())
                                    .border_1()
                                    .border_color(rgb(theme.border_subtle))
                                    .text_xs()
                                    .font_medium()
                                    .text_color(rgb(theme.text_primary))
                                    .truncate()
                                    .child(summary_text),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .pt(px(4.0))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("delete-confirm-cancel")
                                            .px(px(14.0))
                                            .py(px(7.0))
                                            .rounded(px(7.0))
                                            .bg(theme.bg_card())
                                            .border_1()
                                            .border_color(rgb(theme.border))
                                            .text_xs()
                                            .font_medium()
                                            .text_color(rgb(theme.text_primary))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.bg_card_hover()))
                                            .on_click(move |_, _, cx| {
                                                e_cancel.update(cx, |this, cx| {
                                                    this.pending_delete = None;
                                                    cx.notify();
                                                });
                                            })
                                            .child(tr(locale, TextKey::AiCancel)),
                                    )
                                    .child(
                                        div()
                                            .id("delete-confirm-accept")
                                            .px(px(14.0))
                                            .py(px(7.0))
                                            .rounded(px(7.0))
                                            .bg(rgb(confirm_bg))
                                            .text_xs()
                                            .font_semibold()
                                            .text_color(rgb(confirm_text_color))
                                            .cursor_pointer()
                                            .on_click(move |_, window, cx| {
                                                e_confirm.update(cx, |this, cx| {
                                                    this.execute_confirmed_delete(window, cx);
                                                });
                                            })
                                            .child(tr(locale, confirm_key)),
                                    ),
                            ),
                    ),
            )
            .with_priority(3)
            .into_any_element(),
        )
    }

    pub(super) fn context_menu_pin_target(
        &self,
        menu: &ContextMenuState,
    ) -> Option<(PathBuf, bool)> {
        let pane_idx = self.active_pane;
        let folder_path = match menu.target_index {
            Some(idx) if self.search_active => {
                let hit = self.search_results.hits().get(idx)?;
                if !hit.flags.is_dir() {
                    return None;
                }
                hit.path.clone()
            }
            Some(idx) => {
                let entry = self.pane_entries(pane_idx).get(idx)?;
                if !entry.flags.is_dir() {
                    return None;
                }
                let Location::Fs(dir) = self.pane_location(pane_idx)? else {
                    return None;
                };
                dir.join(entry.name.as_str())
            }
            None => {
                let Location::Fs(dir) = self.pane_location(pane_idx)? else {
                    return None;
                };
                dir
            }
        };

        if self.sidebar.is_standard_quick_access(&folder_path) {
            return None;
        }
        let is_pinned = self.sidebar.is_pinned_folder(&folder_path);
        Some((folder_path, is_pinned))
    }

    /// Pins `path` to Quick Access if it is not already pinned (used when dragging a folder onto
    /// the Quick Access header in the sidebar).
    pub(super) fn pin_folder_if_unpinned(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.sidebar.is_standard_quick_access(&path) || self.sidebar.is_pinned_folder(&path) {
            return;
        }
        self.toggle_pin_folder(path, cx);
    }

    /// Pins or unpins `path` in Quick Access, persisting immediately to `settings.toml`, syncing
    /// with Windows 11 Quick Access via native `IContextMenu` (`pintohome` / `unpinfromhome`), and
    /// tracking explicitly unpinned Windows folders so they never silently reappear.
    pub(super) fn toggle_pin_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let key = normalize_pin_key(&path);
        let is_unc = path.to_string_lossy().starts_with(r"\\");
        let already_pinned = self.sidebar.is_pinned_folder(&path);

        let (
            next_pinned_folders,
            next_pinned_unc,
            next_unpinned_windows,
            settings_snapshot,
            win_sync_path,
        ) = {
            let mut state = self.app_state.borrow_mut();
            let settings = state.settings_mut();
            settings
                .pinned_folders
                .retain(|p| normalize_pin_key(p) != key);
            settings
                .pinned_unc_shares
                .retain(|p| normalize_pin_key(p) != key);
            settings
                .unpinned_windows_folders
                .retain(|p| normalize_pin_key(p) != key);

            if already_pinned {
                settings.unpinned_windows_folders.push(path.clone());
            } else if is_unc {
                settings.pinned_unc_shares.push(path.clone());
            } else {
                settings.pinned_folders.push(path.clone());
            }

            (
                settings.pinned_folders.clone(),
                settings.pinned_unc_shares.clone(),
                settings.unpinned_windows_folders.clone(),
                settings.clone(),
                path,
            )
        };

        if already_pinned {
            self.sidebar.remove_windows_pinned(&win_sync_path);
            cx.background_executor()
                .spawn(async move {
                    if let Err(err) = unpin_from_windows_quick_access(&win_sync_path) {
                        tracing::debug!(
                            ?err,
                            path = %win_sync_path.display(),
                            "failed to unpin folder from Windows Quick Access"
                        );
                    }
                })
                .detach();
        } else {
            cx.background_executor()
                .spawn(async move {
                    if let Err(err) = pin_to_windows_quick_access(&win_sync_path) {
                        tracing::debug!(
                            ?err,
                            path = %win_sync_path.display(),
                            "failed to sync folder pin to Windows Quick Access"
                        );
                    }
                })
                .detach();
        }

        if let Some(settings_path) = default_settings_path()
            && let Err(err) = save_settings_atomic(&settings_path, &settings_snapshot)
        {
            tracing::warn!(?err, "failed to persist pinned folders to settings.toml");
        }

        self.sidebar
            .set_pinned(next_pinned_folders, next_pinned_unc, next_unpinned_windows);
        cx.notify();
    }

    /// Opens the Fluent 2 Dark/Light Properties modal for the selected item(s) in the active pane
    /// (or the active folder itself when nothing is selected), computing recursive folder sizes,
    /// `.lnk` targets, and native icons off the UI thread.
    #[expect(
        clippy::too_many_lines,
        reason = "Opens Fluent 2 Properties modal with async icon, shortcut target, and live recursive folder size calculation"
    )]
    pub(super) fn open_properties_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let fs_paths = self.selected_paths();
        let hwnd = window_hwnd(window).unwrap_or(0);
        let dark_mode = self.theme.dwm_dark;

        // Open the REAL native Windows Properties sheet styled in Dark/Light mode via our isolated
        // `explorer-shell-helper.exe --properties` host for all local/UNC filesystem targets.
        let native_paths = if !fs_paths.is_empty() {
            Some(fs_paths.clone())
        } else if let Some(Location::Fs(dir)) = self.pane_location(pane_idx) {
            Some(vec![dir])
        } else {
            None
        };
        if let Some(paths) = native_paths {
            self.file_list.context_menu = None;
            cx.notify();
            let fallback_path = paths.first().cloned();
            let payload = ShellPropertiesRequestPayload {
                owner_hwnd: hwnd,
                paths,
                dark_mode,
            };
            cx.background_executor()
                .spawn(async move {
                    if let Err(err) = spawn_shell_properties_helper(&payload) {
                        tracing::warn!(%err, "dark properties helper failed, falling back");
                        if let Some(p) = fallback_path {
                            open_properties_dialog_async(p, (hwnd != 0).then_some(hwnd));
                        }
                    }
                })
                .detach();
            return;
        }

        let (modal_state, size_roots, icon_path, icon_shell, shortcut_path) = if !fs_paths
            .is_empty()
        {
            let state = PropertiesModalState::from_fs_paths(&fs_paths, self.locale);
            let roots = if state.calculating {
                fs_paths.clone()
            } else {
                Vec::new()
            };
            let single_path = (fs_paths.len() == 1).then(|| fs_paths[0].clone());
            let lnk = single_path
                .as_ref()
                .filter(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
                })
                .cloned();
            (state, roots, single_path, None, lnk)
        } else if let Some(loc) = self.pane_location(pane_idx) {
            match loc {
                Location::Fs(dir) => {
                    let single = vec![dir.clone()];
                    let state = PropertiesModalState::from_fs_paths(&single, self.locale);
                    (state, single, Some(dir), None, None)
                }
                Location::Shell {
                    display_name,
                    parsing_name,
                } => {
                    let first_idx = self.pane_selection(pane_idx).first().copied();
                    if let Some(idx) = first_idx
                        && let Some(entry) = self.pane_entries(pane_idx).get(idx)
                    {
                        let item_parsing = self.pane_shell_parsing_at(pane_idx, idx);
                        let state = PropertiesModalState::from_virtual_entry(
                            entry,
                            display_name.to_string(),
                            item_parsing.clone(),
                            self.locale,
                        );
                        (state, Vec::new(), None, item_parsing, None)
                    } else {
                        let pseudo = FileEntry {
                            name: display_name,
                            name_fold: CompactString::default(),
                            ext_id: explorer_fs::ExtId::NONE,
                            size: 0,
                            modified_ns: 0,
                            created_ns: 0,
                            flags: explorer_fs::EntryFlags::DIR,
                        };
                        let state = PropertiesModalState::from_virtual_entry(
                            &pseudo,
                            parsing_name.clone(),
                            Some(parsing_name.clone()),
                            self.locale,
                        );
                        (state, Vec::new(), None, Some(parsing_name), None)
                    }
                }
                Location::ZipArchive {
                    archive_path,
                    inner_dir,
                } => {
                    let first_idx = self.pane_selection(pane_idx).first().copied();
                    if let Some(idx) = first_idx
                        && let Some(entry) = self.pane_entries(pane_idx).get(idx)
                    {
                        let loc_str = if inner_dir.is_empty() {
                            archive_path.to_string_lossy().into_owned()
                        } else {
                            format!("{}\\{inner_dir}", archive_path.display())
                        };
                        let state = PropertiesModalState::from_virtual_entry(
                            entry,
                            loc_str,
                            None,
                            self.locale,
                        );
                        (state, Vec::new(), None, None, None)
                    } else {
                        let single = vec![archive_path.clone()];
                        let state = PropertiesModalState::from_fs_paths(&single, self.locale);
                        (state, Vec::new(), Some(archive_path), None, None)
                    }
                }
                Location::Remote {
                    scheme,
                    host,
                    port,
                    username,
                    path,
                } => {
                    let first_idx = self.pane_selection(pane_idx).first().copied();
                    let uri = format_remote_uri(
                        scheme,
                        &host,
                        port,
                        username.as_deref().unwrap_or(""),
                        &path,
                    );
                    if let Some(idx) = first_idx
                        && let Some(entry) = self.pane_entries(pane_idx).get(idx)
                    {
                        let state =
                            PropertiesModalState::from_virtual_entry(entry, uri, None, self.locale);
                        (state, Vec::new(), None, None, None)
                    } else {
                        return;
                    }
                }
                Location::ThisPc | Location::Linux | Location::NetworkLocations => return,
            }
        } else {
            return;
        };

        let cancel_flag = Arc::clone(&modal_state.cancel_flag);
        self.properties_modal = Some(modal_state);
        self.file_list.context_menu = None;
        cx.notify();

        if icon_path.is_some() || icon_shell.is_some() || shortcut_path.is_some() {
            let icon_cache = Arc::clone(&self.services.icon_cache);
            let interner = Arc::clone(&self.interner);
            let cancel_meta = Arc::clone(&cancel_flag);
            cx.spawn_in(window, async move |this, cx| {
                let (loaded_icon, loaded_target) = cx
                    .background_executor()
                    .spawn(async move {
                        let target = shortcut_path
                            .as_deref()
                            .and_then(resolve_shortcut_target)
                            .map(|p| p.to_string_lossy().into_owned());
                        let icon = if let Some(parsing) = icon_shell.as_deref() {
                            icon_cache.get_or_load_shell_icon(parsing).ok()
                        } else if let Some(path) = icon_path.as_deref() {
                            let is_dir = path.is_dir();
                            if is_dir {
                                icon_cache
                                    .get_or_load_ext_large(explorer_fs::ExtId::NONE, "", true)
                                    .ok()
                            } else {
                                icon_cache
                                    .get_or_load_path(path, explorer_fs::EntryFlags::EMPTY)
                                    .ok()
                                    .or_else(|| {
                                        let ext = path
                                            .extension()
                                            .and_then(|e| e.to_str())
                                            .unwrap_or_default();
                                        let ext_id = interner.intern(ext);
                                        icon_cache.get_or_load_ext_large(ext_id, ext, false).ok()
                                    })
                            }
                        } else {
                            None
                        };
                        (icon.and_then(|img| rgba_to_render_image(&img)), target)
                    })
                    .await;
                let _ = this.update(cx, |view, cx| {
                    if cancel_meta.load(Ordering::Acquire) {
                        return;
                    }
                    if let Some(modal) = view.properties_modal.as_mut() {
                        if let Some(img) = loaded_icon {
                            modal.icon = Some(img);
                        }
                        if let Some(t) = loaded_target {
                            modal.shortcut_target = Some(t);
                        }
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        if !size_roots.is_empty() {
            let (prog_tx, prog_rx) = unbounded::<SizeProgress>();
            let cancel_bg = Arc::clone(&cancel_flag);
            let _ = std::thread::Builder::new()
                .name("explorer-props-size".to_owned())
                .spawn(move || {
                    compute_recursive_size(size_roots, &cancel_bg, &prog_tx);
                });

            cx.spawn_in(window, async move |this, cx| {
                loop {
                    if cancel_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let mut latest = None;
                    let mut disconnected = false;
                    loop {
                        match prog_rx.try_recv() {
                            Ok(p) => latest = Some(p),
                            Err(CrossbeamTryRecvError::Empty) => break,
                            Err(CrossbeamTryRecvError::Disconnected) => {
                                disconnected = true;
                                break;
                            }
                        }
                    }
                    if let Some(progress) = latest {
                        let ok = this
                            .update(cx, |view, cx| {
                                if let Some(modal) = view.properties_modal.as_mut()
                                    && Arc::ptr_eq(&modal.cancel_flag, &cancel_flag)
                                {
                                    modal.total_bytes = progress.total_bytes;
                                    modal.file_count = progress.file_count;
                                    modal.folder_count = progress.folder_count;
                                    if progress.done {
                                        modal.calculating = false;
                                    }
                                    cx.notify();
                                }
                            })
                            .is_ok();
                        if !ok || progress.done {
                            break;
                        }
                    }
                    if disconnected {
                        let _ = this.update(cx, |view, cx| {
                            if let Some(modal) = view.properties_modal.as_mut()
                                && Arc::ptr_eq(&modal.cancel_flag, &cancel_flag)
                            {
                                modal.calculating = false;
                                cx.notify();
                            }
                        });
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(60))
                        .await;
                }
            })
            .detach();
        }
    }

    pub(super) fn render_properties_overlay(&self, entity: &Entity<Self>) -> Option<AnyElement> {
        let modal = self.properties_modal.as_ref()?;
        let e_close = entity.clone();
        let e_copy = entity.clone();
        let e_ro = entity.clone();
        let e_hid = entity.clone();
        let e_win = entity.clone();
        Some(render_properties_modal(
            modal,
            self.theme,
            self.locale,
            PropertiesModalCallbacks {
                on_close: Box::new(move |window, cx| {
                    e_close.update(cx, |this, cx| {
                        this.properties_modal = None;
                        let focus = this.pane_file_list(this.active_pane).focus_handle.clone();
                        window.focus(&focus, cx);
                        cx.notify();
                    });
                }),
                on_copy_location: Box::new(move |text, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    e_copy.update(cx, |this, cx| {
                        if let Some(m) = this.properties_modal.as_mut() {
                            m.copied_feedback = true;
                            cx.notify();
                        }
                    });
                }),
                on_toggle_read_only: Box::new(move |next_ro, window, cx| {
                    e_ro.update(cx, |this, cx| {
                        this.apply_properties_attributes(Some(next_ro), None, window, cx);
                    });
                }),
                on_toggle_hidden: Box::new(move |next_hid, window, cx| {
                    e_hid.update(cx, |this, cx| {
                        this.apply_properties_attributes(None, Some(next_hid), window, cx);
                    });
                }),
                on_open_windows_props: Box::new(move |window, cx| {
                    let hwnd = window_hwnd(window);
                    e_win.update(cx, |this, cx| {
                        if let Some(m) = this.properties_modal.take() {
                            if let Some(path) = m.full_path.clone() {
                                open_properties_dialog_async(path, hwnd);
                            } else if let Some(parsing) = m.shell_parsing_name.clone() {
                                invoke_shell_item_verb_async(
                                    parsing,
                                    "properties".to_owned(),
                                    hwnd,
                                );
                            }
                            cx.notify();
                        }
                    });
                }),
            },
        ))
    }

    pub(super) fn open_access_denied_for_pane(
        &mut self,
        pane_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Location::Fs(path)) = self.pane_location(pane_idx) else {
            return;
        };
        let hwnd = window_hwnd(window);
        cx.background_executor()
            .spawn(async move {
                if let Err(err) = open_folder_as_admin(&path, hwnd) {
                    tracing::warn!(?err, path = %path.display(), "elevated launch cancelled or failed");
                }
            })
            .detach();
    }

    pub(super) fn submit_remote_auth(
        &mut self,
        anonymous: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(modal) = self.remote_modal.take() else {
            return;
        };
        let (username, password) = if anonymous {
            (String::new(), "explorerrs@localhost".to_owned())
        } else {
            (
                self.remote_user_input.read(cx).value().trim().to_owned(),
                self.remote_pass_input.read(cx).value().to_string(),
            )
        };
        if !password.is_empty() {
            let _ =
                save_remote_password(modal.scheme, &modal.host, modal.port, &username, &password);
        }
        let dest = Location::Remote {
            scheme: modal.scheme,
            host: modal.host,
            port: modal.port,
            username: if username.is_empty() {
                None
            } else {
                Some(CompactString::new(username))
            },
            path: modal.path,
        };
        self.navigate_pane(modal.pane_idx, dest, window, cx);
    }

    pub(super) fn render_remote_auth_overlay(&self, entity: &Entity<Self>) -> Option<AnyElement> {
        let modal = self.remote_modal.as_ref()?;
        let e_close = entity.clone();
        let e_conn = entity.clone();
        let e_anon = entity.clone();
        Some(render_remote_auth_modal(
            modal,
            &self.remote_user_input,
            &self.remote_pass_input,
            self.theme,
            self.locale,
            RemoteAuthCallbacks {
                on_close: Box::new(move |_, cx| {
                    e_close.update(cx, |this, cx| {
                        this.remote_modal = None;
                        cx.notify();
                    });
                }),
                on_connect: Box::new(move |window, cx| {
                    e_conn.update(cx, |this, cx| {
                        this.submit_remote_auth(false, window, cx);
                    });
                }),
                on_connect_anonymous: Box::new(move |window, cx| {
                    e_anon.update(cx, |this, cx| {
                        this.submit_remote_auth(true, window, cx);
                    });
                }),
            },
        ))
    }

    pub(super) fn render_access_denied_overlay(&self, entity: &Entity<Self>) -> Option<AnyElement> {
        let modal = self.access_denied_modal.as_ref()?;
        let e_close = entity.clone();
        let e_elev = entity.clone();
        Some(render_access_denied_modal(
            modal,
            self.theme,
            self.locale,
            Box::new(move |_, cx| {
                e_close.update(cx, |this, cx| {
                    this.access_denied_modal = None;
                    cx.notify();
                });
            }),
            Box::new(move |window, cx| {
                let hwnd = window_hwnd(window);
                e_elev.update(cx, |this, cx| {
                    if let Some(m) = this.access_denied_modal.take() {
                        let folder = m.folder_path();
                        cx.background_executor()
                            .spawn(async move {
                                if let Err(err) = open_folder_as_admin(&folder, hwnd) {
                                    tracing::warn!(?err, "elevated ExplorerRS launch failed");
                                }
                            })
                            .detach();
                        cx.notify();
                    }
                });
            }),
        ))
    }

    fn apply_properties_attributes(
        &mut self,
        next_ro: Option<bool>,
        next_hid: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(modal) = self.properties_modal.as_mut() else {
            return;
        };
        let Some(path) = modal.full_path.clone() else {
            return;
        };
        let target_ro = next_ro.unwrap_or(modal.read_only);
        let target_hid = next_hid.unwrap_or(modal.hidden);
        match set_file_read_only_hidden(&path, target_ro, target_hid) {
            Ok(()) => {
                modal.read_only = target_ro;
                modal.hidden = target_hid;
                modal.attr_error = None;
                if next_hid.is_some() {
                    self.refresh_active_tab(window, cx);
                } else {
                    cx.notify();
                }
            }
            Err(err) => {
                modal.attr_error = Some(err.to_string());
                cx.notify();
            }
        }
    }

    pub(super) fn open_context_menu_for_pane(
        &mut self,
        pane_idx: usize,
        target_index: Option<usize>,
        pos: Point<Pixels>,
        shift_held: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
        self.active_pane = pane_idx;
        if let Some(idx) = target_index {
            let already_selected = self.pane_selection(pane_idx).contains(&idx);
            if !already_selected {
                self.handle_select_entry_for_pane(pane_idx, idx, false, false, window, cx);
            }
        }

        self.file_list.context_menu = Some(ContextMenuState {
            position: pos,
            target_index,
            shift_held,
            new_submenu_open: false,
        });
        self.prefetch_context_menu_icons(cx);
        cx.notify();
    }

    /// Asynchronously fetches real Windows application and file-type icons for discovered Shell
    /// tools, custom context menu commands, Terminal/PowerShell, and `New >` templates.
    fn prefetch_context_menu_icons(&mut self, cx: &mut Context<Self>) {
        if let Some(spec) = resolve_terminal_icon_spec() {
            self.render_caches
                .ensure_menu_icon_requested(spec.to_owned(), cx);
        }
        if let Some(spec) = resolve_powershell_icon_spec() {
            self.render_caches
                .ensure_menu_icon_requested(spec.to_owned(), cx);
        }
        for tool in discover_shell_tools() {
            if let Some(spec) = &tool.icon_spec {
                self.render_caches
                    .ensure_menu_icon_requested(spec.clone(), cx);
            }
        }
        let (custom_cmds, custom_new_exts): (Vec<String>, Vec<String>) = {
            let state = self.app_state.borrow();
            let cfg = &state.settings().context_menu;
            (
                cfg.custom_entries
                    .iter()
                    .filter(|e| e.enabled)
                    .filter_map(|e| extract_exe_path_from_command(&e.command))
                    .collect(),
                cfg.custom_new_entries
                    .iter()
                    .filter(|e| e.enabled)
                    .map(|e| e.extension.clone())
                    .collect(),
            )
        };
        for spec in custom_cmds {
            self.render_caches.ensure_menu_icon_requested(spec, cx);
        }
        self.render_caches
            .ensure_icon_requested(ExtId::NONE, None, true, cx);
        let lnk_id = self.interner.intern("lnk");
        self.render_caches
            .ensure_icon_requested(lnk_id, Some("lnk".to_owned()), false, cx);
        for tpl in discover_new_item_templates() {
            let clean = tpl.extension.trim_start_matches('.');
            if !clean.is_empty() {
                let ext_id = self.interner.intern(clean);
                self.render_caches
                    .ensure_icon_requested(ext_id, Some(clean.to_owned()), false, cx);
            }
        }
        for ext in custom_new_exts {
            let clean = ext.trim_start_matches('.');
            if !clean.is_empty() {
                let ext_id = self.interner.intern(clean);
                self.render_caches
                    .ensure_icon_requested(ext_id, Some(clean.to_owned()), false, cx);
            }
        }
    }

    fn invoke_windows_shell_menu(
        &self,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let hwnd = window_hwnd(window).unwrap_or(0);
        let scale = window.scale_factor();
        #[allow(clippy::cast_possible_truncation)]
        let mut pt = POINT {
            x: (f32::from(pos.x) * scale).round() as i32,
            y: (f32::from(pos.y) * scale).round() as i32,
        };
        #[expect(
            unsafe_code,
            reason = "Converting GPUI logical window-relative coordinates to physical screen coordinates"
        )]
        // SAFETY: `pt` is a stack-allocated `POINT`; `ClientToScreen` and `GetCursorPos` write into it.
        let converted = unsafe {
            (hwnd != 0 && ClientToScreen(HWND(hwnd as *mut c_void), &raw mut pt).as_bool())
                || GetCursorPos(&raw mut pt).is_ok()
        };
        if !converted {
            return;
        }
        let payload = ShellMenuRequestPayload {
            owner_hwnd: hwnd,
            screen_x: pt.x,
            screen_y: pt.y,
            paths,
            dark_mode: self.theme.dwm_dark,
        };
        cx.spawn_in(window, async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move {
                    run_shell_menu_helper(&payload);
                    collect_sidebar_snapshot()
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.sidebar.apply_snapshot(snap);
                cx.notify();
            });
        })
        .detach();
    }

    fn context_menu_target_folder(&self, menu: Option<&ContextMenuState>) -> Option<PathBuf> {
        let pane_idx = self.active_pane;
        if let Some(m) = menu
            && let Some(idx) = m.target_index
        {
            if self.search_active {
                let hit = self.search_results.hits().get(idx)?;
                return if hit.flags.is_dir() {
                    Some(hit.path.clone())
                } else {
                    hit.path.parent().map(std::path::Path::to_path_buf)
                };
            }
            if let Location::Fs(dir) = self.pane_location(pane_idx)?
                && let Some(entry) = self.pane_entries(pane_idx).get(idx)
            {
                return if entry.flags.is_dir() {
                    Some(dir.join(entry.name.as_str()))
                } else {
                    Some(dir)
                };
            }
        }
        self.current_fs_dir()
    }

    pub(super) fn context_menu_archive_target(
        &self,
        menu: Option<&ContextMenuState>,
    ) -> Option<PathBuf> {
        let pane_idx = self.active_pane;
        let idx = menu.and_then(|m| m.target_index)?;
        let path = if self.search_active {
            let hit = self.search_results.hits().get(idx)?;
            if hit.flags.is_dir() {
                return None;
            }
            hit.path.clone()
        } else {
            let Location::Fs(dir) = self.pane_location(pane_idx)? else {
                return None;
            };
            let entry = self.pane_entries(pane_idx).get(idx)?;
            if entry.flags.is_dir() {
                return None;
            }
            dir.join(entry.name.as_str())
        };
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(is_supported_archive_ext)
            .then_some(path)
    }

    fn context_menu_open_location(&self, menu: Option<&ContextMenuState>) -> Option<Location> {
        let pane_idx = self.active_pane;
        if let Some(folder) = self.context_menu_target_folder(menu) {
            return Some(Location::Fs(folder));
        }
        let loc = self.pane_location(pane_idx)?;
        if is_recycle_bin_location(&loc) {
            return None;
        }
        if matches!(loc, Location::Shell { .. })
            && let Some(idx) = menu.and_then(|m| m.target_index)
            && let Some(entry) = self.pane_entries(pane_idx).get(idx).cloned()
            && entry.flags.is_dir()
            && let Some(parsing) = self.pane_shell_parsing_at(pane_idx, idx)
            && !parsing.is_empty()
        {
            return Some(if is_filesystem_parsing_name(&parsing) {
                Location::Fs(PathBuf::from(parsing))
            } else {
                Location::Shell {
                    parsing_name: parsing,
                    display_name: entry.name,
                }
            });
        }
        None
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Dispatches all Windows 11-style context menu actions across filesystem, archives, and Recycle Bin"
    )]
    pub(super) fn handle_context_menu_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane_idx = self.active_pane;
        let menu = self.file_list.context_menu.take();
        cx.notify();

        match action {
            ContextMenuAction::Open => {
                let target_idx = menu
                    .and_then(|m| m.target_index)
                    .or_else(|| self.pane_selection(pane_idx).first().copied());
                if let Some(idx) = target_idx {
                    self.handle_open_index_for_pane(pane_idx, idx, window, cx);
                }
            }
            ContextMenuAction::RunAsAdmin => {
                if let Some(target) = self.selected_paths().into_iter().next() {
                    let hwnd = window_hwnd(window);
                    cx.background_executor()
                        .spawn(async move {
                            let _ = launch_with_shell_verb(&target, "runas", hwnd);
                        })
                        .detach();
                }
            }
            ContextMenuAction::RunAsDifferentUser => {
                if let Some(target) = self.selected_paths().into_iter().next() {
                    let hwnd = window_hwnd(window);
                    cx.background_executor()
                        .spawn(async move {
                            let _ = launch_with_shell_verb(&target, "runasuser", hwnd);
                        })
                        .detach();
                }
            }
            ContextMenuAction::CreateShortcut => {
                if let Some(target) = self.selected_paths().into_iter().next()
                    && let Some(parent) = target.parent()
                {
                    let stem = target.file_stem().map_or_else(
                        || "Shortcut".to_owned(),
                        |s| s.to_string_lossy().into_owned(),
                    );
                    let mut dst = parent.join(format!("{stem} - Shortcut.lnk"));
                    let mut idx = 2_u32;
                    while dst.exists() && idx < 1000 {
                        dst = parent.join(format!("{stem} - Shortcut ({idx}).lnk"));
                        idx += 1;
                    }
                    cx.spawn_in(window, async move |this, cx| {
                        let res = cx
                            .background_executor()
                            .spawn(async move { create_windows_shortcut(&target, &dst) })
                            .await;
                        let _ = this.update_in(cx, |view, window, cx| {
                            if let Err(err) = res {
                                tracing::warn!(?err, "failed to create Windows shortcut");
                            } else {
                                view.refresh_all_panes(window, cx);
                            }
                        });
                    })
                    .detach();
                }
            }
            ContextMenuAction::Undo => self.undo_last_op(window, cx),
            ContextMenuAction::OpenInPowerShell => {
                if let Some(dir) = self.context_menu_target_folder(menu.as_ref()).or_else(|| {
                    self.sidebar
                        .quick_access
                        .first()
                        .map(|(_, path)| path.clone())
                }) {
                    open_in_powershell(&dir);
                }
            }
            ContextMenuAction::ToggleNewSubmenu => {
                if let Some(mut m) = menu {
                    m.new_submenu_open = !m.new_submenu_open;
                    self.file_list.context_menu = Some(m);
                    cx.notify();
                }
            }
            ContextMenuAction::CreateNewTemplate(tpl_id) => {
                if tpl_id == "new:folder" {
                    self.create_new_folder(window, cx);
                } else if let Some(dir) = self.current_fs_dir()
                    && let Some(tpl) = discover_new_item_templates()
                        .iter()
                        .find(|t| t.id == tpl_id)
                        .cloned()
                {
                    self.create_new_item_and_rename(
                        &dir,
                        move |d| create_new_from_template(d, &tpl),
                        window,
                        cx,
                    );
                }
            }
            ContextMenuAction::CreateNewCustom { label, extension } => {
                if let Some(dir) = self.current_fs_dir() {
                    self.create_new_item_and_rename(
                        &dir,
                        move |d| create_new_custom_file(d, &label, &extension),
                        window,
                        cx,
                    );
                }
            }
            ContextMenuAction::RunDiscoveredTool(tool_id) => {
                if let Some(tool) = discover_shell_tools()
                    .iter()
                    .find(|t| t.id == tool_id)
                    .cloned()
                    && let Some(dir) = self.context_menu_target_folder(menu.as_ref())
                {
                    let target = self
                        .selected_paths()
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| dir.clone());
                    cx.background_executor()
                        .spawn(async move {
                            launch_context_command(&tool.command, &tool.args, &target, &dir);
                        })
                        .detach();
                }
            }
            ContextMenuAction::RunCustomCommand { command, args } => {
                if let Some(dir) = self.context_menu_target_folder(menu.as_ref()) {
                    let target = self
                        .selected_paths()
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| dir.clone());
                    cx.background_executor()
                        .spawn(async move {
                            launch_context_command(&command, &args, &target, &dir);
                        })
                        .detach();
                }
            }
            ContextMenuAction::OpenInNewTab => {
                if let Some(loc) = self.context_menu_open_location(menu.as_ref()) {
                    self.open_tab_at(loc, window, cx);
                }
            }
            ContextMenuAction::OpenInSplitPane => {
                if let Some(loc) = self.context_menu_open_location(menu.as_ref()) {
                    self.add_split_pane(loc, window, cx);
                }
            }
            ContextMenuAction::OpenFileLocation => {
                if let Some(idx) = menu.and_then(|m| m.target_index)
                    && let Some(hit) = self.search_results.hits().get(idx).cloned()
                    && let Some(parent) = hit.path.parent()
                {
                    self.navigate_active_tab(Location::Fs(parent.to_path_buf()), window, cx);
                }
            }
            ContextMenuAction::CopyPath => {
                let paths = self.selected_paths();
                if !paths.is_empty() {
                    let joined = paths
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join("\r\n");
                    cx.write_to_clipboard(ClipboardItem::new_string(joined));
                }
            }
            ContextMenuAction::ExtractHere => {
                if let Some(archive_path) = self.context_menu_archive_target(menu.as_ref())
                    && let Some(parent) = archive_path.parent()
                {
                    let stem = archive_path.file_stem().map_or_else(
                        || "Extracted".to_owned(),
                        |s| s.to_string_lossy().into_owned(),
                    );
                    let dest_dir = parent.join(stem);
                    cx.spawn_in(window, async move |this, cx| {
                        let res = cx
                            .background_executor()
                            .spawn(async move { extract_archive_all(&archive_path, &dest_dir) })
                            .await;
                        let _ = this.update_in(cx, |view, window, cx| {
                            if let Err(err) = res {
                                tracing::warn!(?err, "archive extraction failed");
                            } else {
                                view.refresh_active_tab(window, cx);
                            }
                        });
                    })
                    .detach();
                }
            }
            ContextMenuAction::Cut => self.copy_or_cut_selected(ClipboardOp::Cut, window, cx),
            ContextMenuAction::Copy => self.copy_or_cut_selected(ClipboardOp::Copy, window, cx),
            ContextMenuAction::Paste => {
                if let Some(dst_dir) = self.context_menu_target_folder(menu.as_ref()) {
                    self.paste_clipboard_into(dst_dir, window, cx);
                } else {
                    self.paste_clipboard(window, cx);
                }
            }
            ContextMenuAction::Rename => self.begin_inline_rename(window, cx),
            ContextMenuAction::Delete => self.delete_selected(false, window, cx),
            ContextMenuAction::DeletePermanent => self.delete_selected(true, window, cx),
            ContextMenuAction::RestoreItem => {
                if let Some(idx) = menu.and_then(|m| m.target_index)
                    && let Some(parsing) = self.pane_shell_parsing_at(pane_idx, idx)
                {
                    let hwnd = window_hwnd(window);
                    let parsing_for_rm = parsing.clone();
                    cx.spawn_in(window, async move |this, cx| {
                        let res = cx
                            .background_executor()
                            .spawn(async move {
                                if restore_recycle_bin_item_fast(&parsing).is_ok() {
                                    return Ok(());
                                }
                                invoke_shell_item_verb(&parsing, "undelete", hwnd)
                            })
                            .await;
                        let _ = this.update_in(cx, |view, window, cx| {
                            if let Err(err) = res {
                                tracing::warn!(?err, "failed to restore item from Recycle Bin");
                            } else {
                                let mut removed = HashSet::with_capacity(1);
                                removed.insert(parsing_for_rm);
                                view.remove_shell_entries_by_parsing(&removed);
                                view.sync_preview(cx);
                                view.sync_selection_size(window, cx);
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                }
            }
            ContextMenuAction::EmptyRecycleBin => {
                let hwnd = window_hwnd(window);
                let done = Arc::new(AtomicUsize::new(0));
                self.busy_op = Some(BusyOperationState {
                    label_key: TextKey::EmptyingRecycleBin,
                    done,
                    total: 0,
                });
                cx.notify();
                let (done_tx, done_rx) = crossbeam_channel::bounded(1);
                let _ = std::thread::Builder::new()
                    .name("explorer-empty-recycle".to_owned())
                    .spawn(move || {
                        let res = empty_recycle_bin(hwnd);
                        let _ = done_tx.send(res);
                    });
                cx.spawn_in(window, async move |this, cx| {
                    loop {
                        match done_rx.try_recv() {
                            Ok(res) => {
                                let _ = this.update_in(cx, |view, window, cx| {
                                    view.busy_op = None;
                                    if let Err(err) = res {
                                        tracing::warn!(?err, "failed to empty Recycle Bin");
                                    } else {
                                        view.clear_recycle_bin_panes();
                                        view.sync_preview(cx);
                                        view.sync_selection_size(window, cx);
                                    }
                                    cx.notify();
                                });
                                break;
                            }
                            Err(CrossbeamTryRecvError::Empty) => {
                                cx.background_executor()
                                    .timer(Duration::from_millis(60))
                                    .await;
                            }
                            Err(CrossbeamTryRecvError::Disconnected) => {
                                let _ = this.update(cx, |view, cx| {
                                    view.busy_op = None;
                                    cx.notify();
                                });
                                break;
                            }
                        }
                    }
                })
                .detach();
            }
            ContextMenuAction::OpenInTerminal => {
                if let Some(dir) = self.context_menu_target_folder(menu.as_ref()).or_else(|| {
                    self.sidebar
                        .quick_access
                        .first()
                        .map(|(_, path)| path.clone())
                }) {
                    open_in_terminal(&dir);
                }
            }
            ContextMenuAction::PinToggle => {
                if let Some(m) = menu.as_ref()
                    && let Some((folder_path, _)) = self.context_menu_pin_target(m)
                {
                    self.toggle_pin_folder(folder_path, cx);
                }
            }
            ContextMenuAction::AiOrganize => {
                let target_dir = self.context_menu_target_folder(menu.as_ref());
                self.open_ai_organizer_for(target_dir, cx);
            }
            ContextMenuAction::Properties => self.open_properties_selected(window, cx),
            ContextMenuAction::WindowsShellMenu => {
                if let Some(m) = menu {
                    self.invoke_windows_shell_menu(m.position, window, cx);
                }
            }
        }
    }

    fn create_new_item_and_rename<F>(
        &mut self,
        dir: &std::path::Path,
        creator: F,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce(&std::path::Path) -> Result<PathBuf, explorer_fs::FsError> + Send + 'static,
    {
        let pane_idx = self.active_pane;
        let created = match creator(dir) {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(?err, "failed to create new file from template");
                return;
            }
        };
        let Some(name_os) = created.file_name() else {
            self.refresh_all_panes(window, cx);
            return;
        };
        let name_str = name_os.to_string_lossy().into_owned();
        let is_dir = created.is_dir();
        let size = std::fs::metadata(&created).map_or(0, |m| m.len());
        let ext_id = if is_dir {
            explorer_fs::ExtId::NONE
        } else {
            created
                .extension()
                .and_then(|e| e.to_str())
                .map_or(explorer_fs::ExtId::NONE, |e| {
                    self.interner.intern(&e.to_ascii_lowercase())
                })
        };
        let now_secs = i64::try_from(current_unix_epoch_s()).unwrap_or(0);
        let now_ns = now_secs.saturating_mul(1_000_000_000);
        let entry = FileEntry {
            name: CompactString::new(&name_str),
            name_fold: CompactString::new(name_str.to_lowercase()),
            ext_id,
            size: if is_dir { 0 } else { size },
            modified_ns: now_ns,
            created_ns: now_ns,
            flags: if is_dir {
                explorer_fs::EntryFlags::DIR
            } else {
                explorer_fs::EntryFlags::EMPTY
            },
        };
        let (sort_col, sort_dir) = self.pane_sort(pane_idx);
        let group_by = self.pane_group_by(pane_idx);
        let mut new_entries = (*self.pane_entries(pane_idx)).as_ref().clone();
        new_entries.push(entry);
        sort_and_group_entries_by_key(
            &mut new_entries,
            |e| e,
            sort_col,
            sort_dir,
            group_by,
            true,
            &self.interner,
            self.sort_seed,
            now_secs,
            local_utc_offset_secs(),
        );
        let created_idx = new_entries
            .iter()
            .position(|e| e.name.as_str() == name_str)
            .unwrap_or(0);
        *self.pane_entries_mut(pane_idx) = Arc::new(new_entries);
        self.set_pane_selection(pane_idx, std::iter::once(created_idx));
        self.begin_inline_rename(window, cx);
    }

    pub(super) fn handle_ole_drop(
        &mut self,
        paths: Vec<PathBuf>,
        effect: DropEffect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Location::Fs(dst_dir)) = self.active_location() else {
            return;
        };
        if paths.is_empty() || effect == DropEffect::None {
            return;
        }
        let is_copy = effect != DropEffect::Move;
        self.transfer_paths_to_folder(dst_dir, paths, is_copy, window, cx);
    }
}
