//! Root GPUI `ExplorerWindow` shell combining titlebar, toolbar, sidebar, content pane, and
//! status bar.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use crossbeam_channel::TryRecvError as CrossbeamTryRecvError;
use explorer_core::{
    AppState, CloseTabOutcome, Locale, RightDrawer, SortColumn, SortDirection, TextKey, ViewMode,
    WindowId, detect_system_locale, sort_entries, tr,
};
use explorer_fs::{
    DirChunk, DirWatcher, ExtInterner, FileEntry, Location, ReadOptions, WatchEvent, list_zip_dir,
    stream_directory,
};
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{
    AnyWindowHandle, App, AppContext, Context, Entity, FocusHandle, InteractiveElement,
    IntoElement, ParentElement, Render, Styled, Subscription, Task, TaskExt, WeakEntity, Window,
    WindowBackgroundAppearance, div, px, rgb,
};

use crate::ipc::{IpcCommand, IpcServer};
use crate::sidebar::{SidebarState, render_sidebar};
use crate::status_bar::render_status_bar;
use crate::theme::FluentTheme;
use crate::titlebar::{
    CloseTab, FocusAddressBar, NavigateBack, NavigateForward, NavigateUp, NewTab, NewWindow,
    NextTab, Refresh, TitlebarCallbacks, ToggleAiOrganizer, TogglePreview, render_titlebar,
};
use crate::toolbar::{
    ToolbarCallbacks, ToolbarProps, location_display_string, parse_address_input, render_toolbar,
};
use crate::win32_chrome::apply_mica_alt_to_window;

/// Registry mapping open [`WindowId`]s to their GPUI window handle and weak view entity.
pub type WindowRegistry =
    Rc<RefCell<HashMap<WindowId, (AnyWindowHandle, WeakEntity<ExplorerWindow>)>>>;

/// Opens a new top-level `ExplorerWindow` for `window_id` sharing `app_state`.
pub fn open_explorer_window(
    app_state: Rc<RefCell<AppState>>,
    registry: WindowRegistry,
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
        let entity =
            cx.new(|cx| ExplorerWindow::new(window_id, app_state, reg_for_view, window, cx));
        registry
            .borrow_mut()
            .insert(window_id, (window.window_handle(), entity.downgrade()));
        entity
    })
}

