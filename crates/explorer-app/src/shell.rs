//! Root GPUI `ExplorerWindow` shell combining titlebar, toolbar, sidebar, content pane, and
//! status bar.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use crossbeam_channel::{Sender, TryRecvError as CrossbeamTryRecvError, unbounded};
use explorer_core::{
    AppState, ClipboardIntent, ClipboardOp, CloseTabOutcome, Locale, RightDrawer, SortColumn,
    SortDirection, TextKey, ViewMode, WindowId, detect_system_locale, format_bytes, sort_entries,
    tr,
};
use explorer_fs::{
    DirChunk, DirWatcher, DropEffect, DropSink, DropTargetRegistration, ExtInterner, FileEntry,
    IconCache, Location, OleDragDropBridge, ReadOptions, ShellOpKind, ShellOpWorker,
    ThumbnailCache, WatchEvent, list_zip_dir, open_path_default, open_properties_dialog,
    stream_directory,
};
use explorer_search::{SearchBackend, SearchCoordinator, SearchHit};
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext, Context, Entity, FocusHandle, InteractiveElement,
    IntoElement, ParentElement, Pixels, Point, Render, StatefulInteractiveElement, Styled,
    Subscription, Task, TaskExt, WeakEntity, Window, WindowBackgroundAppearance, div, px, relative,
    rgb,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

use crate::file_list::{
    CancelInlineEdit, ContextMenuAction, ContextMenuState, CopySelected, CutSelected,
    DeletePermanentSelected, DeleteSelected, FileListCallbacks, FileListRenderProps, FileListState,
    NewFolder, OpenProperties, OpenSelected, PasteClipboard, RenameSelected, SelectAll,
    ShellMenuRequestPayload, UndoAction, UndoFileOp, filename_stem_selection_range,
    find_vscode_executable, open_in_terminal, open_in_vscode, render_context_menu_overlay,
    render_file_list, spawn_shell_menu_helper, validate_windows_filename,
};
use crate::ipc::{IpcCommand, IpcServer};
use crate::preview_drawer::{PreviewState, render_preview_drawer};
use crate::sidebar::{SidebarState, render_sidebar};
use crate::status_bar::render_status_bar;
use crate::theme::FluentTheme;
use crate::titlebar::{
    CloseTab, FocusAddressBar, FocusSearch, NavigateBack, NavigateForward, NavigateUp, NewTab,
    NewWindow, NextTab, Refresh, TitlebarCallbacks, ToggleAiOrganizer, TogglePreview,
    render_titlebar,
};
use crate::toolbar::{
    SearchScope, ToolbarCallbacks, ToolbarProps, location_display_string, parse_address_input,
    render_toolbar,
};
use crate::win32_chrome::apply_mica_alt_to_window;

/// Shared application-wide caches and background shell operation worker.
#[derive(Clone)]
pub struct SharedServices {
    /// Byte-bounded Win32 extension icon cache.
    pub icon_cache: Arc<IconCache>,
    /// Byte-bounded cloud-safe Win32 thumbnail cache.
    pub thumbnail_cache: Arc<ThumbnailCache>,
    /// Shared extension interner so all windows share one `ExtId` namespace for `IconCache`.
    pub interner: Arc<ExtInterner>,
    /// Dedicated STA `IFileOperation` worker thread.
    pub shell_op_worker: Option<Arc<ShellOpWorker>>,
    /// Shared hybrid search coordinator and 8 MB hot memory index.
    pub search_coordinator: Arc<SearchCoordinator>,
}

/// Generation-gated accumulator for streaming [`SearchHit`] results.
pub(crate) struct SearchResultsBuffer {
    active_generation: u64,
    hits: Arc<Vec<SearchHit>>,
}

impl SearchResultsBuffer {
    pub(crate) fn new() -> Self {
        Self {
            active_generation: 0,
            hits: Arc::new(Vec::new()),
        }
    }

    pub(crate) fn begin_generation(&mut self, generation: u64) {
        self.active_generation = generation;
        Arc::make_mut(&mut self.hits).clear();
    }

    pub(crate) fn clear(&mut self) {
        self.active_generation = 0;
        Arc::make_mut(&mut self.hits).clear();
    }

    pub(crate) fn push_if_current(&mut self, generation: u64, hit: SearchHit) -> bool {
        if generation != self.active_generation {
            return false;
        }
        Arc::make_mut(&mut self.hits).push(hit);
        true
    }

    pub(crate) fn sort_by_score_desc(&mut self) {
        Arc::make_mut(&mut self.hits)
            .sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    }

    pub(crate) fn hits(&self) -> &Arc<Vec<SearchHit>> {
        &self.hits
    }
}

/// Registry mapping open [`WindowId`]s to their GPUI window handle and weak view entity.
pub type WindowRegistry =
    Rc<RefCell<HashMap<WindowId, (AnyWindowHandle, WeakEntity<ExplorerWindow>)>>>;

/// Opens a new top-level `ExplorerWindow` for `window_id` sharing `app_state`.
pub fn open_explorer_window(
    app_state: Rc<RefCell<AppState>>,
    registry: WindowRegistry,
    services: SharedServices,
    window_id: WindowId,
    cx: &mut App,
) -> Task<anyhow::Result<(AnyWindowHandle, Entity<ExplorerWindow>)>> {
    let theme_pref = app_state.borrow().settings().theme;
    let active_theme = FluentTheme::for_preference(theme_pref);
    let mut options = gpui_kit::component::TitleBar::window_options();
    options.window_background = WindowBackgroundAppearance::MicaBackdrop;

    gpui_kit::open_window(options, cx, move |window, cx| {
        if let Err(err) = apply_mica_alt_to_window(window, active_theme.dwm_dark) {
            tracing::debug!(?err, "failed to apply Mica Alt chrome");
        }

        let reg_for_view = Rc::clone(&registry);
        let entity = cx.new(|cx| {
            ExplorerWindow::new(window_id, app_state, reg_for_view, services, window, cx)
        });
        registry.borrow_mut().insert(
            window_id,
            (Window::window_handle(window), entity.downgrade()),
        );
        entity
    })
}

/// Spawns an application-scoped IPC listener independent of any individual window lifetime.
pub fn spawn_ipc_listener(
    server: IpcServer,
    app_state: Rc<RefCell<AppState>>,
    registry: WindowRegistry,
    services: SharedServices,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        loop {
            match server.receiver().try_recv() {
                Ok(cmd) => {
                    cx.update(|cx| {
                        dispatch_ipc_command(cmd, &app_state, &registry, &services, cx);
                    });
                }
                Err(TryRecvError::Empty) => {
                    cx.background_executor()
                        .timer(Duration::from_millis(100))
                        .await;
                }
                Err(TryRecvError::Disconnected) => break,
            }
        }
    })
    .detach();
}

fn dispatch_ipc_command(
    cmd: IpcCommand,
    app_state: &Rc<RefCell<AppState>>,
    registry: &WindowRegistry,
    services: &SharedServices,
    cx: &mut App,
) {
    match cmd {
        IpcCommand::OpenTab { path } => {
            let loc = path.map_or(Location::ThisPc, Location::Fs);
            let target_id = {
                let state = app_state.borrow();
                state
                    .focused_window()
                    .map(explorer_core::WindowState::id)
                    .or_else(|| state.windows().first().map(explorer_core::WindowState::id))
            };
            let target_entry = target_id.and_then(|id| registry.borrow().get(&id).cloned());
            if let Some((handle, weak_view)) = target_entry {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = weak_view.update(cx, |view, cx| {
                        view.open_tab_at(loc, window, cx);
                    });
                    window.activate_window();
                });
            } else {
                let new_win_id = app_state.borrow_mut().open_window(loc);
                open_explorer_window(
                    Rc::clone(app_state),
                    Rc::clone(registry),
                    services.clone(),
                    new_win_id,
                    cx,
                )
                .detach_and_log_err(cx);
            }
        }
        IpcCommand::OpenWindow { path } => {
            let loc = path.map_or(Location::ThisPc, Location::Fs);
            let new_win_id = app_state.borrow_mut().open_window(loc);
            open_explorer_window(
                Rc::clone(app_state),
                Rc::clone(registry),
                services.clone(),
                new_win_id,
                cx,
            )
            .detach_and_log_err(cx);
        }
    }
}

