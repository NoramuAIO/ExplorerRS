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
use std::time::{Duration, Instant};

use compact_str::CompactString;
use crossbeam_channel::{Sender, TryRecvError as CrossbeamTryRecvError, unbounded};
use directories::ProjectDirs;
use explorer_ai::{
    JournalStore, OrganizationPreset, ProviderConfig, ProviderKind, ScanDepth, ScanSnapshot,
    TransactionSummary, scan_for_organization,
};
use explorer_core::{
    AiLanguageMode, AppState, ClipboardIntent, ClipboardOp, CloseTabOutcome, Locale, RightDrawer,
    SortColumn, SortDirection, TabId, TabState, TextKey, ThemePreference, ViewMode, WindowId,
    default_settings_path, detect_system_locale, format_bytes, save_settings_atomic, sort_entries,
    tr,
};
use explorer_fs::{
    DirChunk, DirWatcher, DropEffect, DropSink, DropTargetRegistration, ExtInterner, FileEntry,
    IconCache, Location, OleDragDropBridge, QuickAccessKind, ReadOptions, ShellEntry, ShellOpKind,
    ShellOpWorker, ThumbnailCache, WatchEvent, empty_recycle_bin, extract_archive_all,
    extract_archive_entry_to_temp, invoke_shell_item_verb, invoke_shell_item_verb_async,
    is_supported_archive_ext, list_archive_dir, open_path_default_async,
    open_properties_dialog_async, open_shell_target_async, resolve_shortcut_target,
    set_file_read_only_hidden, stream_directory, stream_shell_namespace,
    unpin_from_windows_quick_access,
};
use explorer_search::{SearchBackend, SearchCoordinator, SearchHit};
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext, Bounds, ClipboardItem, Context, Entity,
    FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, ParentElement, Pixels,
    Point, Render, ScrollStrategy, StatefulInteractiveElement, Styled, Subscription, Task, TaskExt,
    WeakEntity, Window, WindowBackgroundAppearance, WindowBounds, div, point, px, relative, rgb,
    rgba, size,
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
    CutSelected, DeletePermanentSelected, DeleteSelected, FileListCallbacks, FileListRenderCaches,
    FileListRenderProps, FileListState, NewFolder, OpenProperties, OpenSelected, PasteClipboard,
    RenameSelected, SelectAll, ShellMenuRequestPayload, UndoAction, UndoFileOp,
    compute_grid_columns, filename_stem_selection_range, find_vscode_executable, open_in_terminal,
    open_in_vscode, render_context_menu_overlay, render_file_list, rgba_to_render_image,
    run_shell_menu_helper, validate_windows_filename,
};
use crate::icons::{
    AppIcon, location_icon_and_color, palette, quick_access_icon_and_color, render_icon,
    render_tinted_badge,
};
use crate::ipc::{IpcCommand, IpcServer};
use crate::preview_drawer::{PreviewState, render_preview_drawer};
use crate::properties_modal::{
    PropertiesModalCallbacks, PropertiesModalState, SizeProgress, compute_recursive_size,
    render_properties_modal,
};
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
    CloseSplitPane, CloseTab, FocusAddressBar, FocusNextPane, FocusPane1, FocusPane2, FocusPane3,
    FocusPane4, FocusPane5, FocusPane6, FocusSearch, NavigateBack, NavigateForward, NavigateUp,
    NewTab, NewWindow, NextTab, Refresh, SplitPane as SplitPaneAction, TitlebarCallbacks,
    ToggleAiOrganizer, TogglePreview, render_titlebar, tab_title,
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

/// Maximum number of simultaneous folders open in split-pane view (1..=6).
pub const MAX_SPLIT_PANES: usize = 6;

/// Independent split-pane state (panes 2..=6) alongside the primary active-tab pane.
struct SplitPane {
    id: u64,
    tab: TabState,
    entries: Arc<Vec<FileEntry>>,
    shell_parsing_names: Arc<HashMap<CompactString, String>>,
    loaded_location: Option<Location>,
    watcher: Option<DirWatcher>,
    scan_gen: Arc<AtomicU64>,
    is_loading: bool,
    load_error: Option<String>,
    pending_refresh: bool,
    file_list: FileListState,
    _rename_sub: Subscription,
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

/// Main `ExplorerRS` window view owning tab chrome, 1..=6 split panes, directory streaming, and
/// file watcher state.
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
    properties_modal: Option<PropertiesModalState>,
    extra_panes: Vec<SplitPane>,
    active_pane: usize,
    next_pane_id: u64,
    pub(crate) render_caches: FileListRenderCaches,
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