/// Spawns an application-scoped IPC listener independent of any individual window lifetime.
pub fn spawn_ipc_listener(
    server: IpcServer,
    app_state: Rc<RefCell<AppState>>,
    registry: WindowRegistry,
    cx: &mut App,
) {
    cx.spawn(async move |cx| {
        loop {
            match server.receiver().try_recv() {
                Ok(cmd) => {
                    cx.update(|cx| {
                        dispatch_ipc_command(cmd, &app_state, &registry, cx);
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
                open_explorer_window(Rc::clone(app_state), Rc::clone(registry), new_win_id, cx)
                    .detach_and_log_err(cx);
            }
        }
        IpcCommand::OpenWindow { path } => {
            let loc = path.map_or(Location::ThisPc, Location::Fs);
            let new_win_id = app_state.borrow_mut().open_window(loc);
            open_explorer_window(Rc::clone(app_state), Rc::clone(registry), new_win_id, cx)
                .detach_and_log_err(cx);
        }
    }
}

/// Main `ExplorerRS` window view owning tab chrome, directory streaming, and file watcher state.
pub struct ExplorerWindow {
    window_id: WindowId,
    app_state: Rc<RefCell<AppState>>,
    registry: WindowRegistry,
    entries: Arc<Vec<FileEntry>>,
    interner: Arc<ExtInterner>,
    watcher: Option<DirWatcher>,
    scan_gen: Arc<AtomicU64>,
    is_loading: bool,
    sidebar: SidebarState,
    theme: FluentTheme,
    locale: Locale,
    address_editing: bool,
    address_input: Entity<InputState>,
    search_input: Entity<InputState>,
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
    pub fn new(
        window_id: WindowId,
        app_state: Rc<RefCell<AppState>>,
        registry: WindowRegistry,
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

        let entity_weak = cx.entity().downgrade();
        subscriptions.push(window.observe_window_appearance(move |window, cx| {
            let _ = entity_weak.update(cx, |this, cx| {
                this.refresh_theme(window, cx);
            });
        }));

        let mut shell = Self {
            window_id,
            app_state,
            registry,
            entries: Arc::new(Vec::new()),
            interner: Arc::new(ExtInterner::new()),
            watcher: None,
            scan_gen: Arc::new(AtomicU64::new(0)),
            is_loading: false,
            sidebar: SidebarState::load(pinned_unc_shares),
            theme: FluentTheme::for_preference(theme_pref),
            locale,
            address_editing: false,
            address_input,
            search_input,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };

        window.focus(&shell.focus_handle, cx);
        shell.start_directory_load(window, cx);

        shell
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
        {
            let mut state = self.app_state.borrow_mut();
            if let Some(tab) = state
                .window_mut(self.window_id)
                .and_then(|w| w.active_tab_mut())
            {
                tab.next_generation();
            }
        }
        self.start_directory_load(window, cx);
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
            (tab.sort_column, tab.sort_direction)
        };
        let entries = Arc::make_mut(&mut self.entries);
        sort_entries(entries, col, dir, true, &self.interner);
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
        cx.notify();
    }

    fn start_directory_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (location, generation, sort_col, sort_dir, include_hidden) = {
            let state = self.app_state.borrow();
            let include_hidden = state.settings().show_hidden;
            let Some(tab) = state.window(self.window_id).and_then(|w| w.active_tab()) else {
                return;
            };
            (
                tab.location().clone(),
                tab.generation(),
                tab.sort_column,
                tab.sort_direction,
                include_hidden,
            )
        };

        self.scan_gen.store(generation, Ordering::Release);
        self.entries = Arc::new(Vec::new());
        self.watcher = None;

        match location {
            Location::ThisPc => {
                self.sidebar.refresh();
                self.is_loading = false;
                cx.notify();
            }
            Location::Fs(path) => {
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
                                        view.refresh_active_tab(window, cx);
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
        let interner = Arc::clone(&self.interner);
        let scan_gen = Arc::clone(&self.scan_gen);
        let opts = ReadOptions {
            include_hidden,
            ..ReadOptions::default()
        };

        cx.background_executor()
            .spawn(async move {
                if let Err(err) =
                    stream_directory(&path, &interner, opts, generation, &scan_gen, &chunk_tx)
                {
                    tracing::debug!(?err, "directory stream ended");
                }
            })
            .detach();

        cx.spawn_in(window, async move |this, cx| {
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
                    let ok = this
                        .update(cx, |view, cx| {
                            if view.scan_gen.load(Ordering::Acquire) != generation {
                                return;
                            }
                            let mut saw_final = false;
                            let entries = Arc::make_mut(&mut view.entries);
                            for chunk in batches {
                                if chunk.generation == generation {
                                    entries.extend(chunk.entries);
                                    if chunk.is_final {
                                        saw_final = true;
                                    }
                                }
                            }
                            if saw_final || disconnected {
                                sort_entries(entries, sort_col, sort_dir, true, &view.interner);
                                view.is_loading = false;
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
        open_explorer_window(app_state, registry, new_win_id, cx).detach_and_log_err(cx);
    }

    fn on_focus_address_bar(
        &mut self,
        _: &FocusAddressBar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.begin_address_edit(window, cx);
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
}

impl Render for ExplorerWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            tabs,
            active_tab_index,
            location,
            can_back,
            can_fwd,
            can_up,
            view_mode,
            selected_count,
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
                tab.selection().len(),
                win.right_drawer(),
                has_clipboard,
            )
        };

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

        let e_sidebar = entity;
        let sidebar = render_sidebar(
            &self.sidebar,
            &location,
            self.theme,
            self.locale,
            move |dest, window, cx| {
                e_sidebar.update(cx, |this, cx| this.navigate_active_tab(dest, window, cx));
            },
        );

        let body = self.render_body(&location, sidebar, right_drawer);
        let status_bar = render_status_bar(
            self.entries.len(),
            selected_count,
            self.is_loading,
            view_mode,
            self.theme,
            self.locale,
        );

        div()
            .size_full()
            .key_context("ExplorerWindow")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_new_tab))
            .on_action(cx.listener(Self::on_close_tab))
            .on_action(cx.listener(Self::on_next_tab))
            .on_action(cx.listener(Self::on_new_window))
            .on_action(cx.listener(Self::on_focus_address_bar))
            .on_action(cx.listener(Self::on_navigate_back))
            .on_action(cx.listener(Self::on_navigate_forward))
            .on_action(cx.listener(Self::on_navigate_up))
            .on_action(cx.listener(Self::on_refresh))
            .on_action(cx.listener(Self::on_toggle_preview))
            .on_action(cx.listener(Self::on_toggle_ai_organizer))
            .flex()
            .flex_col()
            .bg(rgb(self.theme.background))
            .text_color(rgb(self.theme.text_primary))
            .child(titlebar)
            .child(toolbar)
            .child(body)
            .child(status_bar)
            .into_any_element()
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
    fn render_body(
        &self,
        location: &Location,
        sidebar: gpui_kit::AnyElement,
        right_drawer: RightDrawer,
    ) -> gpui_kit::Div {
        let content_summary = if *location == Location::ThisPc {
            format!(
                "{}: {}",
                tr(self.locale, TextKey::ThisPc),
                self.sidebar.drives.len()
            )
        } else if self.entries.is_empty() && !self.is_loading {
            tr(self.locale, TextKey::EmptyFolder).to_owned()
        } else {
            format!(
                "{} {}",
                self.entries.len(),
                tr(self.locale, TextKey::StatusItems)
            )
        };

        let mut body = div()
            .flex_1()
            .w_full()
            .flex()
            .flex_row()
            .overflow_hidden()
            .child(sidebar)
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .p(px(16.0))
                    .bg(rgb(self.theme.surface))
                    .text_sm()
                    .text_color(rgb(self.theme.text_muted))
                    .child(content_summary),
            );

        if right_drawer != RightDrawer::Closed {
            let drawer_title = match right_drawer {
                RightDrawer::Preview => tr(self.locale, TextKey::Preview),
                RightDrawer::AiOrganizer => tr(self.locale, TextKey::AiOrganizer),
                RightDrawer::Closed => "",
            };
            body = body.child(
                div()
                    .w(px(300.0))
                    .h_full()
                    .flex_shrink_0()
                    .p(px(12.0))
                    .bg(rgb(self.theme.background))
                    .border_l_1()
                    .border_color(rgb(self.theme.border))
                    .text_sm()
                    .font_semibold()
                    .text_color(rgb(self.theme.text_primary))
                    .child(drawer_title),
            );
        }

        body
    }
}