enum OleDropEvent {
    DragOver(bool),
    Drop(Vec<PathBuf>, DropEffect),
}

struct WindowDropSink {
    tx: Sender<OleDropEvent>,
}

impl DropSink for WindowDropSink {
    fn on_drag_over(&self, active: bool) {
        let _ = self.tx.send(OleDropEvent::DragOver(active));
    }

    fn on_drop(&self, paths: Vec<PathBuf>, effect: DropEffect) {
        let _ = self.tx.send(OleDropEvent::Drop(paths, effect));
    }
}

fn window_hwnd(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

/// Main `ExplorerRS` window view owning tab chrome, directory streaming, and file watcher state.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent UI lifecycle flags on ExplorerWindow"
)]
pub struct ExplorerWindow {
    window_id: WindowId,
    app_state: Rc<RefCell<AppState>>,
    registry: WindowRegistry,
    services: SharedServices,
    entries: Arc<Vec<FileEntry>>,
    interner: Arc<ExtInterner>,
    watcher: Option<DirWatcher>,
    scan_gen: Arc<AtomicU64>,
    is_loading: bool,
    load_error: Option<String>,
    pending_refresh: bool,
    sidebar: SidebarState,
    pub(crate) file_list: FileListState,
    pub(crate) preview: PreviewState,
    _drop_target: Option<DropTargetRegistration>,
    has_vscode: bool,
    theme: FluentTheme,
    locale: Locale,
    address_editing: bool,
    address_input: Entity<InputState>,
    search_input: Entity<InputState>,
    search_scope: SearchScope,
    search_active: bool,
    search_loading: bool,
    search_debounce_seq: u64,
    search_gen: Arc<AtomicU64>,
    search_results: SearchResultsBuffer,
    search_cancel: Option<Arc<AtomicBool>>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Drop for ExplorerWindow {
    fn drop(&mut self) {
        if let Ok(mut reg) = self.registry.try_borrow_mut() {
            reg.remove(&self.window_id);
        }
        if let Ok(mut state) = self.app_state.try_borrow_mut() {
            let _ = state.close_window(self.window_id);
        }
    }
}

impl ExplorerWindow {
    /// Constructs a new [`ExplorerWindow`] and starts loading its initial active tab.
    #[expect(
        clippy::too_many_lines,
        reason = "Initializes window state, inputs, OLE drop target, and action listeners"
    )]
    pub fn new(
        window_id: WindowId,
        app_state: Rc<RefCell<AppState>>,
        registry: WindowRegistry,
        services: SharedServices,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (locale, theme_pref, pinned_unc_shares) = {
            let state = app_state.borrow();
            let settings = state.settings();
            let locale = settings.locale.unwrap_or_else(detect_system_locale);
            (locale, settings.theme, settings.pinned_unc_shares.clone())
        };

        let address_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(locale, TextKey::AddressBarPlaceholder))
                .clean_on_escape()
        });
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(locale, TextKey::SearchPlaceholder))
                .clean_on_escape()
        });
        let rename_input = cx.new(|cx| InputState::new(window, cx).clean_on_escape());

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &address_input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let raw = input.read(cx).value().to_string();
                    let dest = parse_address_input(&raw);
                    this.address_editing = false;
                    this.navigate_active_tab(dest, window, cx);
                }
                InputEvent::Blur => {
                    this.address_editing = false;
                    cx.notify();
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &rename_input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let new_name = input.read(cx).value().to_string();
                    this.commit_inline_rename(&new_name, window, cx);
                }
                InputEvent::Blur => {
                    this.cancel_inline_rename(window, cx);
                }
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &search_input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let query = input.read(cx).value().to_string();
                    this.schedule_search(query, window, cx);
                }
                InputEvent::PressEnter { .. } => {
                    let query = input.read(cx).value().to_string();
                    if query.trim().is_empty() {
                        this.clear_search(cx);
                    } else {
                        this.search_debounce_seq = this.search_debounce_seq.wrapping_add(1);
                        this.start_search(query, window, cx);
                    }
                }
                _ => {}
            },
        ));

        let entity_weak = cx.entity().downgrade();
        subscriptions.push(window.observe_window_appearance(move |window, cx| {
            let _ = entity_weak.update(cx, |this, cx| {
                this.refresh_theme(window, cx);
            });
        }));

        let (drop_tx, drop_rx) = crossbeam_channel::bounded::<OleDropEvent>(16);
        let drop_target = window_hwnd(window).and_then(|hwnd| {
            match OleDragDropBridge::register_drop_target(
                hwnd,
                Arc::new(WindowDropSink { tx: drop_tx }),
            ) {
                Ok(reg) => Some(reg),
                Err(err) => {
                    tracing::warn!(?err, "failed to register OLE drop target");
                    None
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            loop {
                match drop_rx.try_recv() {
                    Ok(ev) => {
                        let _ = this.update_in(cx, |view, window, cx| match ev {
                            OleDropEvent::DragOver(active) => {
                                if view.file_list.drop_highlight != active {
                                    view.file_list.drop_highlight = active;
                                    cx.notify();
                                }
                            }
                            OleDropEvent::Drop(paths, effect) => {
                                view.file_list.drop_highlight = false;
                                view.handle_ole_drop(paths, effect, window, cx);
                            }
                        });
                    }
                    Err(CrossbeamTryRecvError::Empty) => {
                        cx.background_executor()
                            .timer(Duration::from_millis(32))
                            .await;
                    }
                    Err(CrossbeamTryRecvError::Disconnected) => break,
                }
            }
        })
        .detach();

        let file_list = FileListState::new(
            Arc::clone(&services.icon_cache),
            Arc::clone(&services.thumbnail_cache),
            rename_input,
            cx.focus_handle(),
        );

        let interner = Arc::clone(&services.interner);
        let mut shell = Self {
            window_id,
            app_state,
            registry,
            services,
            entries: Arc::new(Vec::new()),
            interner,
            watcher: None,
            scan_gen: Arc::new(AtomicU64::new(0)),
            is_loading: false,
            load_error: None,
            pending_refresh: false,
            sidebar: SidebarState::load(pinned_unc_shares),
            file_list,
            preview: PreviewState::new(),
            _drop_target: drop_target,
            has_vscode: find_vscode_executable().is_some(),
            theme: FluentTheme::for_preference(theme_pref),
            locale,
            address_editing: false,
            address_input,
            search_input,
            search_scope: SearchScope::ActiveFolder,
            search_active: false,
            search_loading: false,
            search_debounce_seq: 0,
            search_gen: Arc::new(AtomicU64::new(0)),
            search_results: SearchResultsBuffer::new(),
            search_cancel: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };

        window.focus(&shell.focus_handle, cx);
        shell.start_directory_load(window, cx);

        shell
    }

    /// Returns the active directory scan generation counter for stale-task cancellation.
    #[must_use]
    pub fn active_generation(&self) -> u64 {
        self.scan_gen.load(Ordering::Acquire)
    }

    fn open_tab_at(&mut self, loc: Location, window: &mut Window, cx: &mut Context<Self>) {
        let opened = {
            let mut state = self.app_state.borrow_mut();
            state.open_tab_in_window(self.window_id, loc).is_ok()
        };
        if opened {
            self.address_editing = false;
            self.start_directory_load(window, cx);
        }
    }

    fn refresh_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pref = self.app_state.borrow().settings().theme;
        let next = FluentTheme::for_preference(pref);
        if next != self.theme {
            self.theme = next;
            if let Err(err) = apply_mica_alt_to_window(window, next.dwm_dark) {
                tracing::debug!(?err, "failed to update Mica Alt dark mode");
            }
            cx.notify();
        }
    }

    fn navigate_active_tab(&mut self, dest: Location, window: &mut Window, cx: &mut Context<Self>) {
        let changed = {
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
        };
        if changed {
            self.address_editing = false;
            self.start_directory_load(window, cx);
        } else {
            cx.notify();
        }
    }

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let changed = {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
                .is_some_and(explorer_core::TabState::go_back)
        };
        if changed {
            self.address_editing = false;
            self.start_directory_load(window, cx);
        }
    }

    fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let changed = {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
                .is_some_and(explorer_core::TabState::go_forward)
        };
        if changed {
            self.address_editing = false;
            self.start_directory_load(window, cx);
        }
    }

    fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let changed = {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
                .is_some_and(explorer_core::TabState::go_up)
        };
        if changed {
            self.address_editing = false;
            self.start_directory_load(window, cx);
        }
    }

    fn refresh_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_active_tab_inner(false, window, cx);
    }

    fn refresh_active_tab_background(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let preserve_search = self.search_active;
        self.refresh_active_tab_inner(preserve_search, window, cx);
    }

    fn refresh_active_tab_inner(
        &mut self,
        preserve_search: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        {
            let mut state = self.app_state.borrow_mut();
            if let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            {
                tab.next_generation();
            }
        }
        self.start_directory_load_inner(preserve_search, window, cx);
    }

    fn activate_tab(
        &mut self,
        tab_id: explorer_core::TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ok = {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .is_some_and(|w| w.activate_tab(tab_id).is_ok())
        };
        if ok {
            self.address_editing = false;
            self.start_directory_load(window, cx);
        }
    }

    fn close_tab(
        &mut self,
        tab_id: explorer_core::TabId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                self.address_editing = false;
                self.start_directory_load(window, cx);
            }
            Err(err) => {
                tracing::debug!(?err, "failed to close tab");
            }
        }
    }

    fn open_new_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ok = {
            let mut state = self.app_state.borrow_mut();
            state
                .open_tab_in_window(self.window_id, Location::ThisPc)
                .is_ok()
        };
        if ok {
            self.address_editing = false;
            self.start_directory_load(window, cx);
        }
    }

    fn begin_address_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current_text = {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .map(|t| location_display_string(t.location(), self.locale))
                .unwrap_or_default()
        };
        self.address_editing = true;
        self.address_input.update(cx, |input, cx| {
            input.set_value(current_text, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn cycle_sort(&mut self, cx: &mut Context<Self>) {
        let (col, dir) = {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };
            if tab.sort_direction == SortDirection::Ascending {
                tab.sort_direction = SortDirection::Descending;
            } else {
                tab.sort_direction = SortDirection::Ascending;
                tab.sort_column = match tab.sort_column {
                    SortColumn::Name => SortColumn::Modified,
                    SortColumn::Modified => SortColumn::Kind,
                    SortColumn::Kind => SortColumn::Size,
                    SortColumn::Size => SortColumn::Name,
                };
            }
            tab.clear_selection();
            (tab.sort_column, tab.sort_direction)
        };
        self.file_list.selection_anchor = None;
        self.file_list.renaming_index = None;
        self.file_list.rename_error = None;
        self.file_list.context_menu = None;
        let entries = Arc::make_mut(&mut self.entries);
        sort_entries(entries, col, dir, true, &self.interner);
        self.sync_preview(cx);
        cx.notify();
    }

    fn cycle_view_mode(&mut self, cx: &mut Context<Self>) {
        {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };
            tab.view_mode = match tab.view_mode {
                ViewMode::Details => ViewMode::List,
                ViewMode::List => ViewMode::LargeIcons,
                ViewMode::LargeIcons => ViewMode::Details,
            };
        }
        cx.notify();
    }

    fn toggle_drawer(&mut self, drawer: RightDrawer, cx: &mut Context<Self>) {
        {
            let mut state = self.app_state.borrow_mut();
            if let Some(win) = state.window_mut(self.window_id) {
                win.toggle_drawer(drawer);
            }
        }
        self.sync_preview(cx);
        cx.notify();
    }

    fn sync_preview(&mut self, cx: &mut Context<Self>) {
        let (is_preview_open, location, first_selected) = {
            let state = self.app_state.borrow();
            let Some(win) = state.window(self.window_id) else {
                return;
            };
            let is_preview_open = win.right_drawer() == RightDrawer::Preview;
            let Some(tab) = win.active_tab() else {
                return;
            };
            (
                is_preview_open,
                tab.location().clone(),
                tab.selection().first().copied(),
            )
        };

        if !is_preview_open {
            self.preview.clear();
            return;
        }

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
                name_fold: compact_str::CompactString::default(),
                ext_id,
                size: hit.size,
                modified_ns: hit.modified_ns,
                created_ns: hit.modified_ns,
                flags: hit.flags,
            };
            self.preview.request_preview(
                hit.path,
                entry,
                Arc::clone(&self.services.thumbnail_cache),
                cx,
            );
            return;
        }

        let Some(entry) = first_selected.and_then(|idx| self.entries.get(idx).cloned()) else {
            self.preview.clear();
            return;
        };

        match location {
            Location::Fs(dir) => {
                let path = dir.join(entry.name.as_str());
                self.preview.request_preview(
                    path,
                    entry,
                    Arc::clone(&self.services.thumbnail_cache),
                    cx,
                );
            }
            Location::ThisPc => {
                self.preview.clear();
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
        }
    }

    fn start_directory_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_directory_load_inner(false, window, cx);
    }

    fn start_directory_load_inner(
        &mut self,
        preserve_search: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (location, generation, sort_col, sort_dir, include_hidden) = {
            let mut state = self.app_state.borrow_mut();
            let include_hidden = state.settings().show_hidden;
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
                include_hidden,
            )
        };

        self.scan_gen.store(generation, Ordering::Release);
        if !preserve_search {
            self.clear_search_state();
            self.search_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            self.file_list.selection_anchor = None;
            self.file_list.renaming_index = None;
            self.file_list.rename_error = None;
            self.file_list.context_menu = None;
        }
        self.entries = Arc::new(Vec::new());
        self.watcher = None;
        self.load_error = None;
        self.pending_refresh = false;
        self.file_list.clear_failed_caches();
        if !preserve_search {
            self.sync_preview(cx);
        }

        match location {
            Location::ThisPc => {
                self.sidebar.refresh();
                self.is_loading = false;
                cx.notify();
            }
            Location::Fs(path) => {
                self.services.search_coordinator.notify_visited(&path);
                self.is_loading = true;
                self.arm_watcher(&path, window, cx);
                self.spawn_fs_stream(
                    path,
                    generation,
                    sort_col,
                    sort_dir,
                    include_hidden,
                    window,
                    cx,
                );
                cx.notify();
            }
            Location::ZipArchive {
                archive_path,
                inner_dir,
            } => {
                self.is_loading = true;
                let interner = Arc::clone(&self.interner);
                let scan_gen = Arc::clone(&self.scan_gen);
                let bg_task = cx
                    .background_executor()
                    .spawn(async move { list_zip_dir(&archive_path, &inner_dir, &interner) });
                cx.spawn_in(window, async move |this, cx| {
                    let result = bg_task.await;
                    let _ = this.update(cx, |view, cx| {
                        if view.scan_gen.load(Ordering::Acquire) != generation {
                            return;
                        }
                        if let Ok(mut items) = result {
                            sort_entries(&mut items, sort_col, sort_dir, true, &view.interner);
                            view.entries = Arc::new(items);
                        } else if let Err(err) = result {
                            tracing::warn!(?err, "failed to list zip directory");
                        }
                        view.is_loading = false;
                        view.sync_preview(cx);
                        cx.notify();
                    });
                    let _ = scan_gen;
                })
                .detach();
                cx.notify();
            }
        }
    }

    fn arm_watcher(&mut self, path: &std::path::Path, window: &mut Window, cx: &mut Context<Self>) {
        let (watch_tx, watch_rx) = crossbeam_channel::bounded::<WatchEvent>(32);
        match DirWatcher::start(path.to_path_buf(), Duration::from_millis(200), watch_tx) {
            Ok(watcher) => {
                self.watcher = Some(watcher);
                cx.spawn_in(window, async move |this, cx| {
                    loop {
                        match watch_rx.try_recv() {
                            Ok(_event) => {
                                // Drain any coalesced events already queued.
                                while watch_rx.try_recv().is_ok() {}
                                let alive = this
                                    .update_in(cx, |view, window, cx| {
                                        if view.file_list.renaming_index.is_some() {
                                            view.pending_refresh = true;
                                        } else {
                                            view.refresh_active_tab_background(window, cx);
                                        }
                                    })
                                    .is_ok();
                                if !alive {
                                    break;
                                }
                            }
                            Err(CrossbeamTryRecvError::Empty) => {
                                cx.background_executor()
                                    .timer(Duration::from_millis(100))
                                    .await;
                            }
                            Err(CrossbeamTryRecvError::Disconnected) => break,
                        }
                    }
                })
                .detach();
            }
            Err(err) => {
                tracing::debug!(?err, "DirWatcher could not watch path");
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_fs_stream(
        &self,
        path: std::path::PathBuf,
        generation: u64,
        sort_col: SortColumn,
        sort_dir: SortDirection,
        include_hidden: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (chunk_tx, chunk_rx) = crossbeam_channel::bounded::<DirChunk>(16);
        let (err_tx, err_rx) = crossbeam_channel::bounded::<String>(1);
        let interner = Arc::clone(&self.interner);
        let scan_gen = Arc::clone(&self.scan_gen);
        let opts = ReadOptions {
            include_hidden,
            ..ReadOptions::default()
        };

        let interner_bg = Arc::clone(&interner);
        cx.background_executor()
            .spawn(async move {
                if let Err(err) =
                    stream_directory(&path, &interner_bg, opts, generation, &scan_gen, &chunk_tx)
                {
                    tracing::debug!(?err, "directory stream ended");
                    let _ = err_tx.send(err.to_string());
                }
            })
            .detach();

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
                        sort_entries(&mut final_vec, sort_col, sort_dir, true, &interner);
                        Some(Arc::new(final_vec))
                    } else if !published_initial && !staged.is_empty() {
                        published_initial = true;
                        Some(Arc::new(staged.clone()))
                    } else {
                        None
                    };
                    let stream_err = if !saw_final && disconnected {
                        err_rx.try_recv().ok()
                    } else {
                        None
                    };

                    let ok = this
                        .update(cx, |view, cx| {
                            if view.scan_gen.load(Ordering::Acquire) != generation {
                                return;
                            }
                            if let Some(entries) = final_entries {
                                view.entries = entries;
                            }
                            if saw_final || disconnected {
                                if let Some(err) = stream_err {
                                    view.load_error = Some(err);
                                }
                                view.is_loading = false;
                                view.sync_preview(cx);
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

    // Action handlers
    fn on_new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        self.open_new_tab(window, cx);
    }

    fn on_close_tab(&mut self, _: &CloseTab, window: &mut Window, cx: &mut Context<Self>) {
        let active_id = {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .map(explorer_core::TabState::id)
        };
        if let Some(id) = active_id {
            self.close_tab(id, window, cx);
        }
    }

    fn on_next_tab(&mut self, _: &NextTab, window: &mut Window, cx: &mut Context<Self>) {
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

    fn on_new_window(&mut self, _: &NewWindow, _: &mut Window, cx: &mut Context<Self>) {
        let new_win_id = self.app_state.borrow_mut().open_window(Location::ThisPc);
        let app_state = Rc::clone(&self.app_state);
        let registry = Rc::clone(&self.registry);
        let services = self.services.clone();
        open_explorer_window(app_state, registry, services, new_win_id, cx).detach_and_log_err(cx);
    }

    fn on_focus_address_bar(
        &mut self,
        _: &FocusAddressBar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_address_edit(window, cx);
    }

    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input.update(cx, |input, cx| {
            input.focus(window, cx);
        });
    }

    fn on_navigate_back(&mut self, _: &NavigateBack, window: &mut Window, cx: &mut Context<Self>) {
        self.go_back(window, cx);
    }

    fn on_navigate_forward(
        &mut self,
        _: &NavigateForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.go_forward(window, cx);
    }

    fn on_navigate_up(&mut self, _: &NavigateUp, window: &mut Window, cx: &mut Context<Self>) {
        self.go_up(window, cx);
    }

    fn on_refresh(&mut self, _: &Refresh, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_active_tab(window, cx);
    }

    fn on_toggle_preview(&mut self, _: &TogglePreview, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_drawer(RightDrawer::Preview, cx);
    }

    fn on_toggle_ai_organizer(
        &mut self,
        _: &ToggleAiOrganizer,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_drawer(RightDrawer::AiOrganizer, cx);
    }

    fn on_select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let count = if self.search_active {
            self.search_results.hits().len()
        } else {
            self.entries.len()
        };
        {
            let mut state = self.app_state.borrow_mut();
            if let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            {
                tab.set_selection(0..count);
            }
        }
        self.sync_preview(cx);
        cx.notify();
    }

    fn on_rename_selected(
        &mut self,
        _: &RenameSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_inline_rename(window, cx);
    }

    fn on_new_folder(&mut self, _: &NewFolder, window: &mut Window, cx: &mut Context<Self>) {
        self.create_new_folder(window, cx);
    }

    fn on_undo_file_op(&mut self, _: &UndoFileOp, window: &mut Window, cx: &mut Context<Self>) {
        self.undo_last_op(window, cx);
    }

    fn on_copy_selected(&mut self, _: &CopySelected, _: &mut Window, cx: &mut Context<Self>) {
        self.copy_or_cut_selected(ClipboardOp::Copy, cx);
    }

    fn on_cut_selected(&mut self, _: &CutSelected, _: &mut Window, cx: &mut Context<Self>) {
        self.copy_or_cut_selected(ClipboardOp::Cut, cx);
    }

    fn on_paste_clipboard(
        &mut self,
        _: &PasteClipboard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.paste_clipboard(window, cx);
    }

    fn on_delete_selected(
        &mut self,
        _: &DeleteSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_selected(false, window, cx);
    }

    fn on_delete_permanent_selected(
        &mut self,
        _: &DeletePermanentSelected,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.delete_selected(true, window, cx);
    }

    fn on_open_properties(
        &mut self,
        _: &OpenProperties,
        window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.open_properties_selected(window);
    }

    fn on_open_selected(&mut self, _: &OpenSelected, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_list.renaming_index.is_some() {
            return;
        }
        let primary = {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .and_then(|t| t.selection().first().copied())
        };
        if let Some(idx) = primary {
            self.handle_open_index(idx, window, cx);
        }
    }

    fn on_cancel_inline_edit(
        &mut self,
        _: &CancelInlineEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.file_list.context_menu.is_some() {
            self.file_list.context_menu = None;
            cx.notify();
            return;
        }
        if self.file_list.renaming_index.is_some() {
            self.cancel_inline_rename(window, cx);
            window.focus(&self.file_list.focus_handle, cx);
            return;
        }
        if self.search_active {
            self.search_input.update(cx, |input, cx| {
                input.set_value("", window, cx);
            });
            self.clear_search(cx);
        }
        window.focus(&self.file_list.focus_handle, cx);
    }
}

impl ExplorerWindow {
    fn active_location(&self) -> Option<Location> {
        let state = self.app_state.borrow();
        state
            .window(self.window_id)
            .and_then(|w| w.active_tab())
            .map(|t| t.location().clone())
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        let state = self.app_state.borrow();
        let Some(tab) = state.window(self.window_id).and_then(|w| w.active_tab()) else {
            return Vec::new();
        };
        if self.search_active {
            return tab
                .selection()
                .iter()
                .filter_map(|&idx| self.search_results.hits().get(idx))
                .map(|hit| hit.path.clone())
                .collect();
        }
        let Some(Location::Fs(dir)) = self.active_location() else {
            return Vec::new();
        };
        tab.selection()
            .iter()
            .filter_map(|&idx| self.entries.get(idx))
            .map(|e| dir.join(e.name.as_str()))
            .collect()
    }

    fn sort_by_column(&mut self, col: SortColumn, cx: &mut Context<Self>) {
        let (col, dir) = {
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
        };
        self.file_list.selection_anchor = None;
        self.file_list.renaming_index = None;
        self.file_list.rename_error = None;
        self.file_list.context_menu = None;
        let entries = Arc::make_mut(&mut self.entries);
        sort_entries(entries, col, dir, true, &self.interner);
        self.sync_preview(cx);
        cx.notify();
    }

    fn handle_select_entry(
        &mut self,
        idx: usize,
        ctrl: bool,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.file_list.context_menu = None;
        window.focus(&self.file_list.focus_handle, cx);
        {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };

            if shift {
                let anchor = self.file_list.selection_anchor.unwrap_or(idx);
                let (start, end) = if anchor <= idx {
                    (anchor, idx)
                } else {
                    (idx, anchor)
                };
                tab.set_selection(start..=end);
            } else if ctrl {
                let mut current = tab.selection().to_vec();
                if let Some(pos) = current.iter().position(|&v| v == idx) {
                    current.remove(pos);
                } else {
                    current.push(idx);
                }
                tab.set_selection(current);
                self.file_list.selection_anchor = Some(idx);
            } else {
                tab.set_selection(std::iter::once(idx));
                self.file_list.selection_anchor = Some(idx);
            }
        }
        self.sync_preview(cx);
        cx.notify();
    }

    fn handle_open_index(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_active {
            let Some(hit) = self.search_results.hits().get(idx).cloned() else {
                return;
            };
            if hit.flags.is_dir() {
                self.navigate_active_tab(Location::Fs(hit.path), window, cx);
            } else if hit
                .path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
            {
                self.navigate_active_tab(
                    Location::ZipArchive {
                        archive_path: hit.path,
                        inner_dir: compact_str::CompactString::default(),
                    },
                    window,
                    cx,
                );
            } else {
                let hwnd = window_hwnd(window);
                if let Err(err) = open_path_default(&hit.path, hwnd) {
                    tracing::warn!(?err, path = %hit.path.display(), "failed to open search result");
                }
            }
            return;
        }
        let Some(entry) = self.entries.get(idx).cloned() else {
            return;
        };
        let Some(loc) = self.active_location() else {
            return;
        };
        match loc {
            Location::ThisPc => {}
            Location::Fs(dir) => {
                let target = dir.join(entry.name.as_str());
                if entry.flags.is_dir() {
                    self.navigate_active_tab(Location::Fs(target), window, cx);
                } else if self
                    .interner
                    .resolve(entry.ext_id)
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
                {
                    self.navigate_active_tab(
                        Location::ZipArchive {
                            archive_path: target,
                            inner_dir: compact_str::CompactString::default(),
                        },
                        window,
                        cx,
                    );
                } else {
                    let hwnd = window_hwnd(window);
                    if let Err(err) = open_path_default(&target, hwnd) {
                        tracing::warn!(?err, path = %target.display(), "failed to open file");
                    }
                }
            }
            Location::ZipArchive {
                archive_path,
                inner_dir,
            } => {
                if entry.flags.is_dir() {
                    let next_inner = if inner_dir.is_empty() {
                        entry.name
                    } else {
                        compact_str::format_compact!("{inner_dir}/{}", entry.name)
                    };
                    self.navigate_active_tab(
                        Location::ZipArchive {
                            archive_path,
                            inner_dir: next_inner,
                        },
                        window,
                        cx,
                    );
                }
            }
        }
    }

    fn begin_inline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_active {
            return;
        }
        let Some(Location::Fs(_)) = self.active_location() else {
            return;
        };
        let primary = {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .and_then(|t| t.selection().first().copied())
        };
        let Some(idx) = primary else {
            return;
        };
        let Some(entry) = self.entries.get(idx) else {
            return;
        };
        let current_name = entry.name.to_string();
        let stem_range = filename_stem_selection_range(&current_name, entry.flags.is_dir());
        self.file_list.renaming_index = Some(idx);
        self.file_list.rename_error = None;
        self.file_list.rename_input.update(cx, |input, cx| {
            input.set_value(current_name, window, cx);
            input.focus(window, cx);
            input.set_selected_range(stem_range, cx);
        });
        cx.notify();
    }

    fn commit_inline_rename(
        &mut self,
        new_name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.search_active {
            self.cancel_inline_rename(window, cx);
            return;
        }
        let Some(idx) = self.file_list.renaming_index else {
            return;
        };
        if let Err(err) = validate_windows_filename(new_name) {
            self.file_list.rename_error = Some(err.to_text_key());
            cx.notify();
            return;
        }
        let Some(Location::Fs(dir)) = self.active_location() else {
            self.cancel_inline_rename(window, cx);
            return;
        };
        let Some(entry) = self.entries.get(idx) else {
            self.cancel_inline_rename(window, cx);
            return;
        };
        if entry.name.as_str() == new_name {
            self.cancel_inline_rename(window, cx);
            window.focus(&self.file_list.focus_handle, cx);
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

        self.file_list.renaming_index = None;
        self.file_list.rename_error = None;
        window.focus(&self.file_list.focus_handle, cx);

        cx.spawn_in(window, async move |this, cx| {
            let src_bg = src.clone();
            let res = cx
                .background_executor()
                .spawn(async move {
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

    fn cancel_inline_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.file_list.renaming_index.is_some() || self.file_list.rename_error.is_some() {
            self.file_list.renaming_index = None;
            self.file_list.rename_error = None;
            if self.pending_refresh {
                self.pending_refresh = false;
                self.refresh_active_tab(window, cx);
            } else {
                cx.notify();
            }
        }
    }

    fn create_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Location::Fs(dir)) = self.active_location() else {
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
            return;
        }

        let mut new_entries = (*self.entries).clone();
        new_entries.push(FileEntry {
            name: compact_str::CompactString::from(candidate.as_str()),
            name_fold: compact_str::CompactString::from(candidate.to_lowercase()),
            ext_id: explorer_fs::ExtId::NONE,
            size: 0,
            modified_ns: 0,
            created_ns: 0,
            flags: explorer_fs::EntryFlags::DIR,
        });
        let (col, dir_sort) = {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .map_or((SortColumn::Name, SortDirection::Ascending), |t| {
                    (t.sort_column, t.sort_direction)
                })
        };
        sort_entries(&mut new_entries, col, dir_sort, true, &self.interner);
        let created_idx = new_entries
            .iter()
            .position(|e| e.name.as_str() == candidate)
            .unwrap_or(0);
        self.entries = Arc::new(new_entries);
        {
            let mut state = self.app_state.borrow_mut();
            if let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            {
                tab.set_selection(std::iter::once(created_idx));
            }
        }
        self.begin_inline_rename(window, cx);
    }

    fn undo_last_op(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.file_list.undo_stack.pop() else {
            return;
        };
        let Some(worker) = self.services.shell_op_worker.clone() else {
            return;
        };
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
                            worker.submit(
                                ShellOpKind::Rename {
                                    src: to,
                                    new_name: orig_name,
                                },
                                hwnd,
                            )
                        })
                        .await;
                    let _ = this.update_in(cx, |view, window, cx| {
                        if let Err(err) = res {
                            tracing::warn!(?err, "undo rename failed");
                        } else {
                            view.refresh_active_tab(window, cx);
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
                                worker.submit(
                                    ShellOpKind::Move {
                                        srcs: vec![moved_dst],
                                        dst_dir: orig_parent.to_path_buf(),
                                    },
                                    hwnd,
                                )?;
                            }
                            Ok::<(), explorer_fs::FsError>(())
                        })
                        .await;
                    let _ = this.update_in(cx, |view, window, cx| {
                        if let Err(err) = res {
                            tracing::warn!(?err, "undo move failed");
                        } else {
                            view.refresh_active_tab(window, cx);
                        }
                    });
                })
                .detach();
            }
        }
    }

    fn copy_or_cut_selected(&mut self, op: ClipboardOp, cx: &mut Context<Self>) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        self.app_state
            .borrow_mut()
            .set_clipboard(Some(ClipboardIntent { op, paths }));
        cx.notify();
    }

    fn paste_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Location::Fs(dst_dir)) = self.active_location() else {
            return;
        };
        let Some(intent) = self.app_state.borrow().clipboard().cloned() else {
            return;
        };
        if intent.paths.is_empty() {
            return;
        }
        let Some(worker) = self.services.shell_op_worker.clone() else {
            return;
        };
        let hwnd = window_hwnd(window);
        let is_cut = intent.op == ClipboardOp::Cut;
        let move_undo: Vec<(PathBuf, PathBuf)> = if is_cut {
            intent
                .paths
                .iter()
                .filter_map(|src| {
                    src.file_name()
                        .map(|name| (src.clone(), dst_dir.join(name)))
                })
                .collect()
        } else {
            Vec::new()
        };
        let op = match intent.op {
            ClipboardOp::Copy => ShellOpKind::Copy {
                srcs: intent.paths,
                dst_dir,
            },
            ClipboardOp::Cut => ShellOpKind::Move {
                srcs: intent.paths,
                dst_dir,
            },
        };
        if is_cut {
            self.app_state.borrow_mut().set_clipboard(None);
        }
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { worker.submit(op, hwnd) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if let Err(err) = res {
                    tracing::warn!(?err, "paste failed");
                } else {
                    if !move_undo.is_empty() {
                        view.file_list
                            .undo_stack
                            .push(UndoAction::Move { moves: move_undo });
                    }
                    view.refresh_active_tab(window, cx);
                }
            });
        })
        .detach();
    }

    fn delete_selected(&mut self, permanent: bool, window: &mut Window, cx: &mut Context<Self>) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let Some(worker) = self.services.shell_op_worker.clone() else {
            return;
        };
        let hwnd = window_hwnd(window);
        let op = if permanent {
            ShellOpKind::DeletePermanent { paths }
        } else {
            ShellOpKind::Recycle { paths }
        };
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { worker.submit(op, hwnd) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if let Err(err) = res {
                    tracing::warn!(?err, "delete failed");
                } else {
                    view.refresh_active_tab(window, cx);
                }
            });
        })
        .detach();
    }

    fn open_properties_selected(&self, window: &Window) {
        let paths = self.selected_paths();
        let Some(first) = paths.first() else {
            return;
        };
        let hwnd = window_hwnd(window);
        if let Err(err) = open_properties_dialog(first, hwnd) {
            tracing::warn!(?err, path = %first.display(), "failed to open properties dialog");
        }
    }

    fn open_context_menu(
        &mut self,
        target_index: Option<usize>,
        pos: Point<Pixels>,
        shift_held: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(idx) = target_index {
            let already_selected = {
                let state = self.app_state.borrow();
                state
                    .window(self.window_id)
                    .and_then(|w| w.active_tab())
                    .is_some_and(|t| t.selection().contains(&idx))
            };
            if !already_selected {
                self.handle_select_entry(idx, false, false, window, cx);
            }
        }

        if shift_held {
            self.invoke_windows_shell_menu(pos, window);
            return;
        }

        self.file_list.context_menu = Some(ContextMenuState {
            position: pos,
            target_index,
        });
        cx.notify();
    }

    fn invoke_windows_shell_menu(&self, pos: Point<Pixels>, window: &Window) {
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
        spawn_shell_menu_helper(ShellMenuRequestPayload {
            owner_hwnd: hwnd,
            screen_x: pt.x,
            screen_y: pt.y,
            paths,
        });
    }

    fn handle_context_menu_action(
        &mut self,
        action: ContextMenuAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu = self.file_list.context_menu.take();
        cx.notify();

        match action {
            ContextMenuAction::Open => {
                if let Some(idx) = menu.and_then(|m| m.target_index) {
                    self.handle_open_index(idx, window, cx);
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
            ContextMenuAction::Cut => self.copy_or_cut_selected(ClipboardOp::Cut, cx),
            ContextMenuAction::Copy => self.copy_or_cut_selected(ClipboardOp::Copy, cx),
            ContextMenuAction::Paste => self.paste_clipboard(window, cx),
            ContextMenuAction::Rename => self.begin_inline_rename(window, cx),
            ContextMenuAction::Delete => self.delete_selected(false, window, cx),
            ContextMenuAction::OpenInTerminal => {
                if let Some(Location::Fs(dir)) = self.active_location() {
                    open_in_terminal(&dir);
                }
            }
            ContextMenuAction::OpenInVsCode => {
                if let Some(Location::Fs(dir)) = self.active_location() {
                    let target = self.selected_paths().into_iter().next().unwrap_or(dir);
                    open_in_vscode(&target);
                }
            }
            ContextMenuAction::AiOrganize => {
                self.toggle_drawer(RightDrawer::AiOrganizer, cx);
            }
            ContextMenuAction::Properties => self.open_properties_selected(window),
            ContextMenuAction::WindowsShellMenu => {
                if let Some(m) = menu {
                    self.invoke_windows_shell_menu(m.position, window);
                }
            }
        }
    }

    fn start_outbound_drag(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Location::Fs(_)) = self.active_location() else {
            return;
        };
        let already_selected = {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .is_some_and(|t| t.selection().contains(&idx))
        };
        if !already_selected {
            self.handle_select_entry(idx, false, false, window, cx);
        }
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        // Schedule `DoDragDrop` on the foreground UI/STA executor so it runs outside any active
        // `Entity::update` lease or element `RefCell` borrow.
        cx.spawn_in(
            window,
            async move |this, cx| match OleDragDropBridge::start_file_drag(&paths) {
                Ok(DropEffect::Move) => {
                    let _ = this.update_in(cx, |view, window, cx| {
                        view.refresh_active_tab(window, cx);
                    });
                }
                Ok(_) => {}
                Err(err) => tracing::debug!(?err, "DoDragDrop ended with error"),
            },
        )
        .detach();
    }

    fn handle_ole_drop(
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
        let Some(worker) = self.services.shell_op_worker.clone() else {
            return;
        };
        let hwnd = window_hwnd(window);
        let move_undo: Vec<(PathBuf, PathBuf)> = if effect == DropEffect::Move {
            paths
                .iter()
                .filter_map(|src| {
                    src.file_name()
                        .map(|name| (src.clone(), dst_dir.join(name)))
                })
                .collect()
        } else {
            Vec::new()
        };
        let op = match effect {
            DropEffect::Move => ShellOpKind::Move {
                srcs: paths,
                dst_dir,
            },
            DropEffect::Copy | DropEffect::Link | DropEffect::None => ShellOpKind::Copy {
                srcs: paths,
                dst_dir,
            },
        };
        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move { worker.submit(op, hwnd) })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                if let Err(err) = res {
                    tracing::warn!(?err, "OLE drop operation failed");
                } else {
                    if !move_undo.is_empty() {
                        view.file_list
                            .undo_stack
                            .push(UndoAction::Move { moves: move_undo });
                    }
                    view.refresh_active_tab(window, cx);
                }
            });
        })
        .detach();
    }
}

