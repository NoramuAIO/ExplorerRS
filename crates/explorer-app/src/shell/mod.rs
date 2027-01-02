//! Root GPUI `ExplorerWindow` shell decomposed into focused submodules:
//! - [`panes`]: 1..=6 split panes, directory streaming, archive listing, and file watchers
//! - [`navigation`]: tab management, navigation, Ctrl+Wheel smooth zoom, drawers, and type-ahead
//! - [`file_ops`]: fast Win32 file ops, drag-and-drop transfer, Recycle Bin, pinning, and modals
//! - [`search`]: hybrid instant search scheduling and generation-gated hit streaming
//! - [`ai_settings`]: AI Organizer workflows and 3-tab Settings modal (General, Shortcuts, AI)
//! - [`workspaces`]: comprehensive Workspaces capture, switching, bookmarks, and persistence
//! - [`render`]: root GPUI `Render` layout, mouse Back/Forward, Linux & Network Locations views

mod ai_settings;
mod file_ops;
mod navigation;
mod panes;
mod render;
mod search;
mod workspaces;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use compact_str::CompactString;
use crossbeam_channel::{Sender, TryRecvError as CrossbeamTryRecvError};
use directories::ProjectDirs;
use explorer_ai::{JournalStore, TransactionSummary};
use explorer_core::{
    AppState, Locale, TabId, TextKey, WindowId, WorkspaceStore, default_workspaces_path,
    detect_system_locale, load_workspaces, tr,
};
use explorer_fs::{
    DeviceChangeEvent, DeviceMonitor, DirWatcher, DropEffect, DropSink, DropTargetRegistration,
    ExtInterner, FileEntry, IconCache, Location, OleDragDropBridge, ShellOpWorker, ThumbnailCache,
    is_alt_or_win_key_down, is_drive_accessible, is_left_mouse_button_down,
    stage_archive_entries_for_transfer,
};
use explorer_search::{SearchCoordinator, SearchHit};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Bounds, Context, Entity, FocusHandle, Subscription, Task,
    TaskExt, WeakEntity, Window, WindowBackgroundAppearance, WindowBounds, px, size,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::access_denied_modal::AccessDeniedModalState;
use crate::ai_drawer::AiDrawerState;
use crate::file_list::{
    DraggedEntries, FileListRenderCaches, FileListState, register_file_list_keybindings,
};
use crate::ipc::{IpcCommand, IpcServer};
use crate::preview_drawer::PreviewState;
use crate::properties_modal::PropertiesModalState;
use crate::remote_modal::RemoteAuthModalState;
use crate::settings_modal::{
    ProviderProfileStore, SettingsModalState, default_providers_path, load_provider_profiles,
};
use crate::sidebar::{SidebarState, collect_sidebar_snapshot};
use crate::status_bar::SelectionSizeSummary;
use crate::theme::FluentTheme;
use crate::titlebar::register_keybindings;
use crate::toolbar::{SearchScope, parse_address_input};
use crate::win32_chrome::{apply_mica_alt_to_window, query_private_working_set_bytes};
use crate::workspaces_modal::WorkspacesModalState;

use panes::SplitPane;
pub use panes::{MAX_SPLIT_PANES, pane_grid_rows};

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
            let loc = crate::location_from_cli_path(path);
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
            let loc = crate::location_from_cli_path(path);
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

/// Live-reloads all application keybindings (including `gpui-kit` Input bindings) after user
/// shortcut edits without restarting `ExplorerRS`.
pub(super) fn reload_all_keybindings(cx: &mut App, shortcuts: &BTreeMap<String, String>) {
    cx.clear_key_bindings();
    gpui_kit::init(cx);
    register_keybindings(cx, shortcuts);
    register_file_list_keybindings(cx, shortcuts);
}

enum OleDropEvent {
    DragOver(bool),
    Drop(Vec<PathBuf>, DropEffect),
}

pub(super) enum DeleteTarget {
    /// Local/UNC filesystem paths to recycle or permanently delete.
    FsPaths(Vec<PathBuf>),
    /// Recycle Bin items `(display_name, parsing_name)` to permanently delete.
    RecycleBinItems(Vec<(CompactString, String)>),
}

