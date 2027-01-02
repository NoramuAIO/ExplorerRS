//! Hybrid instant search scheduling, scope switching, and generation-gated hit streaming.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossbeam_channel::{TryRecvError as CrossbeamTryRecvError, unbounded};
use explorer_fs::Location;
use explorer_search::SearchHit;
use gpui_kit::{Context, Window};

use crate::toolbar::SearchScope;
use crate::windows_settings_search::search_windows_settings;

use super::ExplorerWindow;

impl ExplorerWindow {
    pub(super) fn clear_search_state(&mut self) {
        self.search_debounce_seq = self.search_debounce_seq.wrapping_add(1);
        self.search_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(cancel) = self.search_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.search_active = false;
        self.search_loading = false;
        self.search_results.clear();
    }

    pub(super) fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.clear_search_state();
        if let Some(tab) = self
            .app_state
            .borrow_mut()
            .window_mut(self.window_id)
            .and_then(|w| w.active_tab_mut())
        {
            tab.clear_selection();
        }
        self.sync_preview(cx);
        cx.notify();
    }

    pub(super) fn toggle_search_scope(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_scope = self.search_scope.toggle();
        if self.search_active {
            let query = self.search_input.read(cx).value().to_string();
            if query.trim().is_empty() {
                self.clear_search(cx);
            } else {
                self.start_search(query, window, cx);
            }
        } else {
            cx.notify();
        }
    }

    pub(super) fn schedule_search(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if query.trim().is_empty() {
            self.clear_search(cx);
            return;
        }
        self.search_debounce_seq = self.search_debounce_seq.wrapping_add(1);
        let seq = self.search_debounce_seq;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(25))
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if view.search_debounce_seq == seq {
                    view.start_search(query, window, cx);
                }
            });
        })
        .detach();
    }

    fn search_roots_for_scope(&self) -> Vec<PathBuf> {
        match self.search_scope {
            SearchScope::ActiveFolder => match self.active_location() {
                Some(Location::Fs(path)) => vec![path],
                Some(Location::Linux) => self
                    .sidebar
                    .wsl_distros
                    .iter()
                    .map(|d| d.unc_root.clone())
                    .collect(),
                Some(Location::ThisPc) => {
                    let mut roots = Vec::new();
                    for (_, path) in &self.sidebar.quick_access {
                        if !roots.contains(path) {
                            roots.push(path.clone());
                        }
                    }
                    for path in &self.sidebar.pinned_folders {
                        if !roots.contains(path) {
                            roots.push(path.clone());
                        }
                    }
                    for drive in &self.sidebar.drives {
                        if !roots.contains(&drive.root) {
                            roots.push(drive.root.clone());
                        }
                    }
                    roots
                }
                _ => Vec::new(),
            },
            SearchScope::PinnedFolders => {
                let mut roots = Vec::new();
                for (_, path) in &self.sidebar.quick_access {
                    if !roots.contains(path) {
                        roots.push(path.clone());
                    }
                }
                for path in &self.sidebar.pinned_folders {
                    if !roots.contains(path) {
                        roots.push(path.clone());
                    }
                }
                for path in &self.sidebar.pinned_unc_shares {
                    if !roots.contains(path) {
                        roots.push(path.clone());
                    }
                }
                roots
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Spawns parallel multi-root search workers and streams live-sorted hits into the UI"
    )]
    pub(super) fn start_search(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let roots = self.search_roots_for_scope();
        let generation = self.search_gen.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(prev) = self.search_cancel.take() {
            prev.store(true, Ordering::Release);
        }

        if let Some(tab) = self
            .app_state
            .borrow_mut()
            .window_mut(self.window_id)
            .and_then(|w| w.active_tab_mut())
        {
            tab.clear_selection();
        }
        self.file_list.selection_anchor = None;
        self.file_list.context_menu = None;
        self.search_active = true;
        self.search_results.begin_generation(generation);

        // Immediately inject matching Windows 11 Settings pages (`ms-settings:*`) so the user can
        // search Windows Settings alongside local files — even from This PC or virtual locations.
        for settings_hit in search_windows_settings(&query, self.locale) {
            self.search_results
                .push_if_current(generation, settings_hit);
        }
        self.search_results.sort_by_score_desc();

        if roots.is_empty() {
            self.search_loading = false;
            cx.notify();
            return;
        }

        self.search_loading = true;
        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Some(Arc::clone(&cancel));
        let (hit_tx, hit_rx) = unbounded::<SearchHit>();
        let coordinator = Arc::clone(&self.services.search_coordinator);
        let driver_cancel = Arc::clone(&cancel);

        if let Err(err) = std::thread::Builder::new()
            .name(format!("explorer-search-driver-{generation}"))
            .spawn(move || {
                let mut handles = Vec::with_capacity(roots.len());
                for root in roots {
                    if driver_cancel.load(Ordering::Acquire) {
                        break;
                    }
                    handles.push(coordinator.start_search_with_cancel(
                        &query,
                        &root,
                        hit_tx.clone(),
                        Arc::clone(&driver_cancel),
                    ));
                }
                drop(hit_tx);
                for handle in handles {
                    let _ = handle.wait();
                }
            })
        {
            tracing::warn!(?err, generation, "failed to spawn search driver thread");
        }

        cx.spawn_in(window, async move |this, cx| {
            loop {
                let mut batch = Vec::new();
                while let Ok(hit) = hit_rx.try_recv() {
                    batch.push(hit);
                    if batch.len() >= 128 {
                        break;
                    }
                }
                let disconnected = batch.is_empty()
                    && matches!(hit_rx.try_recv(), Err(CrossbeamTryRecvError::Disconnected));

                if !batch.is_empty() || disconnected {
                    let update_res = this.update(cx, |view, cx| {
                        if view.search_gen.load(Ordering::Acquire) != generation {
                            return true;
                        }
                        let mut changed = false;
                        for hit in batch {
                            if view.search_results.push_if_current(generation, hit) {
                                changed = true;
                            }
                        }
                        if changed || disconnected {
                            view.search_results.sort_by_score_desc();
                        }
                        if disconnected {
                            view.search_loading = false;
                        }
                        if changed || disconnected {
                            cx.notify();
                        }
                        false
                    });
                    let superseded = update_res.unwrap_or(true);
                    if superseded || disconnected {
                        break;
                    }
                } else {
                    let superseded = this
                        .update(cx, |view, _| {
                            view.search_gen.load(Ordering::Acquire) != generation
                        })
                        .unwrap_or(true);
                    if superseded {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(16))
                        .await;
                }
            }
        })
        .detach();
        cx.notify();
    }
}