impl Render for ExplorerWindow {
    #[expect(clippy::too_many_lines, reason = "Root GPUI window layout composition")]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            tabs,
            active_tab_index,
            location,
            can_back,
            can_fwd,
            can_up,
            view_mode,
            sort_column,
            sort_direction,
            selection,
            right_drawer,
            has_clipboard,
        ) = {
            let state = self.app_state.borrow();
            let has_clipboard = state.clipboard().is_some();
            let Some(win) = state.window(self.window_id) else {
                return div()
                    .size_full()
                    .bg(rgb(self.theme.background))
                    .into_any_element();
            };
            let Some(tab) = win.active_tab() else {
                return div()
                    .size_full()
                    .bg(rgb(self.theme.background))
                    .into_any_element();
            };
            (
                win.tabs().to_vec(),
                win.active_tab_index(),
                tab.location().clone(),
                tab.can_go_back(),
                tab.can_go_forward(),
                *tab.location() != Location::ThisPc,
                tab.view_mode,
                tab.sort_column,
                tab.sort_direction,
                tab.selection().to_vec(),
                win.right_drawer(),
                has_clipboard,
            )
        };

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
            right_drawer,
        );

        let e_sidebar = entity.clone();
        let sidebar = render_sidebar(
            &self.sidebar,
            &location,
            self.theme,
            self.locale,
            move |dest, window, cx| {
                e_sidebar.update(cx, |this, cx| this.navigate_active_tab(dest, window, cx));
            },
        );

        let body = self.render_body(
            &entity,
            &location,
            sidebar,
            &selection,
            view_mode,
            sort_column,
            sort_direction,
            right_drawer,
        );
        let total_items = if self.search_active {
            self.search_results.hits().len()
        } else {
            self.entries.len()
        };
        let index_ready = match &location {
            Location::Fs(path) => self
                .services
                .search_coordinator
                .hot_index()
                .supports_scope(path),
            Location::ThisPc | Location::ZipArchive { .. } => true,
        };
        let status_bar = render_status_bar(
            total_items,
            selected_count,
            self.is_loading || self.search_loading,
            view_mode,
            index_ready,
            self.theme,
            self.locale,
        );

        let mut root = div()
            .size_full()
            .relative()
            .key_context("ExplorerWindow")
            .track_focus(&self.focus_handle)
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
            .child(toolbar)
            .child(body)
            .child(status_bar);

        if let Some(menu) = &self.file_list.context_menu {
            let e_act = entity.clone();
            let e_dismiss = entity;
            root = root.child(render_context_menu_overlay(
                menu,
                selected_count > 0,
                has_clipboard,
                self.has_vscode,
                self.search_active,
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
    fn build_titlebar(
        &self,
        entity: &Entity<Self>,
        tabs: &[explorer_core::TabState],
        active_tab_index: usize,
        window: &Window,
    ) -> gpui_kit::AnyElement {
        let e_act = entity.clone();
        let e_close = entity.clone();
        let e_new = entity.clone();
        render_titlebar(
            tabs,
            active_tab_index,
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
            },
        )
    }

    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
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
        right_drawer: RightDrawer,
    ) -> gpui_kit::AnyElement {
        let e_back = entity.clone();
        let e_fwd = entity.clone();
        let e_up = entity.clone();
        let e_ref = entity.clone();
        let e_nav = entity.clone();
        let e_edit = entity.clone();
        let e_scope = entity.clone();
        let e_new_folder = entity.clone();
        let e_cut = entity.clone();
        let e_copy = entity.clone();
        let e_paste = entity.clone();
        let e_rename = entity.clone();
        let e_delete = entity.clone();
        let e_sort = entity.clone();
        let e_view = entity.clone();
        let e_drawer = entity.clone();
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
                has_selection,
                has_clipboard,
                view_mode,
                right_drawer,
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
                toggle_search_scope: Box::new(move |window, cx| {
                    e_scope.update(cx, |this, cx| this.toggle_search_scope(window, cx));
                }),
                new_folder: Box::new(move |window, cx| {
                    e_new_folder.update(cx, |this, cx| this.create_new_folder(window, cx));
                }),
                cut: Box::new(move |_, cx| {
                    e_cut.update(cx, |this, cx| {
                        this.copy_or_cut_selected(ClipboardOp::Cut, cx);
                    });
                }),
                copy: Box::new(move |_, cx| {
                    e_copy.update(cx, |this, cx| {
                        this.copy_or_cut_selected(ClipboardOp::Copy, cx);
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
                    e_sort.update(cx, Self::cycle_sort);
                }),
                cycle_view: Box::new(move |_, cx| {
                    e_view.update(cx, Self::cycle_view_mode);
                }),
                toggle_drawer: Box::new(move |drawer, _, cx| {
                    e_drawer.update(cx, |this, cx| this.toggle_drawer(drawer, cx));
                }),
            },
        )
    }
    #[allow(clippy::too_many_arguments)]
    #[expect(
        clippy::too_many_lines,
        reason = "Body layout with sidebar, virtualized file list, and drawers"
    )]
    fn render_body(
        &self,
        entity: &Entity<Self>,
        location: &Location,
        sidebar: gpui_kit::AnyElement,
        selection: &[usize],
        view_mode: ViewMode,
        sort_column: SortColumn,
        sort_direction: SortDirection,
        right_drawer: RightDrawer,
    ) -> gpui_kit::Div {
        let main_pane = if *location == Location::ThisPc {
            self.render_this_pc_view(entity)
        } else {
            let e_sel = entity.clone();
            let e_open = entity.clone();
            let e_ctx = entity.clone();
            let e_sort = entity.clone();
            let e_icon = entity.clone();
            let e_thumb = entity.clone();
            let e_drag = entity.clone();
            let generation = self.active_generation();

            let search_root = if self.search_scope == SearchScope::ActiveFolder {
                match location {
                    Location::Fs(path) => Some(path.as_path()),
                    Location::ThisPc | Location::ZipArchive { .. } => None,
                }
            } else {
                None
            };

            render_file_list(
                &self.file_list,
                &FileListRenderProps {
                    location,
                    entries: &self.entries,
                    interner: &self.interner,
                    selection,
                    view_mode,
                    sort_column,
                    sort_direction,
                    is_loading: self.is_loading || self.search_loading,
                    load_error: self.load_error.as_deref(),
                    search_active: self.search_active,
                    search_hits: self.search_results.hits(),
                    search_root,
                    theme: self.theme,
                    locale: self.locale,
                },
                FileListCallbacks {
                    on_select: Box::new(move |idx, ctrl, shift, window, cx| {
                        e_sel.update(cx, |this, cx| {
                            this.handle_select_entry(idx, ctrl, shift, window, cx);
                        });
                    }),
                    on_open_index: Box::new(move |idx, window, cx| {
                        e_open.update(cx, |this, cx| {
                            this.handle_open_index(idx, window, cx);
                        });
                    }),
                    on_open_context_menu: Box::new(move |idx, pos, shift, window, cx| {
                        e_ctx.update(cx, |this, cx| {
                            this.open_context_menu(idx, pos, shift, window, cx);
                        });
                    }),
                    on_sort_column: Box::new(move |col, _, cx| {
                        e_sort.update(cx, |this, cx| {
                            this.sort_by_column(col, cx);
                        });
                    }),
                    on_request_icon: Box::new(move |ext_id, ext, is_dir, cx| {
                        e_icon.update(cx, |this, cx| {
                            this.file_list
                                .ensure_icon_requested(ext_id, ext, is_dir, generation, cx);
                        });
                    }),
                    on_request_thumbnail: Box::new(move |path, flags, cx| {
                        e_thumb.update(cx, |this, cx| {
                            this.file_list
                                .ensure_thumbnail_requested(path, flags, generation, cx);
                        });
                    }),
                    on_drag_start: Box::new(move |idx, window, cx| {
                        e_drag.update(cx, |this, cx| {
                            this.start_outbound_drag(idx, window, cx);
                        });
                    }),
                },
            )
        };

        let mut body = div()
            .flex_1()
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(sidebar)
            .child(main_pane);

        match right_drawer {
            RightDrawer::Preview => {
                body = body.child(render_preview_drawer(
                    &self.preview,
                    self.theme,
                    self.locale,
                ));
            }
            RightDrawer::AiOrganizer => {
                body = body.child(
                    div()
                        .w(px(300.0))
                        .h_full()
                        .flex_shrink_0()
                        .p(px(12.0))
                        .bg(self.theme.bg_chrome())
                        .border_l_1()
                        .border_color(rgb(self.theme.border))
                        .text_sm()
                        .font_semibold()
                        .text_color(rgb(self.theme.text_primary))
                        .child(tr(self.locale, TextKey::AiOrganizer)),
                );
            }
            RightDrawer::Closed => {}
        }

        body
    }

    fn render_this_pc_view(&self, entity: &Entity<Self>) -> AnyElement {
        let theme = self.theme;
        let locale = self.locale;
        let mut grid = div().flex().flex_row().flex_wrap().gap(px(12.0));

        for (idx, drive) in self.sidebar.drives.iter().enumerate() {
            let target = Location::Fs(drive.root.clone());
            let root_str = drive.root.to_string_lossy();
            let short_root = root_str.trim_end_matches('\\');
            let display_name = if drive.label.is_empty() {
                format!("{} ({short_root})", tr(locale, TextKey::DriveLocal))
            } else {
                format!("{} ({short_root})", drive.label)
            };

            #[allow(clippy::cast_precision_loss)]
            let used_ratio = if drive.total_bytes > 0 {
                let used = drive.total_bytes.saturating_sub(drive.free_bytes);
                (used as f32 / drive.total_bytes as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let bar_color = if used_ratio > 0.90 {
                0x00E8_1123
            } else {
                theme.accent
            };

            let free_text = format_bytes(drive.free_bytes, locale);
            let total_text = format_bytes(drive.total_bytes, locale);
            let subtitle = format!(
                "{free_text} {} / {total_text}",
                tr(locale, TextKey::DriveFree)
            );
            let e_nav = entity.clone();

            grid = grid.child(
                div()
                    .id(("this-pc-drive-card", idx))
                    .w(px(240.0))
                    .p(px(12.0))
                    .rounded(px(8.0))
                    .bg(theme.bg_chrome())
                    .border_1()
                    .border_color(rgb(theme.border))
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .hover(|s| s.bg(theme.hover_bg()))
                    .on_click(move |_, window, cx| {
                        e_nav.update(cx, |this, cx| {
                            this.navigate_active_tab(target.clone(), window, cx);
                        });
                    })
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
                            .w_full()
                            .h(px(6.0))
                            .rounded(px(3.0))
                            .bg(rgb(theme.border))
                            .overflow_hidden()
                            .child(div().h_full().w(relative(used_ratio)).bg(rgb(bar_color))),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.text_muted))
                            .child(subtitle),
                    ),
            );
        }

        div()
            .id("this-pc-landing")
            .flex_1()
            .h_full()
            .p(px(20.0))
            .bg(theme.surface_translucent())
            .flex()
            .flex_col()
            .gap(px(14.0))
            .overflow_y_scroll()
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .text_color(rgb(theme.text_primary))
                    .child(tr(locale, TextKey::ThisPc)),
            )
            .child(grid)
            .into_any_element()
    }

    fn clear_search_state(&mut self) {
        self.search_debounce_seq = self.search_debounce_seq.wrapping_add(1);
        self.search_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(cancel) = self.search_cancel.take() {
            cancel.store(true, Ordering::Release);
        }
        self.search_active = false;
        self.search_loading = false;
        self.search_results.clear();
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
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

    fn toggle_search_scope(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    fn schedule_search(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        if query.trim().is_empty() {
            self.clear_search(cx);
            return;
        }
        self.search_debounce_seq = self.search_debounce_seq.wrapping_add(1);
        let seq = self.search_debounce_seq;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(60))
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
                _ => Vec::new(),
            },
            SearchScope::PinnedFolders => {
                let mut roots = Vec::new();
                for (_, path) in &self.sidebar.quick_access {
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

    fn start_search(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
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
                for root in roots {
                    if driver_cancel.load(Ordering::Acquire) {
                        break;
                    }
                    let handle = coordinator.start_search_with_cancel(
                        &query,
                        &root,
                        hit_tx.clone(),
                        Arc::clone(&driver_cancel),
                    );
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
                        if disconnected {
                            view.search_results.sort_by_score_desc();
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

#[cfg(test)]
mod shell_search {
    use super::*;
    use compact_str::CompactString;
    use explorer_fs::EntryFlags;
    use explorer_search::SearchHit;

    #[test]
    fn ignores_hits_from_superseded_search_generation() {
        let mut buffer = SearchResultsBuffer::new();
        buffer.begin_generation(1);
        buffer.begin_generation(2);

        let stale_hit = SearchHit {
            path: PathBuf::from(r"C:\stale\report.txt"),
            name: CompactString::new("report.txt"),
            size: 128,
            modified_ns: 0,
            flags: EntryFlags::from_win32_attrs(0),
            score: 100,
        };

        assert!(!buffer.push_if_current(1, stale_hit));
        assert!(buffer.hits().is_empty());
    }
}