pub(super) struct PendingDeleteConfirmation {
    pub(super) target: DeleteTarget,
    pub(super) permanent: bool,
}

/// Stashed split-pane layout preserved per tab when switching away to another tab.
struct SavedTabSplit {
    extra_panes: Vec<SplitPane>,
    active_pane: usize,
}

/// Live progress indicator state for background deletions or Recycle Bin emptying.
pub(super) struct BusyOperationState {
    pub(super) label_key: TextKey,
    pub(super) done: Arc<AtomicUsize>,
    pub(super) total: usize,
}

struct WindowDropSink {
    tx: Sender<OleDropEvent>,
    active_dst: Arc<std::sync::RwLock<Option<PathBuf>>>,
}

impl DropSink for WindowDropSink {
    fn on_drag_over(&self, active: bool) {
        let _ = self.tx.send(OleDropEvent::DragOver(active));
    }

    fn on_drop(&self, paths: Vec<PathBuf>, effect: DropEffect) {
        let _ = self.tx.send(OleDropEvent::Drop(paths, effect));
    }

    fn active_destination(&self) -> Option<PathBuf> {
        self.active_dst.read().ok().and_then(|g| g.clone())
    }
}

pub(super) fn window_hwnd(window: &Window) -> Option<isize> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

/// Main `ExplorerRS` window view owning tab chrome, 1..=6 split panes, Workspaces, directory
/// streaming, and file watcher state.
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
    shell_entry_parsing_by_index: Vec<String>,
    loaded_location: Option<Location>,
    interner: Arc<ExtInterner>,
    watcher: Option<DirWatcher>,
    watcher_path: Option<PathBuf>,
    watcher_gen: Arc<AtomicU64>,
    scan_gen: Arc<AtomicU64>,
    is_loading: bool,
    load_error: Option<String>,
    load_error_is_access_denied: bool,
    pending_refresh: bool,
    rescan_after_load: bool,
    sort_seed: u64,
    sort_dropdown_open: bool,
    _device_monitor: Option<DeviceMonitor>,
    pending_delete: Option<PendingDeleteConfirmation>,
    busy_op: Option<BusyOperationState>,
    properties_modal: Option<PropertiesModalState>,
    access_denied_modal: Option<AccessDeniedModalState>,
    remote_modal: Option<RemoteAuthModalState>,
    remote_user_input: Entity<InputState>,
    remote_pass_input: Entity<InputState>,
    extra_panes: Vec<SplitPane>,
    tab_splits: HashMap<TabId, SavedTabSplit>,
    active_pane: usize,
    next_pane_id: u64,
    active_transfer_paths: HashSet<PathBuf>,
    clipboard_owned_seq: Option<u32>,
    cached_clipboard_seq: u32,
    cached_has_clipboard_files: bool,
    cached_external_cut_paths: HashSet<PathBuf>,
    selection_size_summary: SelectionSizeSummary,
    selection_size_gen: u64,
    selection_size_cancel: Option<Arc<AtomicBool>>,
    pub(crate) render_caches: FileListRenderCaches,
    sidebar: SidebarState,
    pub(crate) file_list: FileListState,
    pub(crate) preview: PreviewState,
    ai_drawer: AiDrawerState,
    ai_instruction_input: Entity<InputState>,
    ai_category_rename_input: Entity<InputState>,
    settings_modal: SettingsModalState,
    settings_focus_handle: FocusHandle,
    settings_base_url_input: Entity<InputState>,
    settings_model_input: Entity<InputState>,
    settings_api_key_input: Entity<InputState>,
    settings_custom_label_input: Entity<InputState>,
    settings_custom_cmd_input: Entity<InputState>,
    settings_custom_args_input: Entity<InputState>,
    settings_new_label_input: Entity<InputState>,
    settings_new_ext_input: Entity<InputState>,
    settings_addr_trigger_input: Entity<InputState>,
    settings_addr_cmd_input: Entity<InputState>,
    settings_addr_args_input: Entity<InputState>,
    workspaces_store: WorkspaceStore,
    workspaces_dropdown_open: bool,
    workspaces_modal: WorkspacesModalState,
    workspace_name_input: Entity<InputState>,
    workspace_desc_input: Entity<InputState>,
    provider_store: ProviderProfileStore,
    journal_store: Arc<JournalStore>,
    incomplete_txs: Vec<TransactionSummary>,
    dismissed_recovery_banner: bool,
    _drop_target: Option<DropTargetRegistration>,
    drop_target_dst: Arc<std::sync::RwLock<Option<PathBuf>>>,
    ole_drag_in_progress: bool,
    last_active_drag: Option<DraggedEntries>,
    drag_switch_watcher_active: bool,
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
        if let Some(cancel) = self.selection_size_cancel.take() {
            cancel.store(true, std::sync::atomic::Ordering::Release);
        }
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
        reason = "Initializes window state, inputs, workspaces store, OLE drop target, and action listeners"
    )]
    pub fn new(
        window_id: WindowId,
        app_state: Rc<RefCell<AppState>>,
        registry: WindowRegistry,
        services: SharedServices,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (
            locale,
            theme_pref,
            pinned_folders,
            pinned_unc_shares,
            unpinned_windows_folders,
            journal_retention,
        ) = {
            let state = app_state.borrow();
            let settings = state.settings();
            let locale = settings.locale.unwrap_or_else(detect_system_locale);
            (
                locale,
                settings.theme,
                settings.pinned_folders.clone(),
                settings.pinned_unc_shares.clone(),
                settings.unpinned_windows_folders.clone(),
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
        let settings_custom_label_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Label (e.g. Open in Subl)"));
        let settings_custom_cmd_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Command / exe path"));
        let settings_custom_args_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Args: \"{path}\" or \"{dir}\""));
        let settings_new_label_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Template name (e.g. Markdown)"));
        let settings_new_ext_input = cx.new(|cx| InputState::new(window, cx).placeholder(".md"));
        let settings_addr_trigger_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Trigger (e.g. py, nvim)"));
        let settings_addr_cmd_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Command / exe path"));
        let settings_addr_args_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Args: {dir} {args}"));
        let workspace_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(locale, TextKey::WorkspaceNamePlaceholder))
                .clean_on_escape()
        });
        let workspace_desc_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr(locale, TextKey::WorkspaceDescPlaceholder))
                .clean_on_escape()
        });
        let remote_user_input = cx
            .new(|cx| InputState::new(window, cx).placeholder(tr(locale, TextKey::RemoteUsername)));
        let remote_pass_input = cx
            .new(|cx| InputState::new(window, cx).placeholder(tr(locale, TextKey::RemotePassword)));

        let provider_store = default_providers_path()
            .map_or_else(ProviderProfileStore::default, |p| {
                load_provider_profiles(&p)
            });
        let workspaces_store = default_workspaces_path()
            .and_then(|p| load_workspaces(&p).ok())
            .unwrap_or_default();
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
                    this.address_editing = false;
                    let active_dir = this.current_fs_dir();
                    let custom_cmds = this
                        .app_state
                        .borrow()
                        .settings()
                        .address_bar_commands
                        .clone();
                    if crate::windows_settings_search::try_execute_address_bar_command(
                        &raw,
                        active_dir.as_deref(),
                        &custom_cmds,
                        window_hwnd(window),
                    ) {
                        let focus = this.pane_file_list(this.active_pane).focus_handle.clone();
                        window.focus(&focus, cx);
                        cx.notify();
                        return;
                    }
                    let dest = parse_address_input(&raw);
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
        subscriptions.push(cx.subscribe_in(
            &workspace_name_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_workspace_form(window, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &remote_pass_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit_remote_auth(false, window, cx);
                }
            },
        ));

        let entity_weak = cx.entity().downgrade();
        subscriptions.push(window.observe_window_appearance(move |window, cx| {
            let _ = entity_weak.update(cx, |this, cx| {
                this.refresh_theme(window, cx);
            });
        }));

        // Automatically refresh visible directories and drives/USB devices whenever the user
        // switches back to ExplorerRS after creating folders/files in another application.
        // Also promote any live file drag to native Win32 OLE `DoDragDrop` when the window loses
        // focus while the left mouse button is still held (such as `Alt+Tab` or `Win+D` mid-drag).
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                if is_left_mouse_button_down()
                    && let Some(dragged) = this.last_active_drag.take()
                {
                    this.promote_drag_to_ole(dragged, window, cx);
                }
                return;
            }
            Self::spawn_sidebar_refresh(window, cx);
            let count = this.pane_count();
            for pidx in 0..count {
                if matches!(this.pane_location(pidx), Some(Location::Fs(_)))
                    && this.pane_file_list(pidx).renaming_index.is_none()
                {
                    this.refresh_pane_background(pidx, window, cx);
                }
            }
            if !this.has_blocking_modal() && !this.address_editing {
                let focus = this.pane_file_list(this.active_pane).focus_handle.clone();
                window.focus(&focus, cx);
            }
        }));

        // Live Win32 Plug-and-Play device monitor for USB drives, external disks, and OTG/MTP
        // portable devices without requiring the user to restart ExplorerRS.
        let (dev_tx, dev_rx) = crossbeam_channel::bounded::<DeviceChangeEvent>(16);
        let device_monitor = Some(DeviceMonitor::start(dev_tx));
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let mut latest: Option<DeviceChangeEvent> = None;
                let mut disconnected = false;
                loop {
                    match dev_rx.try_recv() {
                        Ok(ev) => {
                            latest = Some(match latest {
                                Some(prev) => DeviceChangeEvent {
                                    drive_mask: ev.drive_mask,
                                    possible_removal: prev.possible_removal || ev.possible_removal,
                                },
                                None => ev,
                            });
                        }
                        Err(CrossbeamTryRecvError::Empty) => break,
                        Err(CrossbeamTryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
                if let Some(ev) = latest {
                    let alive = this
                        .update_in(cx, |view, window, cx| {
                            view.handle_device_change(ev, window, cx);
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
                    .timer(Duration::from_millis(120))
                    .await;
            }
        })
        .detach();

        let (drop_tx, drop_rx) = crossbeam_channel::bounded::<OleDropEvent>(16);
        let drop_target_dst: Arc<std::sync::RwLock<Option<PathBuf>>> =
            Arc::new(std::sync::RwLock::new(None));
        let drop_target = window_hwnd(window).and_then(|hwnd| {
            match OleDragDropBridge::register_drop_target(
                hwnd,
                Arc::new(WindowDropSink {
                    tx: drop_tx,
                    active_dst: Arc::clone(&drop_target_dst),
                }),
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
            shell_entry_parsing_by_index: Vec::new(),
            loaded_location: None,
            interner,
            watcher: None,
            watcher_path: None,
            watcher_gen: Arc::new(AtomicU64::new(0)),
            scan_gen: Arc::new(AtomicU64::new(0)),
            is_loading: false,
            load_error: None,
            load_error_is_access_denied: false,
            pending_refresh: false,
            rescan_after_load: false,
            sort_seed: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(1, |d| d.as_secs().max(1)),
            sort_dropdown_open: false,
            _device_monitor: device_monitor,
            pending_delete: None,
            busy_op: None,
            properties_modal: None,
            access_denied_modal: None,
            remote_modal: None,
            remote_user_input,
            remote_pass_input,
            extra_panes: Vec::new(),
            tab_splits: HashMap::new(),
            active_pane: 0,
            next_pane_id: 1,
            active_transfer_paths: HashSet::new(),
            clipboard_owned_seq: None,
            cached_clipboard_seq: u32::MAX,
            cached_has_clipboard_files: false,
            cached_external_cut_paths: HashSet::new(),
            selection_size_summary: SelectionSizeSummary::default(),
            selection_size_gen: 0,
            selection_size_cancel: None,
            render_caches,
            sidebar: SidebarState::load_fast(
                pinned_folders,
                pinned_unc_shares,
                unpinned_windows_folders,
            ),
            file_list,
            preview: PreviewState::new(),
            ai_drawer: AiDrawerState::default(),
            ai_instruction_input,
            ai_category_rename_input,
            settings_modal: SettingsModalState::default(),
            settings_focus_handle: cx.focus_handle(),
            settings_base_url_input,
            settings_model_input,
            settings_api_key_input,
            settings_custom_label_input,
            settings_custom_cmd_input,
            settings_custom_args_input,
            settings_new_label_input,
            settings_new_ext_input,
            settings_addr_trigger_input,
            settings_addr_cmd_input,
            settings_addr_args_input,
            workspaces_store,
            workspaces_dropdown_open: false,
            workspaces_modal: WorkspacesModalState::default(),
            workspace_name_input,
            workspace_desc_input,
            provider_store,
            journal_store,
            incomplete_txs,
            dismissed_recovery_banner: false,
            _drop_target: drop_target,
            drop_target_dst,
            ole_drag_in_progress: false,
            last_active_drag: None,
            drag_switch_watcher_active: false,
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

    pub(super) fn spawn_sidebar_refresh(window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let snap = cx
                .background_executor()
                .spawn(async move { collect_sidebar_snapshot() })
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.sidebar.apply_snapshot(snap);
                view.evict_disconnected_panes(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn handle_device_change(
        &mut self,
        ev: DeviceChangeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        Self::spawn_sidebar_refresh(window, cx);
        if ev.possible_removal {
            self.evict_disconnected_panes(window, cx);
        }
    }

    /// Caches the live [`DraggedEntries`] payload and runs a short-lived 16ms monitor while the
    /// left mouse button remains depressed so pressing `Alt+Tab`, `Win+Tab`, or `Win+D` mid-drag
    /// immediately promotes the drag to native Win32 OLE `DoDragDrop` even if the cursor stops
    /// moving inside the window.
    pub(super) fn track_active_drag(
        &mut self,
        dragged: DraggedEntries,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ole_drag_in_progress {
            return;
        }
        self.last_active_drag = Some(dragged);
        if self.drag_switch_watcher_active {
            return;
        }
        self.drag_switch_watcher_active = true;
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let keep_going = this
                    .update_in(cx, |view, window, cx| {
                        if view.ole_drag_in_progress || !is_left_mouse_button_down() {
                            view.last_active_drag = None;
                            view.drag_switch_watcher_active = false;
                            return false;
                        }
                        if is_alt_or_win_key_down() {
                            if let Some(payload) = view.last_active_drag.take() {
                                view.drag_switch_watcher_active = false;
                                view.promote_drag_to_ole(payload, window, cx);
                                return false;
                            }
                            view.drag_switch_watcher_active = false;
                            return false;
                        }
                        view.last_active_drag.is_some()
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// Promotes an active GPUI file/archive drag into a native Win32 OLE `DoDragDrop` session so
    /// dragging across window boundaries or switching apps with `Alt+Tab` / `Win+Tab` drops real
    /// `CF_HDROP` / Shell `IDataObject` files into external applications.
    pub(super) fn promote_drag_to_ole(
        &mut self,
        dragged: DraggedEntries,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.ole_drag_in_progress
            || (dragged.paths.is_empty() && dragged.archive_source.is_none())
        {
            return;
        }
        self.ole_drag_in_progress = true;
        self.last_active_drag = None;
        self.drag_switch_watcher_active = false;
        cx.stop_active_drag(window);
        let entity = cx.entity();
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
            entity.update(cx, |this, cx| {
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
    }

    /// Navigates any pane whose drive letter or USB/OTG portable device was just unplugged back
    /// cleanly to `This PC` so disconnected volumes never leave broken views behind.
    fn evict_disconnected_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.pane_count();
        for pidx in 0..count {
            let Some(loc) = self.pane_location(pidx) else {
                continue;
            };
            let disconnected = match &loc {
                Location::Fs(path) => !is_drive_accessible(path),
                Location::Shell { parsing_name, .. } => {
                    let lower = parsing_name.to_ascii_lowercase();
                    let is_portable = lower.contains(r"\\?\usb#") || lower.contains("wpdbusenum");
                    is_portable
                        && !self
                            .sidebar
                            .portable_devices
                            .iter()
                            .any(|dev| lower.starts_with(&dev.parsing_name.to_ascii_lowercase()))
                }
                _ => false,
            };
            if disconnected {
                self.navigate_pane(pidx, Location::ThisPc, window, cx);
            }
        }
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
