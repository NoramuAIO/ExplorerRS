//! Root GPUI `ExplorerWindow` shell combining titlebar, toolbar, sidebar, content pane, and
//! status bar.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use compact_str::CompactString;
use crossbeam_channel::{Sender, TryRecvError as CrossbeamTryRecvError, unbounded};
use directories::ProjectDirs;
use explorer_ai::{
    JournalStore, OrganizationPreset, ProviderConfig, ProviderKind, ScanDepth, ScanSnapshot,
    TransactionSummary, scan_for_organization,
};
use explorer_core::{
    AiLanguageMode, AppState, ClipboardIntent, ClipboardOp, CloseTabOutcome, Locale, RightDrawer,
    SortColumn, SortDirection, TextKey, ThemePreference, ViewMode, WindowId, default_settings_path,
    detect_system_locale, format_bytes, save_settings_atomic, sort_entries, tr,
};
use explorer_fs::{
    DirChunk, DirWatcher, DropEffect, DropSink, DropTargetRegistration, ExtInterner, FileEntry,
    IconCache, Location, OleDragDropBridge, QuickAccessKind, ReadOptions, ShellEntry, ShellOpKind,
    ShellOpWorker, ThumbnailCache, WatchEvent, empty_recycle_bin, extract_archive_all,
    extract_archive_entry_to_temp, invoke_shell_item_verb, invoke_shell_item_verb_async,
    is_supported_archive_ext, list_archive_dir, open_path_default_async,
    open_properties_dialog_async, open_shell_target_async, resolve_shortcut_target,
    stream_directory, stream_shell_namespace, unpin_from_windows_quick_access,
};
use explorer_search::{SearchBackend, SearchCoordinator, SearchHit};
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext, Bounds, ClipboardItem, Context, Entity,
    FocusHandle, InteractiveElement, IntoElement, MouseButton, ParentElement, Pixels, Point,
    Render, StatefulInteractiveElement, Styled, Subscription, Task, TaskExt, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, div, point, px, relative, rgb, rgba, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use uuid::Uuid;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

use crate::ai_drawer::{
    AiDrawerCallbacks, AiDrawerStage, AiDrawerState, build_provider, plan_and_validate,
    render_ai_drawer, render_payload_preview_modal,
};
use crate::file_list::{
    CancelInlineEdit, ContextMenuAction, ContextMenuProps, ContextMenuState, CopySelected,
    CutSelected, DeletePermanentSelected, DeleteSelected, FileListCallbacks, FileListRenderProps,
    FileListState, NewFolder, OpenProperties, OpenSelected, PasteClipboard, RenameSelected,
    SelectAll, ShellMenuRequestPayload, UndoAction, UndoFileOp, filename_stem_selection_range,
    find_vscode_executable, open_in_terminal, open_in_vscode, render_context_menu_overlay,
    render_file_list, run_shell_menu_helper, validate_windows_filename,
};
use crate::icons::{
    AppIcon, palette, quick_access_icon_and_color, render_icon, render_tinted_badge,
};
use crate::ipc::{IpcCommand, IpcServer};
use crate::preview_drawer::{PreviewState, render_preview_drawer};
use crate::settings_modal::{
    ProviderProfileStore, SettingsModalCallbacks, SettingsModalState, default_providers_path,
    load_provider_profiles, read_provider_api_key, render_settings_modal,
    save_provider_profiles_atomic,
};
use crate::sidebar::{
    SidebarState, collect_sidebar_snapshot, normalize_pin_key, quick_access_label, render_sidebar,
};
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
use crate::win32_chrome::{apply_mica_alt_to_window, query_private_working_set_bytes};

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
    seen_paths: HashSet<PathBuf>,
}

impl SearchResultsBuffer {
    pub(crate) fn new() -> Self {
        Self {
            active_generation: 0,
            hits: Arc::new(Vec::new()),
            seen_paths: HashSet::new(),
        }
    }

    pub(crate) fn begin_generation(&mut self, generation: u64) {
        self.active_generation = generation;
        Arc::make_mut(&mut self.hits).clear();
        self.seen_paths.clear();
    }

    pub(crate) fn clear(&mut self) {
        self.active_generation = 0;
        Arc::make_mut(&mut self.hits).clear();
        self.seen_paths.clear();
    }