        let render_caches = FileListRenderCaches::new(
            Arc::clone(&services.icon_cache),
            Arc::clone(&services.thumbnail_cache),
        );
        let file_list = FileListState::new(rename_input, cx.focus_handle());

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
            properties_modal: None,
            extra_panes: Vec::new(),
            active_pane: 0,
            next_pane_id: 1,
            render_caches,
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

    /// Returns the total number of open split panes (`1..=MAX_SPLIT_PANES`).
    #[must_use]
    pub fn pane_count(&self) -> usize {
        1 + self.extra_panes.len()
    }

    fn pane_id_at(&self, pane_idx: usize) -> u64 {
        if pane_idx == 0 {
            0
        } else {
            self.extra_panes.get(pane_idx - 1).map_or(0, |p| p.id)
        }
    }

    fn pane_index_by_id(&self, pane_id: u64) -> Option<usize> {
        if pane_id == 0 {
            Some(0)
        } else {
            self.extra_panes
                .iter()
                .position(|p| p.id == pane_id)
                .map(|i| i + 1)
        }
    }

    fn pane_location(&self, pane_idx: usize) -> Option<Location> {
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

    fn pane_entries(&self, pane_idx: usize) -> &Arc<Vec<FileEntry>> {
        if pane_idx == 0 {
            &self.entries
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or(&self.entries, |p| &p.entries)
        }
    }

    fn pane_entries_mut(&mut self, pane_idx: usize) -> &mut Arc<Vec<FileEntry>> {
        if pane_idx == 0 {
            &mut self.entries
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            &mut p.entries
        } else {
            &mut self.entries
        }
    }

    fn pane_shell_parsing_names(&self, pane_idx: usize) -> &Arc<HashMap<CompactString, String>> {
        if pane_idx == 0 {
            &self.shell_parsing_names
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or(&self.shell_parsing_names, |p| &p.shell_parsing_names)
        }
    }

    fn pane_file_list(&self, pane_idx: usize) -> &FileListState {
        if pane_idx == 0 {
            &self.file_list
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or(&self.file_list, |p| &p.file_list)
        }
    }

    fn pane_file_list_mut(&mut self, pane_idx: usize) -> &mut FileListState {
        if pane_idx == 0 {
            &mut self.file_list
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            &mut p.file_list
        } else {
            &mut self.file_list
        }
    }

    fn pane_selection(&self, pane_idx: usize) -> Vec<usize> {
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

    fn set_pane_selection<I: IntoIterator<Item = usize>>(&mut self, pane_idx: usize, indices: I) {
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

    fn clear_pane_selection(&mut self, pane_idx: usize) -> bool {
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

    fn pane_view_mode(&self, pane_idx: usize) -> ViewMode {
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

    fn pane_sort(&self, pane_idx: usize) -> (SortColumn, SortDirection) {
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

    fn pane_can_go_back(&self, pane_idx: usize) -> bool {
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

    fn pane_can_go_forward(&self, pane_idx: usize) -> bool {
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

    fn pane_is_loading(&self, pane_idx: usize) -> bool {
        if pane_idx == 0 {
            self.is_loading
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .is_some_and(|p| p.is_loading)
        }
    }

    fn pane_load_error(&self, pane_idx: usize) -> Option<&str> {
        if pane_idx == 0 {
            self.load_error.as_deref()
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .and_then(|p| p.load_error.as_deref())
        }
    }

    fn pane_scan_gen(&self, pane_idx: usize) -> Arc<AtomicU64> {
        if pane_idx == 0 {
            Arc::clone(&self.scan_gen)
        } else {
            self.extra_panes
                .get(pane_idx - 1)
                .map_or_else(|| Arc::clone(&self.scan_gen), |p| Arc::clone(&p.scan_gen))
        }
    }

    fn focus_pane(&mut self, pane_idx: usize, window: &mut Window, cx: &mut Context<Self>) {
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
        }
        cx.notify();
    }

    fn add_split_pane(&mut self, dest: Location, window: &mut Window, cx: &mut Context<Self>) {
        if self.pane_count() >= MAX_SPLIT_PANES {
            return;
        }
        let pane_id = self.next_pane_id;
        self.next_pane_id = self.next_pane_id.saturating_add(1);
        let default_view = self.pane_view_mode(self.active_pane);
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
        let file_list = FileListState::new(rename_input, cx.focus_handle());
        let pane = SplitPane {
            id: pane_id,
            tab: TabState::new(TabId(pane_id), dest, default_view),
            entries: Arc::new(Vec::new()),
            shell_parsing_names: Arc::new(HashMap::new()),
            loaded_location: None,
            watcher: None,
            scan_gen: Arc::new(AtomicU64::new(0)),
            is_loading: false,
            load_error: None,
            pending_refresh: false,
            file_list,
            _rename_sub: rename_sub,
        };
        self.extra_panes.push(pane);
        let new_idx = self.pane_count() - 1;
        self.active_pane = new_idx;
        self.address_editing = false;
        self.start_pane_directory_load(new_idx, false, window, cx);
        let focus = self.pane_file_list(new_idx).focus_handle.clone();
        window.focus(&focus, cx);
        cx.notify();
    }

    fn close_split_pane(&mut self, pane_idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.pane_count() <= 1 || pane_idx >= self.pane_count() {
            return;
        }
        self.file_list.context_menu = None;
        if pane_idx == 0 {
            let promoted = self.extra_panes.remove(0);
            let next_loc = promoted.tab.location().clone();
            let next_view = promoted.tab.view_mode;
            let next_sort_col = promoted.tab.sort_column;
            let next_sort_dir = promoted.tab.sort_direction;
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
                }
            }
            if self.active_pane > 0 {
                self.active_pane = self.active_pane.saturating_sub(1);
            }
            self.start_pane_directory_load(0, false, window, cx);
        } else {
            self.extra_panes.remove(pane_idx - 1);
            if self.active_pane == pane_idx {
                self.active_pane = pane_idx.saturating_sub(1);
            } else if self.active_pane > pane_idx {
                self.active_pane = self.active_pane.saturating_sub(1);
            }
        }
        let focus = self.pane_file_list(self.active_pane).focus_handle.clone();
        window.focus(&focus, cx);
        self.sync_preview(cx);
        cx.notify();
    }

    fn open_tab_at(&mut self, loc: Location, window: &mut Window, cx: &mut Context<Self>) {
        let opened = {
            let mut state = self.app_state.borrow_mut();
            state.open_tab_in_window(self.window_id, loc).is_ok()
        };
        if opened {
            self.active_pane = 0;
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
        self.navigate_pane(self.active_pane, dest, window, cx);
    }

    fn navigate_pane(
        &mut self,
        pane_idx: usize,
        dest: Location,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count() {
            return;
        }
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

    fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    fn go_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.go_up_pane(self.active_pane, window, cx);
    }

    fn go_up_pane(&mut self, pane_idx: usize, window: &mut Window, cx: &mut Context<Self>) {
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

    fn refresh_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_pane_inner(self.active_pane, false, window, cx);
    }

    fn refresh_pane_background(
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

    fn activate_tab(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let ok = {
            let mut state = self.app_state.borrow_mut();
            state
                .window_mut(self.window_id)
                .is_some_and(|w| w.activate_tab(tab_id).is_ok())
        };
        if ok {
            self.active_pane = 0;
            self.address_editing = false;
            self.start_directory_load(window, cx);
        }
    }

    fn close_tab(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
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
                self.active_pane = 0;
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
            self.active_pane = 0;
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

    fn cycle_sort(&mut self, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let (col, dir) = if pane_idx == 0 {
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
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            if p.tab.sort_direction == SortDirection::Ascending {
                p.tab.sort_direction = SortDirection::Descending;
            } else {
                p.tab.sort_direction = SortDirection::Ascending;
                p.tab.sort_column = match p.tab.sort_column {
                    SortColumn::Name => SortColumn::Modified,
                    SortColumn::Modified => SortColumn::Kind,
                    SortColumn::Kind => SortColumn::Size,
                    SortColumn::Size => SortColumn::Name,
                };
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
        let interner = Arc::clone(&self.interner);
        let entries = Arc::make_mut(self.pane_entries_mut(pane_idx));
        sort_entries(entries, col, dir, true, &interner);
        self.sync_preview(cx);
        cx.notify();
    }

    fn cycle_view_mode(&mut self, cx: &mut Context<Self>) {
        let next = match self.pane_view_mode(self.active_pane) {
            ViewMode::Details => ViewMode::List,
            ViewMode::List => ViewMode::LargeIcons,
            ViewMode::LargeIcons => ViewMode::Details,
        };
        self.set_view_mode(next, cx);
    }

    fn set_view_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        if pane_idx == 0 {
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
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            if p.tab.view_mode == mode {
                return;
            }
            p.tab.view_mode = mode;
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
        let settings = self.app_state.borrow().settings().clone();
        let active_dir = self.active_location().and_then(|loc| match loc {
            Location::Fs(p) => Some(p),
            Location::ThisPc | Location::ZipArchive { .. } | Location::Shell { .. } => None,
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

    fn sync_preview(&mut self, cx: &mut Context<Self>) {
        let is_preview_open = {
            let state = self.app_state.borrow();
            state
                .window(self.window_id)
                .is_some_and(|w| w.right_drawer() == RightDrawer::Preview)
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

        let Some(entry) =
            first_selected.and_then(|idx| self.pane_entries(pane_idx).get(idx).cloned())
        else {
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
        self.start_pane_directory_load(0, false, window, cx);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Pane directory load handles in-place scroll preservation, FS streaming, ZIP listing, and Shell streaming"
    )]
    fn start_pane_directory_load(
        &mut self,
        pane_idx: usize,
        preserve_search: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let include_hidden = self.app_state.borrow().settings().show_hidden;
        let pane_id = self.pane_id_at(pane_idx);
        let (location, generation, sort_col, sort_dir) = if pane_idx == 0 {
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
            )
        } else {
            return;
        };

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
            } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                p.entries = Arc::new(Vec::new());
                p.shell_parsing_names = Arc::new(HashMap::new());
            }
            self.pane_file_list(pane_idx)
                .scroll_handle
                .0
                .borrow()
                .base_handle
                .set_offset(point(px(0.0), px(0.0)));
        }

        if pane_idx == 0 {
            self.watcher = None;
            self.load_error = None;
            self.pending_refresh = false;
        } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
            p.watcher = None;
            p.load_error = None;
            p.pending_refresh = false;
        }
        self.render_caches.clear_failed();
        if !preserve_search && pane_idx == self.active_pane {
            self.sync_preview(cx);
        }
        if pane_idx == self.active_pane && !self.address_editing && !preserve_search {
            let focus = self.pane_file_list(pane_idx).focus_handle.clone();
            window.focus(&focus, cx);
        }

        match location {
            Location::ThisPc => {
                if pane_idx == 0 {
                    self.shell_parsing_names = Arc::new(HashMap::new());
                    self.is_loading = false;
                } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                    p.shell_parsing_names = Arc::new(HashMap::new());
                    p.is_loading = false;
                }
                Self::spawn_sidebar_refresh(window, cx);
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
                self.services.search_coordinator.notify_visited(&path);
                self.arm_pane_watcher(pane_idx, pane_id, &path, window, cx);
                self.spawn_pane_fs_stream(
                    pane_id,
                    path,
                    generation,
                    scan_gen,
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
                                sort_entries(&mut items, sort_col, sort_dir, true, &view.interner);
                                *view.pane_entries_mut(pidx) = Arc::new(items);
                            }
                            Err(err) => {
                                tracing::warn!(?err, "failed to list archive directory");
                                if pidx == 0 {
                                    view.load_error = Some(err.to_string());
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    p.load_error = Some(err.to_string());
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
                    window,
                    cx,
                );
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (batch_tx, batch_rx) = unbounded::<Vec<ShellEntry>>();
        let (err_tx, err_rx) = crossbeam_channel::bounded::<String>(1);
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
                            let Some(pidx) = view.pane_index_by_id(pane_id) else {
                                return;
                            };
                            if view.pane_scan_gen(pidx).load(Ordering::Acquire) != generation {
                                return;
                            }
                            if let Some(map) = snapshot_map {
                                if pidx == 0 {
                                    view.shell_parsing_names = map;
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    p.shell_parsing_names = map;
                                }
                            }
                            if let Some(entries) = snapshot_files {
                                *view.pane_entries_mut(pidx) = entries;
                            }
                            if disconnected {
                                if pidx == 0 {
                                    if let Some(err) = stream_err {
                                        view.load_error = Some(err);
                                    }
                                    view.is_loading = false;
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    if let Some(err) = stream_err {
                                        p.load_error = Some(err);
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

    fn arm_pane_watcher(
        &mut self,
        pane_idx: usize,
        pane_id: u64,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (watch_tx, watch_rx) = crossbeam_channel::bounded::<WatchEvent>(32);
        match DirWatcher::start(path.to_path_buf(), Duration::from_millis(200), watch_tx) {
            Ok(watcher) => {
                if pane_idx == 0 {
                    self.watcher = Some(watcher);
                } else if let Some(p) = self.extra_panes.get_mut(pane_idx - 1) {
                    p.watcher = Some(watcher);
                }
                cx.spawn_in(window, async move |this, cx| {
                    loop {
                        match watch_rx.try_recv() {
                            Ok(_event) => {
                                while watch_rx.try_recv().is_ok() {}
                                let alive = this
                                    .update_in(cx, |view, window, cx| {
                                        let Some(pidx) = view.pane_index_by_id(pane_id) else {
                                            return;
                                        };
                                        if view.pane_file_list(pidx).renaming_index.is_some() {
                                            if pidx == 0 {
                                                view.pending_refresh = true;
                                            } else if let Some(p) =
                                                view.extra_panes.get_mut(pidx - 1)
                                            {
                                                p.pending_refresh = true;
                                            }
                                        } else {
                                            view.refresh_pane_background(pidx, window, cx);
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
    fn spawn_pane_fs_stream(
        &self,
        pane_id: u64,
        path: std::path::PathBuf,
        generation: u64,
        scan_gen: Arc<AtomicU64>,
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
                                if pidx == 0 {
                                    if let Some(err) = stream_err {
                                        view.load_error = Some(err);
                                    }
                                    view.is_loading = false;
                                } else if let Some(p) = view.extra_panes.get_mut(pidx - 1) {
                                    if let Some(err) = stream_err {
                                        p.load_error = Some(err);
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

    fn on_split_pane(&mut self, _: &SplitPaneAction, window: &mut Window, cx: &mut Context<Self>) {
        self.add_split_pane(Location::ThisPc, window, cx);
    }

    fn on_close_split_pane(
        &mut self,
        _: &CloseSplitPane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_split_pane(self.active_pane, window, cx);
    }

    fn on_focus_next_pane(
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

    fn on_focus_pane_1(&mut self, _: &FocusPane1, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_pane(0, window, cx);
    }

    fn on_focus_pane_2(&mut self, _: &FocusPane2, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_pane(1, window, cx);
    }

    fn on_focus_pane_3(&mut self, _: &FocusPane3, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_pane(2, window, cx);
    }

    fn on_focus_pane_4(&mut self, _: &FocusPane4, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_pane(3, window, cx);
    }

    fn on_focus_pane_5(&mut self, _: &FocusPane5, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_pane(4, window, cx);
    }

    fn on_focus_pane_6(&mut self, _: &FocusPane6, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_pane(5, window, cx);
    }

    fn on_select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let count = if self.search_active {
            self.search_results.hits().len()
        } else {
            self.pane_entries(pane_idx).len()
        };
        self.set_pane_selection(pane_idx, 0..count);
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
        cx: &mut Context<Self>,
    ) {
        self.open_properties_selected(window, cx);
    }

    fn on_open_selected(&mut self, _: &OpenSelected, window: &mut Window, cx: &mut Context<Self>) {
        if self.properties_modal.is_some() {
            return;
        }
        if self.pending_delete.is_some() {
            self.execute_confirmed_delete(window, cx);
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

    fn on_cancel_inline_edit(
        &mut self,
        _: &CancelInlineEdit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pane_idx = self.active_pane;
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
}

impl ExplorerWindow {
    fn active_location(&self) -> Option<Location> {
        self.pane_location(self.active_pane)
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        let pane_idx = self.active_pane;
        let sel = self.pane_selection(pane_idx);
        if self.search_active {
            return sel
                .iter()
                .filter_map(|&idx| self.search_results.hits().get(idx))
                .map(|hit| hit.path.clone())
                .collect();
        }
        let Some(Location::Fs(dir)) = self.pane_location(pane_idx) else {
            return Vec::new();
        };
        let entries = self.pane_entries(pane_idx);
        sel.iter()
            .filter_map(|&idx| entries.get(idx))
            .map(|e| dir.join(e.name.as_str()))
            .collect()
    }

    fn sort_by_column_for_pane(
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
        let interner = Arc::clone(&self.interner);
        let entries = Arc::make_mut(self.pane_entries_mut(pane_idx));
        sort_entries(entries, col, dir, true, &interner);
        self.sync_preview(cx);
        cx.notify();
    }

    fn clear_selection_for_pane(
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
        }
        cx.notify();
    }

    fn handle_select_entry_for_pane(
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
        cx.notify();
    }

    /// Handles incremental keyboard type-ahead jump (e.g. pressing `'s'` jumps straight to the
    /// nearest file/folder starting with `'s'`, cycling on repeat and narrowing on multi-char
    /// input) as well as Arrow / Home / End selection navigation with automatic scrolling.
    #[expect(
        clippy::too_many_lines,
        reason = "Handles arrow/home/end navigation and Turkish-aware incremental type-ahead jump with grid/list scroll"
    )]
    fn handle_pane_key_down(
        &mut self,
        pane_idx: usize,
        pane_width: Pixels,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if pane_idx >= self.pane_count()
            || self.properties_modal.is_some()
            || self.pending_delete.is_some()
            || self.settings_modal.is_open
            || self.address_editing
            || self.pane_file_list(pane_idx).renaming_index.is_some()
        {
            return;
        }
        self.active_pane = pane_idx;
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
        let grid_cols = if !is_search && view_mode == ViewMode::LargeIcons {
            compute_grid_columns(f32::from(pane_width))
        } else {
            1
        };
        let current = self.pane_selection(pane_idx).first().copied();

        // Arrow / Home / End navigation (no Ctrl/Alt modifiers).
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
                cx.stop_propagation();
                return;
            }
        }

        // Incremental character type-ahead jump (allow Shift or Windows AltGr character input).
        if has_cmd_mod && !event.prefer_character_input {
            return;
        }
        let Some(raw_char_str) = event.keystroke.key_char.as_deref() else {
            return;
        };
        let mut chars = raw_char_str.chars();
        let (Some(ch), None) = (chars.next(), chars.next()) else {
            return;
        };
        if ch.is_control()
            || (ch.is_whitespace()
                && self
                    .pane_file_list(pane_idx)
                    .typeahead
                    .active_query()
                    .is_none())
        {
            return;
        }

        let matched = if is_search {
            let hits = Arc::clone(self.search_results.hits());
            self.pane_file_list_mut(pane_idx).typeahead.push_char(
                ch,
                Instant::now(),
                current,
                hits.len(),
                |i| hits.get(i).map(|h| h.name.as_str()),
            )
        } else {
            let entries = Arc::clone(self.pane_entries(pane_idx));
            self.pane_file_list_mut(pane_idx).typeahead.push_char(
                ch,
                Instant::now(),
                current,
                entries.len(),
                |i| entries.get(i).map(|e| e.name.as_str()),
            )
        };

        let pane_id = self.pane_id_at(pane_idx);
        let seq = self.pane_file_list(pane_idx).typeahead.seq();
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

        if let Some(target_idx) = matched {
            self.select_and_scroll_pane_item(pane_idx, target_idx, grid_cols, false, window, cx);
        } else {
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn select_and_scroll_pane_item(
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
        let scroll_row = target_idx / grid_cols.max(1);
        self.pane_file_list(pane_idx)
            .scroll_handle
            .scroll_to_item(scroll_row, ScrollStrategy::Nearest);
        let focus = self.pane_file_list(pane_idx).focus_handle.clone();
        window.focus(&focus, cx);
        self.sync_preview(cx);
        cx.notify();
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Dispatches opening entries across search hits, filesystem, archives, shortcuts, and shell namespaces"
    )]
    fn handle_open_index_for_pane(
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
            Location::ThisPc => {}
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
            Location::Shell { .. } => {
                let Some(child_parsing) = self
                    .pane_shell_parsing_names(pane_idx)
                    .get(&entry.name)
                    .cloned()
                else {
                    return;
                };
                if child_parsing.is_empty() {
                    return;
                }
                if entry.flags.is_dir() {
                    if child_parsing.starts_with(r"\\")
                        || (child_parsing.len() >= 3 && child_parsing.as_bytes()[1] == b':')
                    {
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

    fn create_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
            return;
        }

        let mut new_entries = (**self.pane_entries(pane_idx)).clone();
        new_entries.push(FileEntry {
            name: compact_str::CompactString::from(candidate.as_str()),
            name_fold: compact_str::CompactString::from(candidate.to_lowercase()),
            ext_id: explorer_fs::ExtId::NONE,
            size: 0,
            modified_ns: 0,
            created_ns: 0,
            flags: explorer_fs::EntryFlags::DIR,
        });
        let (col, dir_sort) = self.pane_sort(pane_idx);
        let interner = Arc::clone(&self.interner);
        sort_entries(&mut new_entries, col, dir_sort, true, &interner);
        let created_idx = new_entries
            .iter()
            .position(|e| e.name.as_str() == candidate)
            .unwrap_or(0);
        *self.pane_entries_mut(pane_idx) = Arc::new(new_entries);
        self.set_pane_selection(pane_idx, std::iter::once(created_idx));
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

    /// Opens the Fluent 2 Dark/Light Properties modal for the selected item(s) in the active pane
    /// (or the active folder itself when nothing is selected), computing recursive folder sizes,
    /// `.lnk` targets, and native icons off the UI thread.
    #[expect(
        clippy::too_many_lines,
        reason = "Opens Fluent 2 Properties modal with async icon, shortcut target, and live recursive folder size calculation"
    )]
    fn open_properties_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane_idx = self.active_pane;
        let fs_paths = self.selected_paths();
        let (modal_state, size_roots, icon_path, icon_shell, shortcut_path) =
            if !fs_paths.is_empty() {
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
                            let item_parsing = self
                                .pane_shell_parsing_names(pane_idx)
                                .get(&entry.name)
                                .cloned();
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
                    Location::ThisPc => return,
                }
            } else {
                return;
            };

        let cancel_flag = Arc::clone(&modal_state.cancel_flag);
        self.properties_modal = Some(modal_state);
        self.file_list.context_menu = None;
        cx.notify();

        // Background icon & shortcut target resolution.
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

        // Background live recursive folder size calculation.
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

    fn render_properties_overlay(&self, entity: &Entity<Self>) -> Option<AnyElement> {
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

    fn open_context_menu_for_pane(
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

    fn context_menu_archive_target(&self, menu: Option<&ContextMenuState>) -> Option<PathBuf> {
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
        if matches!(self.pane_location(pane_idx), Some(Location::Shell { .. }))
            && let Some(idx) = menu.and_then(|m| m.target_index)
            && let Some(entry) = self.pane_entries(pane_idx).get(idx).cloned()
            && entry.flags.is_dir()
            && let Some(parsing) = self
                .pane_shell_parsing_names(pane_idx)
                .get(&entry.name)
                .cloned()
            && !parsing.is_empty()
        {
            return Some(
                if parsing.starts_with(r"\\")
                    || (parsing.len() >= 3 && parsing.as_bytes()[1] == b':')
                {
                    Location::Fs(PathBuf::from(parsing))
                } else {
                    Location::Shell {
                        parsing_name: parsing,
                        display_name: entry.name,
                    }
                },
            );
        }
        None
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
            ContextMenuAction::Cut => self.copy_or_cut_selected(ClipboardOp::Cut, cx),
            ContextMenuAction::Copy => self.copy_or_cut_selected(ClipboardOp::Copy, cx),
            ContextMenuAction::Paste => self.paste_clipboard(window, cx),
            ContextMenuAction::Rename => self.begin_inline_rename(window, cx),
            ContextMenuAction::Delete => self.delete_selected(false, window, cx),
            ContextMenuAction::RestoreItem => {
                if let Some(idx) = menu.and_then(|m| m.target_index)
                    && let Some(entry) = self.pane_entries(pane_idx).get(idx)
                    && let Some(parsing) = self
                        .pane_shell_parsing_names(pane_idx)
                        .get(&entry.name)
                        .cloned()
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
            ContextMenuAction::Properties => self.open_properties_selected(window, cx),
            ContextMenuAction::WindowsShellMenu => {
                if let Some(m) = menu {
                    self.invoke_windows_shell_menu(m.position, window, cx);
                }
            }
        }
    }

    fn start_outbound_drag_for_pane(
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
        let Some(Location::Fs(_)) = self.pane_location(pane_idx) else {
            return;
        };
        let already_selected = self.pane_selection(pane_idx).contains(&idx);
        if !already_selected {
            self.handle_select_entry_for_pane(pane_idx, idx, false, false, window, cx);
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
        let (tabs, active_tab_index, right_drawer, has_clipboard) = {
            let state = self.app_state.borrow();
            let has_clipboard = state.clipboard().is_some();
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
                win.right_drawer(),
                has_clipboard,
            )
        };

        let active_pane = self.active_pane.min(self.pane_count().saturating_sub(1));
        let location = self.pane_location(active_pane).unwrap_or(Location::ThisPc);
        let can_back = self.pane_can_go_back(active_pane);
        let can_fwd = self.pane_can_go_forward(active_pane);
        let can_up = location != Location::ThisPc;
        let view_mode = self.pane_view_mode(active_pane);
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

        let body = self.render_body(&entity, sidebar, right_drawer, canvas_width);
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
            Location::ThisPc | Location::ZipArchive { .. } | Location::Shell { .. } => true,
        };
        let e_status_view = entity.clone();
        let status_bar = render_status_bar(
            total_items,
            selected_count,
            self.pane_is_loading(active_pane) || self.search_loading,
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
            .on_action(cx.listener(Self::on_split_pane))
            .on_action(cx.listener(Self::on_close_split_pane))
            .on_action(cx.listener(Self::on_focus_next_pane))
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

        if let Some(modal) = self.render_ai_payload_modal(&entity, cx) {
            root = root.child(modal);
        }

        if let Some(settings_overlay) = self.render_settings_overlay(&entity) {
            root = root.child(settings_overlay);
        }

        if let Some(delete_overlay) = self.render_delete_confirm_overlay(&entity) {
            root = root.child(delete_overlay);
        }

        if let Some(props_overlay) = self.render_properties_overlay(&entity) {
            root = root.child(props_overlay);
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
                    can_split_pane: self.pane_count() < MAX_SPLIT_PANES,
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
                pane_count: self.pane_count(),
                max_panes: MAX_SPLIT_PANES,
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

    fn render_body(
        &self,
        entity: &Entity<Self>,
        sidebar: gpui_kit::AnyElement,
        right_drawer: RightDrawer,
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
                .child(self.render_single_pane(entity, 0, canvas_width, false))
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
                    row_div =
                        row_div.child(self.render_single_pane(entity, pane_idx, pane_w, true));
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
        reason = "Renders an individual explorer pane with optional split-pane header bar and file list"
    )]
    fn render_single_pane(
        &self,
        entity: &Entity<Self>,
        pane_idx: usize,
        pane_width: Pixels,
        show_header: bool,
    ) -> AnyElement {
        let pane_id = self.pane_id_at(pane_idx);
        let is_active = pane_idx == self.active_pane;
        let location = self.pane_location(pane_idx).unwrap_or(Location::ThisPc);
        let selection = self.pane_selection(pane_idx);
        let view_mode = self.pane_view_mode(pane_idx);
        let (sort_column, sort_direction) = self.pane_sort(pane_idx);
        let pane_search_active = self.search_active && is_active;
        let pane_fl = self.pane_file_list(pane_idx);

        let pane_content = if location == Location::ThisPc && !pane_search_active {
            self.render_this_pc_view_for_pane(entity, pane_idx, pane_id)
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
            let e_key = entity.clone();

            let search_root = if self.search_scope == SearchScope::ActiveFolder {
                match &location {
                    Location::Fs(path) => Some(path.as_path()),
                    Location::ThisPc | Location::ZipArchive { .. } | Location::Shell { .. } => None,
                }
            } else {
                None
            };

            render_file_list(
                pane_fl,
                &FileListRenderProps {
                    pane_id,
                    caches: &self.render_caches,
                    location: &location,
                    entries: self.pane_entries(pane_idx),
                    shell_parsing_names: self.pane_shell_parsing_names(pane_idx),
                    interner: &self.interner,
                    selection: &selection,
                    view_mode,
                    sort_column,
                    sort_direction,
                    is_loading: self.pane_is_loading(pane_idx)
                        || (pane_search_active && self.search_loading),
                    load_error: self.pane_load_error(pane_idx),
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
                    on_drag_start: Box::new(move |idx, window, cx| {
                        e_drag.update(cx, |this, cx| {
                            this.start_outbound_drag_for_pane(pane_idx, idx, window, cx);
                        });
                    }),
                    on_key_down: Box::new(move |event, window, cx| {
                        e_key.update(cx, |this, cx| {
                            this.handle_pane_key_down(pane_idx, pane_width, event, window, cx);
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
        reason = "Home / This PC dashboard renders Quick Access cards, Drive cards, and Network cards"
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
                    .id(("this-pc-net-card", id_base + idx as u64))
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
        match self.active_location()? {
            Location::Fs(p) => Some(p),
            Location::ThisPc | Location::ZipArchive { .. } | Location::Shell { .. } => None,
        }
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
            self.refresh_pane_background(self.active_pane, window, cx);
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

    #[test]
    fn pane_grid_rows_layouts_one_through_six_simultaneous_panes() {
        assert_eq!(pane_grid_rows(1), vec![0..1]);
        assert_eq!(pane_grid_rows(2), vec![0..2]);
        assert_eq!(pane_grid_rows(3), vec![0..3]);
        assert_eq!(pane_grid_rows(4), vec![0..2, 2..4]);
        assert_eq!(pane_grid_rows(5), vec![0..3, 3..5]);
        assert_eq!(pane_grid_rows(6), vec![0..3, 3..6]);
        assert_eq!(pane_grid_rows(99), vec![0..3, 3..6]);
    }
}