    pub(crate) fn push_if_current(&mut self, generation: u64, hit: SearchHit) -> bool {
        if generation != self.active_generation {
            return false;
        }
        if !self.seen_paths.insert(hit.path.clone()) {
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
    if let Some(titlebar) = options.titlebar.as_mut() {
        titlebar.title = Some("ExplorerRS".into());
    }
    options.window_background = WindowBackgroundAppearance::MicaBackdrop;
    options.window_bounds = Some(WindowBounds::Windowed(Bounds::centered(
        None,
        size(px(1280.0), px(820.0)),
        cx,
    )));
    options.window_min_size = Some(size(px(860.0), px(540.0)));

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

struct PendingDeleteConfirmation {
    paths: Vec<PathBuf>,
    permanent: bool,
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
    shell_parsing_names: Arc<HashMap<CompactString, String>>,
    loaded_location: Option<Location>,
    interner: Arc<ExtInterner>,
    watcher: Option<DirWatcher>,
    scan_gen: Arc<AtomicU64>,
    is_loading: bool,
    load_error: Option<String>,
    pending_refresh: bool,
    pending_delete: Option<PendingDeleteConfirmation>,
    sidebar: SidebarState,
    pub(crate) file_list: FileListState,
    pub(crate) preview: PreviewState,
    ai_drawer: AiDrawerState,
    ai_instruction_input: Entity<InputState>,
    ai_category_rename_input: Entity<InputState>,
    settings_modal: SettingsModalState,
    settings_base_url_input: Entity<InputState>,
    settings_model_input: Entity<InputState>,
    settings_api_key_input: Entity<InputState>,
    provider_store: ProviderProfileStore,
    journal_store: Arc<JournalStore>,
    incomplete_txs: Vec<TransactionSummary>,
    dismissed_recovery_banner: bool,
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
    ram_mb: Option<u32>,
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
        let (locale, theme_pref, pinned_folders, pinned_unc_shares, journal_retention) = {
            let state = app_state.borrow();
            let settings = state.settings();
            let locale = settings.locale.unwrap_or_else(detect_system_locale);
            (
                locale,
                settings.theme,
                settings.pinned_folders.clone(),
                settings.pinned_unc_shares.clone(),
                settings.journal_retention,
            )
        };

        let address_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr(locale, TextKey::AddressBarPlaceholder))
        });
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(locale, TextKey::SearchPlaceholder))
                .clean_on_escape()
        });
        let rename_input = cx.new(|cx| InputState::new(window, cx).clean_on_escape());
        let ai_instruction_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(locale, TextKey::AiInstructionPlaceholder))
                .clean_on_escape()
        });
        let ai_category_rename_input = cx.new(|cx| InputState::new(window, cx).clean_on_escape());
        let settings_base_url_input = cx.new(|cx| InputState::new(window, cx));
        let settings_model_input = cx.new(|cx| InputState::new(window, cx));
        let settings_api_key_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr(locale, TextKey::SettingsApiKeyPlaceholder))
        });

        let provider_store = default_providers_path()
            .map_or_else(ProviderProfileStore::default, |p| {
                load_provider_profiles(&p)
            });
        let journal_dir = ProjectDirs::from("", "", "ExplorerRS").map_or_else(
            || std::env::temp_dir().join("ExplorerRS_journals"),
            |d| d.data_local_dir().join("journals"),
        );
        let journal_store = Arc::new(JournalStore::new(journal_dir, journal_retention));
        let incomplete_txs = journal_store
            .find_incomplete_transactions()
            .unwrap_or_default();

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

        let initial_ram_mb = query_private_working_set_bytes()
            .ok()
            .and_then(|bytes| u32::try_from(bytes / (1024 * 1024)).ok());

        let initial_theme = FluentTheme::for_preference(theme_pref);
        initial_theme.sync_gpui_theme(cx);

        let interner = Arc::clone(&services.interner);
        let mut shell = Self {
            window_id,
            app_state,
            registry,
            services,
            entries: Arc::new(Vec::new()),
            shell_parsing_names: Arc::new(HashMap::new()),
            loaded_location: None,
            interner,
            watcher: None,
            scan_gen: Arc::new(AtomicU64::new(0)),
            is_loading: false,
            load_error: None,
            pending_refresh: false,
            pending_delete: None,
            sidebar: SidebarState::load_fast(pinned_folders, pinned_unc_shares),
            file_list,
            preview: PreviewState::new(),
            ai_drawer: AiDrawerState::default(),
            ai_instruction_input,
            ai_category_rename_input,
            settings_modal: SettingsModalState::default(),
            settings_base_url_input,
            settings_model_input,
            settings_api_key_input,
            provider_store,
            journal_store,
            incomplete_txs,
            dismissed_recovery_banner: false,
            _drop_target: drop_target,
            has_vscode: find_vscode_executable().is_some(),
            theme: initial_theme,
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
            ram_mb: initial_ram_mb,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                let mb = query_private_working_set_bytes()
                    .ok()
                    .and_then(|bytes| u32::try_from(bytes / (1024 * 1024)).ok());
                let ok = this
                    .update(cx, |view, cx| {
                        if view.ram_mb != mb {
                            view.ram_mb = mb;
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        })
        .detach();

        window.set_window_title("ExplorerRS");
        window.focus(&shell.focus_handle, cx);
        Self::spawn_sidebar_refresh(window, cx);
        shell.start_directory_load(window, cx);

        shell
    }

    fn spawn_sidebar_refresh(window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move { collect_sidebar_snapshot() })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.sidebar.apply_snapshot(snap);
                cx.notify();
            });
        })
        .detach();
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
            next.sync_gpui_theme(cx);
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

    fn reorder_tab(&mut self, from_index: usize, to_index: usize, cx: &mut Context<Self>) {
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
        let next = {
            let state = self.app_state.borrow();
            let Some(tab) = state
                .window(self.window_id)
                .and_then(explorer_core::WindowState::active_tab)
            else {
                return;
            };
            match tab.view_mode {
                ViewMode::Details => ViewMode::List,
                ViewMode::List => ViewMode::LargeIcons,
                ViewMode::LargeIcons => ViewMode::Details,
            }
        };
        self.set_view_mode(next, cx);
    }

    fn set_view_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        {
            let mut state = self.app_state.borrow_mut();
            let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            else {
                return;
            };
            if tab.view_mode == mode {
                return;
            }
            tab.view_mode = mode;
        }
        cx.notify();
    }

    fn toggle_drawer(&mut self, drawer: RightDrawer, cx: &mut Context<Self>) {
        let now_open = {
            let mut state = self.app_state.borrow_mut();
            let Some(win) = state.window_mut(self.window_id) else {
                return;
            };
            win.toggle_drawer(drawer);
            win.right_drawer() == RightDrawer::AiOrganizer
        };
        if now_open {
            self.prepare_ai_drawer_roots(None);
        }
        self.sync_preview(cx);
        cx.notify();
    }

    fn open_ai_organizer_for(&mut self, explicit_dir: Option<PathBuf>, cx: &mut Context<Self>) {
        {
            let mut state = self.app_state.borrow_mut();
            let Some(win) = state.window_mut(self.window_id) else {
                return;
            };
            if win.right_drawer() != RightDrawer::AiOrganizer {
                win.toggle_drawer(RightDrawer::AiOrganizer);
            }
        }
        self.prepare_ai_drawer_roots(explicit_dir);
        self.sync_preview(cx);
        cx.notify();
    }

    fn prepare_ai_drawer_roots(&mut self, explicit_dir: Option<PathBuf>) {
        let (settings, active_dir) = {
            let state = self.app_state.borrow();
            let dir = state
                .window(self.window_id)
                .and_then(|w| w.active_tab())
                .and_then(|t| match t.location() {
                    Location::Fs(p) => Some(p.clone()),
                    Location::ThisPc | Location::ZipArchive { .. } | Location::Shell { .. } => None,
                });
            (state.settings().clone(), dir)
        };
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
                Arc::clone(&self.services.icon_cache),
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
                    Arc::clone(&self.services.icon_cache),
                    cx,
                );
            }
            Location::ThisPc => {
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
        }
    }

    fn start_directory_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_directory_load_inner(false, window, cx);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Directory load handles in-place refresh scroll preservation, FS streaming, and ZIP listing"
    )]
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
        let is_same_location = self.loaded_location.as_ref() == Some(&location);
        self.loaded_location = Some(location.clone());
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
        if !is_same_location {
            self.entries = Arc::new(Vec::new());
            self.shell_parsing_names = Arc::new(HashMap::new());
            self.file_list
                .scroll_handle
                .0
                .borrow()
                .base_handle
                .set_offset(point(px(0.0), px(0.0)));
        }
        self.watcher = None;
        self.load_error = None;
        self.pending_refresh = false;
        self.file_list.clear_failed_caches();
        if !preserve_search {
            self.sync_preview(cx);
        }

        match location {
            Location::ThisPc => {
                self.shell_parsing_names = Arc::new(HashMap::new());
                Self::spawn_sidebar_refresh(window, cx);
                self.is_loading = false;
                cx.notify();
            }
            Location::Fs(path) => {
                self.shell_parsing_names = Arc::new(HashMap::new());
                self.services.search_coordinator.notify_visited(&path);
                self.is_loading = true;
                self.arm_watcher(&path, window, cx);
                self.spawn_fs_stream(
                    path,
                    generation,
                    sort_col,
                    sort_dir,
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
                self.shell_parsing_names = Arc::new(HashMap::new());
                self.is_loading = true;
                let interner = Arc::clone(&self.interner);
                let scan_gen = Arc::clone(&self.scan_gen);
                let bg_task = cx
                    .background_executor()
                    .spawn(async move { list_archive_dir(&archive_path, &inner_dir, &interner) });
                cx.spawn_in(window, async move |this, cx| {
                    let result = bg_task.await;
                    let _ = this.update(cx, |view, cx| {
                        if view.scan_gen.load(Ordering::Acquire) != generation {
                            return;
                        }
                        match result {
                            Ok(mut items) => {
                                sort_entries(&mut items, sort_col, sort_dir, true, &view.interner);
                                view.entries = Arc::new(items);
                            }
                            Err(err) => {
                                tracing::warn!(?err, "failed to list archive directory");
                                view.load_error = Some(err.to_string());
                            }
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
            Location::Shell { parsing_name, .. } => {
                self.is_loading = true;
                self.spawn_shell_stream(parsing_name, generation, sort_col, sort_dir, window, cx);
                cx.notify();
            }
        }
    }

    fn spawn_shell_stream(
        &self,
        parsing_name: String,
        generation: u64,
        sort_col: SortColumn,
        sort_dir: SortDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (batch_tx, batch_rx) = unbounded::<Vec<ShellEntry>>();
        let (err_tx, err_rx) = crossbeam_channel::bounded::<String>(1);
        let interner = Arc::clone(&self.interner);
        let scan_gen = Arc::clone(&self.scan_gen);

        let interner_bg = Arc::clone(&interner);
        let _ = std::thread::Builder::new()
            .name(format!("explorer-shell-stream-{generation}"))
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
                    let _ = err_tx.send(err.to_string());
                }
            });

        cx.spawn_in(window, async move |this, cx| {
            let mut staged_files: Vec<FileEntry> = Vec::new();
            let mut staged_map: HashMap<CompactString, String> = HashMap::new();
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
                            staged_map.insert(se.file.name.clone(), se.parsing_name);
                            staged_files.push(se.file);
                            received_any = true;
                        }
                    }

                    let stream_err = if disconnected && staged_files.is_empty() {
                        err_rx.try_recv().ok()
                    } else {
                        None
                    };

                    let snapshot_files = if received_any || disconnected {
                        let mut sorted = staged_files.clone();
                        sort_entries(&mut sorted, sort_col, sort_dir, true, &interner);
                        Some(Arc::new(sorted))
                    } else {
                        None
                    };
                    let snapshot_map = if received_any || disconnected {
                        Some(Arc::new(staged_map.clone()))
                    } else {
                        None
                    };

                    let ok = this
                        .update(cx, |view, cx| {
                            if view.scan_gen.load(Ordering::Acquire) != generation {
                                return;
                            }
                            if let Some(map) = snapshot_map {
                                view.shell_parsing_names = map;
                            }
                            if let Some(entries) = snapshot_files {
                                view.entries = entries;
                            }
                            if disconnected {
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
                    .timer(Duration::from_millis(24))
                    .await;
            }
        })
        .detach();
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

    #[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
    fn spawn_fs_stream(
        &self,
        path: std::path::PathBuf,
        generation: u64,
        sort_col: SortColumn,
        sort_dir: SortDirection,
        include_hidden: bool,
        preserve_existing: bool,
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
                    } else if !preserve_existing && !published_initial && !staged.is_empty() {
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
        if self.pending_delete.is_some() {
            self.execute_confirmed_delete(window, cx);
            return;
        }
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
        if self.pending_delete.is_some() {
            self.pending_delete = None;
            window.focus(&self.file_list.focus_handle, cx);
            cx.notify();
            return;
        }
        if self.address_editing {
            self.address_editing = false;
            window.focus(&self.file_list.focus_handle, cx);
            cx.notify();
            return;
        }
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

    fn clear_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.file_list.context_menu = None;
        self.file_list.selection_anchor = None;
        let had_selection = {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
                .is_some_and(|tab| {
                    let non_empty = !tab.selection().is_empty();
                    tab.clear_selection();
                    non_empty
                })
        };
        window.focus(&self.file_list.focus_handle, cx);
        if had_selection {
            self.sync_preview(cx);
        }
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

    #[expect(
        clippy::too_many_lines,
        reason = "Dispatches opening entries across search hits, filesystem, archives, shortcuts, and shell namespaces"
    )]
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
                .is_some_and(is_supported_archive_ext)
            {
                self.navigate_active_tab(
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
                    .is_some_and(|ext| is_supported_archive_ext(ext.as_str()))
                {
                    self.navigate_active_tab(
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
                    self.navigate_active_tab(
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
            Location::Shell { .. } => {
                let Some(child_parsing) = self.shell_parsing_names.get(&entry.name).cloned() else {
                    return;
                };
                if child_parsing.is_empty() {
                    return;
                }
                if entry.flags.is_dir() {
                    if child_parsing.starts_with(r"\\")
                        || (child_parsing.len() >= 3 && child_parsing.as_bytes()[1] == b':')
                    {
                        self.navigate_active_tab(
                            Location::Fs(PathBuf::from(child_parsing)),
                            window,
                            cx,
                        );
                    } else {
                        self.navigate_active_tab(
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
        self.file_list.context_menu = None;
        self.pending_delete = Some(PendingDeleteConfirmation { paths, permanent });
        window.focus(&self.file_list.focus_handle, cx);
        cx.notify();
    }

    fn execute_confirmed_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.pending_delete.take() else {
            return;
        };
        cx.notify();

        let Some(worker) = self.services.shell_op_worker.clone() else {
            return;
        };
        let hwnd = window_hwnd(window);
        let op = if pending.permanent {
            ShellOpKind::DeletePermanent {
                paths: pending.paths,
            }
        } else {
            ShellOpKind::Recycle {
                paths: pending.paths,
            }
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

    #[expect(
        clippy::too_many_lines,
        reason = "Fluent 2 Delete Confirmation modal builds header, item summary pill, and action buttons"
    )]
    fn render_delete_confirm_overlay(&self, entity: &Entity<Self>) -> Option<AnyElement> {
        let pending = self.pending_delete.as_ref()?;
        let theme = self.theme;
        let locale = self.locale;
        let count = pending.paths.len();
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

        let first_name = pending
            .paths
            .first()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .or_else(|| {
                pending
                    .paths
                    .first()
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        let summary_text = if count == 1 {
            first_name
        } else {
            format!(
                "{first_name} (+{} {})",
                count - 1,
                tr(locale, TextKey::StatusItems)
            )
        };

        let e_backdrop = entity.clone();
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
            div()
                .id("delete-confirm-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x0000_0088))
                .flex()
                .items_center()
                .justify_center()
                .on_click(move |_, _, cx| {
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
                )
                .into_any_element(),
        )
    }

    fn context_menu_pin_target(&self, menu: &ContextMenuState) -> Option<(PathBuf, bool)> {
        let folder_path = match menu.target_index {
            Some(idx) if self.search_active => {
                let hit = self.search_results.hits().get(idx)?;
                if !hit.flags.is_dir() {
                    return None;
                }
                hit.path.clone()
            }
            Some(idx) => {
                let entry = self.entries.get(idx)?;
                if !entry.flags.is_dir() {
                    return None;
                }
                let Location::Fs(dir) = self.active_location()? else {
                    return None;
                };
                dir.join(entry.name.as_str())
            }
            None => {
                let Location::Fs(dir) = self.active_location()? else {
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

    fn toggle_pin_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let key = normalize_pin_key(&path);
        let is_unc = path.to_string_lossy().starts_with(r"\\");
        let already_pinned = self.sidebar.is_pinned_folder(&path);

        let mut should_unpin_windows = None;
        let (next_pinned_folders, next_pinned_unc, settings_snapshot) = {
            let mut state = self.app_state.borrow_mut();
            let settings = state.settings_mut();
            let removed_local = {
                let before = settings.pinned_folders.len();
                settings
                    .pinned_folders
                    .retain(|p| normalize_pin_key(p) != key);
                settings.pinned_folders.len() != before
            };
            let removed_unc = {
                let before = settings.pinned_unc_shares.len();
                settings
                    .pinned_unc_shares
                    .retain(|p| normalize_pin_key(p) != key);
                settings.pinned_unc_shares.len() != before
            };

            if already_pinned {
                if !removed_local && !removed_unc {
                    should_unpin_windows = Some(path);
                }
            } else if is_unc {
                settings.pinned_unc_shares.push(path);
            } else {
                settings.pinned_folders.push(path);
            }

            (
                settings.pinned_folders.clone(),
                settings.pinned_unc_shares.clone(),
                settings.clone(),
            )
        };

        if let Some(win_unpin_path) = should_unpin_windows {
            self.sidebar.remove_windows_pinned(&win_unpin_path);
            cx.background_executor()
                .spawn(async move {
                    if let Err(err) = unpin_from_windows_quick_access(&win_unpin_path) {
                        tracing::debug!(
                            ?err,
                            path = %win_unpin_path.display(),
                            "failed to unpin folder from Windows Quick Access"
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
            .set_pinned(next_pinned_folders, next_pinned_unc);
        cx.notify();
    }

    fn open_properties_selected(&self, window: &Window) {
        let hwnd = window_hwnd(window);
        let paths = self.selected_paths();
        if let Some(first) = paths.first() {
            open_properties_dialog_async(first.clone(), hwnd);
            return;
        }
        if matches!(self.active_location(), Some(Location::Shell { .. })) {
            let first_idx = {
                let state = self.app_state.borrow();
                state
                    .window(self.window_id)
                    .and_then(|w| w.active_tab())
                    .and_then(|t| t.selection().first().copied())
            };
            if let Some(idx) = first_idx
                && let Some(entry) = self.entries.get(idx)
                && let Some(parsing) = self.shell_parsing_names.get(&entry.name).cloned()
                && !parsing.is_empty()
            {
                invoke_shell_item_verb_async(parsing, "properties".to_owned(), hwnd);
            }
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
            self.invoke_windows_shell_menu(pos, window, cx);
            return;
        }

        self.file_list.context_menu = Some(ContextMenuState {
            position: pos,
            target_index,
        });
        cx.notify();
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
                // Refresh Quick Access / pinned folders in case the user pinned a folder via the
                // classic Windows Shell Menu.
                view.sidebar.apply_snapshot(snap);
                cx.notify();
            });
        })
        .detach();
    }

    fn context_menu_target_folder(&self, menu: Option<&ContextMenuState>) -> Option<PathBuf> {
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
            if let Location::Fs(dir) = self.active_location()?
                && let Some(entry) = self.entries.get(idx)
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

    fn context_menu_archive_target(&self, menu: Option<&ContextMenuState>) -> Option<PathBuf> {
        let idx = menu.and_then(|m| m.target_index)?;
        let path = if self.search_active {
            let hit = self.search_results.hits().get(idx)?;
            if hit.flags.is_dir() {
                return None;
            }
            hit.path.clone()
        } else {
            let Location::Fs(dir) = self.active_location()? else {
                return None;
            };
            let entry = self.entries.get(idx)?;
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

    #[expect(
        clippy::too_many_lines,
        reason = "Dispatches all Windows 11-style context menu actions across filesystem, archives, and Recycle Bin"
    )]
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
                let target_idx = menu.and_then(|m| m.target_index).or_else(|| {
                    let state = self.app_state.borrow();
                    state
                        .window(self.window_id)
                        .and_then(|w| w.active_tab())
                        .and_then(|t| t.selection().first().copied())
                });
                if let Some(idx) = target_idx {
                    self.handle_open_index(idx, window, cx);
                }
            }
            ContextMenuAction::OpenInNewTab => {
                if let Some(folder) = self.context_menu_target_folder(menu.as_ref()) {
                    self.open_tab_at(Location::Fs(folder), window, cx);
                } else if matches!(self.active_location(), Some(Location::Shell { .. }))
                    && let Some(idx) = menu.and_then(|m| m.target_index)
                    && let Some(entry) = self.entries.get(idx).cloned()
                    && entry.flags.is_dir()
                    && let Some(parsing) = self.shell_parsing_names.get(&entry.name).cloned()
                    && !parsing.is_empty()
                {
                    let loc = if parsing.starts_with(r"\\")
                        || (parsing.len() >= 3 && parsing.as_bytes()[1] == b':')
                    {
                        Location::Fs(PathBuf::from(parsing))
                    } else {
                        Location::Shell {
                            parsing_name: parsing,
                            display_name: entry.name,
                        }
                    };
                    self.open_tab_at(loc, window, cx);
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
            ContextMenuAction::Cut => self.copy_or_cut_selected(ClipboardOp::Cut, cx),
            ContextMenuAction::Copy => self.copy_or_cut_selected(ClipboardOp::Copy, cx),
            ContextMenuAction::Paste => self.paste_clipboard(window, cx),
            ContextMenuAction::Rename => self.begin_inline_rename(window, cx),
            ContextMenuAction::Delete => self.delete_selected(false, window, cx),
            ContextMenuAction::RestoreItem => {
                if let Some(idx) = menu.and_then(|m| m.target_index)
                    && let Some(entry) = self.entries.get(idx)
                    && let Some(parsing) = self.shell_parsing_names.get(&entry.name).cloned()
                {
                    let hwnd = window_hwnd(window);
                    cx.spawn_in(window, async move |this, cx| {
                        let res = cx
                            .background_executor()
                            .spawn(
                                async move { invoke_shell_item_verb(&parsing, "undelete", hwnd) },
                            )
                            .await;
                        let _ = this.update_in(cx, |view, window, cx| {
                            if let Err(err) = res {
                                tracing::warn!(?err, "failed to restore item from Recycle Bin");
                            } else {
                                view.refresh_active_tab(window, cx);
                            }
                        });
                    })
                    .detach();
                }
            }
            ContextMenuAction::EmptyRecycleBin => {
                let hwnd = window_hwnd(window);
                cx.spawn_in(window, async move |this, cx| {
                    let res = cx
                        .background_executor()
                        .spawn(async move { empty_recycle_bin(hwnd) })
                        .await;
                    let _ = this.update_in(cx, |view, window, cx| {
                        if let Err(err) = res {
                            tracing::warn!(?err, "failed to empty Recycle Bin");
                        } else {
                            view.refresh_active_tab(window, cx);
                        }
                    });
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
            ContextMenuAction::OpenInVsCode => {
                if let Some(dir) = self.context_menu_target_folder(menu.as_ref()) {
                    let target = self.selected_paths().into_iter().next().unwrap_or(dir);
                    open_in_vscode(&target);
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
            ContextMenuAction::Properties => self.open_properties_selected(window),
            ContextMenuAction::WindowsShellMenu => {
                if let Some(m) = menu {
                    self.invoke_windows_shell_menu(m.position, window, cx);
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
        let e_sidebar_unpin = entity.clone();
        let sidebar = render_sidebar(
            &self.sidebar,
            &location,
            self.theme,
            self.locale,
            move |dest, window, cx| {
                e_sidebar.update(cx, |this, cx| this.navigate_active_tab(dest, window, cx));
            },
            move |path, _, cx| {
                e_sidebar_unpin.update(cx, |this, cx| this.toggle_pin_folder(path, cx));
            },
        );

        let viewport_size = window.viewport_size();
        let drawer_w = match right_drawer {
            RightDrawer::Preview => px(380.0),
            RightDrawer::AiOrganizer => px(360.0),
            RightDrawer::Closed => px(0.0),
        };
        let canvas_width = (viewport_size.width - px(244.0) - drawer_w).max(px(200.0));

        let body = self.render_body(
            &entity,
            &location,
            sidebar,
            &selection,
            view_mode,
            sort_column,
            sort_direction,
            right_drawer,
            canvas_width,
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
            Location::ThisPc | Location::ZipArchive { .. } | Location::Shell { .. } => true,
        };
        let e_status_view = entity.clone();
        let status_bar = render_status_bar(
            total_items,
            selected_count,
            self.is_loading || self.search_loading,
            view_mode,
            index_ready,
            self.ram_mb,
            self.theme,
            self.locale,
            move |mode, _, cx| {
                e_status_view.update(cx, |this, cx| this.set_view_mode(mode, cx));
            },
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
            .child(toolbar);

        if let Some(banner) = self.render_crash_recovery_banner(&entity) {
            root = root.child(banner);
        }

        root = root.child(body).child(status_bar);

        if let Some(modal) = self.render_ai_payload_modal(&entity, cx) {
            root = root.child(modal);
        }

        if let Some(settings_overlay) = self.render_settings_overlay(&entity) {
            root = root.child(settings_overlay);
        }

        if let Some(delete_overlay) = self.render_delete_confirm_overlay(&entity) {
            root = root.child(delete_overlay);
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
                    self.entries.get(idx).is_some_and(|e| e.flags.is_dir())
                }
            });
            let is_archive_target = self.context_menu_archive_target(Some(menu)).is_some();
            let e_act = entity.clone();
            let e_dismiss = entity;
            root = root.child(render_context_menu_overlay(
                menu,
                ContextMenuProps {
                    has_selection: selected_count > 0,
                    has_clipboard,
                    has_vscode: self.has_vscode,
                    search_active: self.search_active,
                    is_folder_target,
                    is_archive_target,
                    is_recycle_bin,
                    pin_state,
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
        let e_reorder = entity.clone();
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
                reorder: Box::new(move |from_index, to_index, _, cx| {
                    e_reorder.update(cx, |this, cx| this.reorder_tab(from_index, to_index, cx));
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
        right_drawer: RightDrawer,
    ) -> gpui_kit::AnyElement {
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
            Location::ThisPc | Location::ZipArchive { .. } | Location::Shell { .. } => None,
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
                open_settings: Box::new(move |window, cx| {
                    e_settings.update(cx, |this, cx| this.open_settings_modal(window, cx));
                }),
            },
        )
    }
    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "Body layout wires sidebar, rounded content canvas, file list callbacks, and right drawer"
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
        viewport_width: Pixels,
    ) -> gpui_kit::Div {
        let main_pane = if *location == Location::ThisPc && !self.search_active {
            self.render_this_pc_view(entity)
        } else {
            let e_clear = entity.clone();
            let e_sel = entity.clone();
            let e_open = entity.clone();
            let e_ctx = entity.clone();
            let e_sort = entity.clone();
            let e_icon = entity.clone();
            let e_large_icon = entity.clone();
            let e_path_icon = entity.clone();
            let e_shell_icon = entity.clone();
            let e_thumb = entity.clone();
            let e_drag = entity.clone();
            let generation = self.active_generation();

            let search_root = if self.search_scope == SearchScope::ActiveFolder {
                match location {
                    Location::Fs(path) => Some(path.as_path()),
                    Location::ThisPc | Location::ZipArchive { .. } | Location::Shell { .. } => None,
                }
            } else {
                None
            };

            render_file_list(
                &self.file_list,
                &FileListRenderProps {
                    location,
                    entries: &self.entries,
                    shell_parsing_names: &self.shell_parsing_names,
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
                    viewport_width,
                    theme: self.theme,
                    locale: self.locale,
                },
                FileListCallbacks {
                    on_clear_selection: Box::new(move |window, cx| {
                        e_clear.update(cx, |this, cx| {
                            this.clear_selection(window, cx);
                        });
                    }),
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
                    on_request_large_icon: Box::new(move |ext_id, ext, is_dir, cx| {
                        e_large_icon.update(cx, |this, cx| {
                            this.file_list
                                .ensure_large_icon_requested(ext_id, ext, is_dir, generation, cx);
                        });
                    }),
                    on_request_path_icon: Box::new(move |path, flags, cx| {
                        e_path_icon.update(cx, |this, cx| {
                            this.file_list
                                .ensure_path_icon_requested(path, flags, generation, cx);
                        });
                    }),
                    on_request_shell_icon: Box::new(move |parsing_name, cx| {
                        e_shell_icon.update(cx, |this, cx| {
                            this.file_list.ensure_shell_icon_requested(
                                parsing_name,
                                generation,
                                cx,
                            );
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

        let content_canvas = div()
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
            .child(main_pane);

        let mut body = div()
            .flex_1()
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(sidebar)
            .child(content_canvas);

        match right_drawer {
            RightDrawer::Preview => {
                body = body.child(render_preview_drawer(
                    &self.preview,
                    self.theme,
                    self.locale,
                ));
            }
            RightDrawer::AiOrganizer => {
                body = body.child(self.build_ai_drawer(entity));
            }
            RightDrawer::Closed => {}
        }

        body
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Home / This PC dashboard renders Quick Access cards, Drive cards, and Network cards"
    )]
    fn render_this_pc_view(&self, entity: &Entity<Self>) -> AnyElement {
        let theme = self.theme;
        let locale = self.locale;

        // Section 1: Quick Access Folder Cards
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
                    .id(("this-pc-qa-card", idx))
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
                            this.navigate_active_tab(target.clone(), window, cx);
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
                    .id(("this-pc-pin-card", idx))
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
                            this.navigate_active_tab(target.clone(), window, cx);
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

        // Section 2: Devices & Drives Cards
        let mut drives_grid = div().flex().flex_row().flex_wrap().gap(px(14.0));
        for (idx, drive) in self.sidebar.drives.iter().enumerate() {
            let target = Location::Fs(drive.root.clone());
            let root_str = drive.root.to_string_lossy();
            let short_root = root_str.trim_end_matches('\\').to_owned();
            let display_name = if drive.label.is_empty() {
                tr(locale, TextKey::DriveLocal).to_owned()
            } else {
                drive.label.to_string()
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
            let is_low_space = used_ratio > 0.88;
            let bar_color = if is_low_space {
                palette::DRIVE_WARNING
            } else {
                palette::DRIVE
            };

            let free_text = format_bytes(drive.free_bytes, locale);
            let total_text = format_bytes(drive.total_bytes, locale);
            let subtitle = format!(
                "{free_text} {} / {total_text}",
                tr(locale, TextKey::DriveFree)
            );
            let e_nav = entity.clone();

            drives_grid = drives_grid.child(
                div()
                    .id(("this-pc-drive-card", idx))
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
                            this.navigate_active_tab(target.clone(), window, cx);
                        });
                    })
                    .child(render_tinted_badge(
                        AppIcon::HardDrive,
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
                                            .text_color(rgb(if is_low_space {
                                                palette::DRIVE_WARNING
                                            } else {
                                                theme.text_muted
                                            }))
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
            .id("this-pc-landing")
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

        if !self.sidebar.network_locations.is_empty() {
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
                let card = div()
                    .id(("this-pc-net-card", idx))
                    .w(px(268.0))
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
                            this.navigate_active_tab(dest, window, cx);
                        });
                    })
                    .child(render_tinted_badge(
                        AppIcon::Network,
                        38.0,
                        18.0,
                        palette::NETWORK,
                        theme.dwm_dark,
                    ))
                    .child(text_col);
                net_grid = net_grid.child(card);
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
                            .child(tr(locale, TextKey::NetworkLocations)),
                    )
                    .child(net_grid),
            );
        }

        page.into_any_element()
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

impl ExplorerWindow {
    fn active_provider_config(&self) -> ProviderConfig {
        let mut cfg = self
            .provider_store
            .active_profile()
            .cloned()
            .unwrap_or_else(|| ProviderProfileStore::default().profiles[0].clone());
        cfg.is_local = cfg.kind == ProviderKind::OpenAiCompat && cfg.is_local;
        cfg
    }

    fn current_fs_dir(&self) -> Option<PathBuf> {
        let state = self.app_state.borrow();
        state
            .window(self.window_id)
            .and_then(|w| w.active_tab())
            .and_then(|t| match t.location() {
                Location::Fs(p) => Some(p.clone()),
                Location::ThisPc | Location::ZipArchive { .. } | Location::Shell { .. } => None,
            })
    }

    fn render_crash_recovery_banner(&self, entity: &Entity<Self>) -> Option<AnyElement> {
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
    fn build_ai_drawer(&self, entity: &Entity<Self>) -> AnyElement {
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

    fn render_ai_payload_modal(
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
            self.refresh_active_tab_background(window, cx);
        }
    }

    fn open_settings_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = self.app_state.borrow().settings().clone();
        self.settings_modal.open(&settings, &self.provider_store);
        self.sync_settings_inputs(window, cx);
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

        self.provider_store = self.settings_modal.provider_store.clone();
        self.locale = new_settings.locale.unwrap_or_else(detect_system_locale);
        self.theme = FluentTheme::for_preference(new_settings.theme);
        self.theme.sync_gpui_theme(cx);
        if let Err(err) = apply_mica_alt_to_window(window, self.theme.dwm_dark) {
            tracing::debug!(?err, "failed to update Mica Alt dark mode");
        }
        self.ai_drawer.seed_from_settings(&new_settings);
        {
            let mut state = self.app_state.borrow_mut();
            *state.settings_mut() = new_settings;
        }
        self.settings_modal.is_open = false;
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Wires GPUI callbacks for Settings modal controls"
    )]
    fn render_settings_overlay(&self, entity: &Entity<Self>) -> Option<AnyElement> {
        let e_close = entity.clone();
        let e_save = entity.clone();
        let e_locale = entity.clone();
        let e_theme = entity.clone();
        let e_thumb = entity.clone();
        let e_search = entity.clone();
        let e_journal = entity.clone();
        let e_sel_prof = entity.clone();
        let e_add_prof = entity.clone();
        let e_kind = entity.clone();
        let e_local = entity.clone();
        let e_save_key = entity.clone();
        let e_clear_key = entity.clone();

        render_settings_modal(
            &self.settings_modal,
            &self.settings_base_url_input,
            &self.settings_model_input,
            &self.settings_api_key_input,
            self.theme,
            self.locale,
            SettingsModalCallbacks {
                on_close: Box::new(move |_, cx| {
                    e_close.update(cx, |this, cx| {
                        this.settings_modal.is_open = false;
                        cx.notify();
                    });
                }),
                on_save: Box::new(move |window, cx| {
                    e_save.update(cx, |this, cx| this.save_settings_modal(window, cx));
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
