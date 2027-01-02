//! UI-agnostic multi-window, multi-tab navigation state machine and clipboard model.

use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;

use compact_str::CompactString;
use explorer_fs::Location;

use crate::error::CoreError;
use crate::settings::{AppSettings, ViewMode};
use crate::sort::{GroupBy, SortColumn, SortDirection};

/// Maximum number of entries retained in a tab's back or forward navigation stack.
pub const MAX_HISTORY_LEN: usize = 64;

/// Monotonically allocated identifier for an open `ExplorerRS` window.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WindowId(pub u64);

impl fmt::Display for WindowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Monotonically allocated identifier for an open explorer tab.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TabId(pub u64);

impl fmt::Display for TabId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Active right-hand drawer panel displayed inside a [`WindowState`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default)]
pub enum RightDrawer {
    /// Right drawer is collapsed.
    #[default]
    Closed,
    /// File preview panel (`Alt+P`).
    Preview,
    /// AI Organizer workflow drawer (`Ctrl+Shift+O`).
    AiOrganizer,
}

/// File operation recorded in an application-wide [`ClipboardIntent`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum ClipboardOp {
    /// Copy paths on paste (`Ctrl+C`).
    Copy,
    /// Move paths on paste (`Ctrl+X`).
    Cut,
}

/// Shared cross-window clipboard intent representing paths staged for Copy or Cut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardIntent {
    /// Operation to perform when the user pastes.
    pub op: ClipboardOp,
    /// Filesystem paths captured by the clipboard command.
    pub paths: Vec<PathBuf>,
}

/// Outcome returned by [`WindowState::close_tab`].
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum CloseTabOutcome {
    /// The tab was closed and at least one tab remains open in the window.
    TabClosed,
    /// The final tab in the window was closed and the host window should close.
    WindowShouldClose,
}

/// Navigation history, sorting, view mode, selection, and scan generation state for a single tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabState {
    id: TabId,
    location: Location,
    back_stack: VecDeque<Location>,
    forward_stack: VecDeque<Location>,
    /// Active sort column for directory entries in this tab.
    pub sort_column: SortColumn,
    /// Active sort ordering direction for directory entries in this tab.
    pub sort_direction: SortDirection,
    /// Active Windows-style grouping criterion for directory entries in this tab.
    pub group_by: GroupBy,
    /// Active layout mode for directory entries in this tab.
    pub view_mode: ViewMode,
    selection: Vec<usize>,
    generation: u64,
}

impl TabState {
    /// Creates a new tab rooted at `location` with default sorting (`Name`, `Ascending`, no grouping).
    #[must_use]
    pub const fn new(id: TabId, location: Location, view_mode: ViewMode) -> Self {
        Self::new_with_sort_and_group(
            id,
            location,
            view_mode,
            SortColumn::Name,
            SortDirection::Ascending,
            GroupBy::None,
        )
    }

    /// Creates a new tab rooted at `location` with explicit sort column, direction, and grouping.
    #[must_use]
    pub const fn new_with_sort_and_group(
        id: TabId,
        location: Location,
        view_mode: ViewMode,
        sort_column: SortColumn,
        sort_direction: SortDirection,
        group_by: GroupBy,
    ) -> Self {
        Self {
            id,
            location,
            back_stack: VecDeque::new(),
            forward_stack: VecDeque::new(),
            sort_column,
            sort_direction,
            group_by,
            view_mode,
            selection: Vec::new(),
            generation: 1,
        }
    }

    /// Returns this tab's unique identifier.
    #[must_use]
    pub const fn id(&self) -> TabId {
        self.id
    }

    /// Returns the currently displayed [`Location`].
    #[must_use]
    pub const fn location(&self) -> &Location {
        &self.location
    }

    /// Returns the bounded back-navigation history stack (most recent at the back).
    #[must_use]
    pub const fn back_stack(&self) -> &VecDeque<Location> {
        &self.back_stack
    }

    /// Returns the bounded forward-navigation history stack (most recent at the back).
    #[must_use]
    pub const fn forward_stack(&self) -> &VecDeque<Location> {
        &self.forward_stack
    }

    /// Returns `true` if [`TabState::go_back`] has at least one location to restore.
    #[must_use]
    pub fn can_go_back(&self) -> bool {
        !self.back_stack.is_empty()
    }

    /// Returns `true` if [`TabState::go_forward`] has at least one location to restore.
    #[must_use]
    pub fn can_go_forward(&self) -> bool {
        !self.forward_stack.is_empty()
    }

    /// Returns the sorted, deduplicated indices of selected entries in the current directory view.
    #[must_use]
    pub fn selection(&self) -> &[usize] {
        &self.selection
    }

    /// Returns the current monotonic directory scan generation counter for this tab.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Advances and returns this tab's monotonic generation counter to cancel stale scans.
    pub const fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.generation
    }

    /// Navigates this tab to `dest`.
    ///
    /// If `dest == self.location`, this is a no-op (history, selection, and generation are
    /// preserved). Otherwise, pushes the previous location onto `back_stack` (capped at
    /// [`MAX_HISTORY_LEN`]), clears `forward_stack` and `selection`, and bumps `generation`.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::PathBuf;
    /// use explorer_core::{TabId, TabState, ViewMode};
    /// use explorer_fs::Location;
    ///
    /// let mut tab = TabState::new(TabId(1), Location::ThisPc, ViewMode::Details);
    /// let initial_gen = tab.generation();
    /// tab.navigate(Location::Fs(PathBuf::from(r"C:\")));
    /// assert!(tab.generation() > initial_gen);
    /// assert!(tab.go_back());
    /// assert_eq!(tab.location(), &Location::ThisPc);
    /// ```
    pub fn navigate(&mut self, dest: Location) {
        if dest == self.location {
            return;
        }
        let previous = std::mem::replace(&mut self.location, dest);
        push_bounded(&mut self.back_stack, previous);
        self.forward_stack.clear();
        self.selection.clear();
        self.next_generation();
    }

    /// Navigates backward by one entry in `back_stack`, returning `true` if the location changed.
    ///
    /// Moves the current location onto `forward_stack` (capped at [`MAX_HISTORY_LEN`]), clears
    /// `selection`, and bumps `generation`.
    pub fn go_back(&mut self) -> bool {
        let Some(previous) = self.back_stack.pop_back() else {
            return false;
        };
        let current = std::mem::replace(&mut self.location, previous);
        push_bounded(&mut self.forward_stack, current);
        self.selection.clear();
        self.next_generation();
        true
    }

    /// Navigates forward by one entry in `forward_stack`, returning `true` if the location
    /// changed.
    ///
    /// Moves the current location onto `back_stack` (capped at [`MAX_HISTORY_LEN`]), clears
    /// `selection`, and bumps `generation`.
    pub fn go_forward(&mut self) -> bool {
        let Some(next) = self.forward_stack.pop_back() else {
            return false;
        };
        let current = std::mem::replace(&mut self.location, next);
        push_bounded(&mut self.back_stack, current);
        self.selection.clear();
        self.next_generation();
        true
    }

    /// Navigates one level upward in the location hierarchy, returning `true` if the location
    /// changed.
    ///
    /// - From a nested filesystem path, navigates to its parent directory.
    /// - From a drive root (`C:\`) or UNC share root (`\\server\share`), transitions to
    ///   [`Location::ThisPc`].
    /// - From a nested `.zip` inner directory, steps up to the parent inner directory (or archive
    ///   root `""`).
    /// - From a `.zip` archive root (`""`), transitions to the filesystem folder containing the
    ///   archive (or [`Location::ThisPc`] if the archive path has no parent).
    /// - From [`Location::ThisPc`], returns `false` without changing state.
    pub fn go_up(&mut self) -> bool {
        let Some(parent) = parent_location(&self.location) else {
            return false;
        };
        if parent == self.location {
            return false;
        }
        self.navigate(parent);
        true
    }

    /// Replaces the current row selection with a sorted, deduplicated set of `indices`.
    pub fn set_selection<I>(&mut self, indices: I)
    where
        I: IntoIterator<Item = usize>,
    {
        self.selection.clear();
        self.selection.extend(indices);
        self.selection.sort_unstable();
        self.selection.dedup();
    }

    /// Replaces the current row selection with the inclusive range between `anchor` and `end`.
    ///
    /// Works identically whether `anchor <= end` (downward Shift+Click) or `anchor > end` (upward
    /// Shift+Click).
    pub fn select_range(&mut self, anchor: usize, end: usize) {
        let (start, finish) = if anchor <= end {
            (anchor, end)
        } else {
            (end, anchor)
        };
        self.selection.clear();
        self.selection.extend(start..=finish);
    }

    /// Clears all selected entry indices in this tab.
    pub fn clear_selection(&mut self) {
        self.selection.clear();
    }
}

/// Tab bar and right-drawer state for a single `ExplorerRS` window.
///
/// The Preview drawer and AI Organizer drawer can be opened independently and displayed
/// side-by-side simultaneously without hiding one another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowState {
    id: WindowId,
    tabs: Vec<TabState>,
    active_tab: usize,
    preview_open: bool,
    ai_organizer_open: bool,
}

impl WindowState {
    /// Creates a new window containing `initial_tab` as its active tab and closed right drawers.
    #[must_use]
    pub fn new(id: WindowId, initial_tab: TabState) -> Self {
        Self {
            id,
            tabs: vec![initial_tab],
            active_tab: 0,
            preview_open: false,
            ai_organizer_open: false,
        }
    }

    /// Returns this window's unique identifier.
    #[must_use]
    pub const fn id(&self) -> WindowId {
        self.id
    }

    /// Returns all currently open tabs in tab-bar order.
    #[must_use]
    pub fn tabs(&self) -> &[TabState] {
        &self.tabs
    }

    /// Returns the zero-based index of the active tab (`0` when no tabs remain).
    #[must_use]
    pub const fn active_tab_index(&self) -> usize {
        self.active_tab
    }

    /// Returns `true` when the Preview drawer is currently visible.
    #[must_use]
    pub const fn is_preview_open(&self) -> bool {
        self.preview_open
    }

    /// Returns `true` when the AI Organizer drawer is currently visible.
    #[must_use]
    pub const fn is_ai_organizer_open(&self) -> bool {
        self.ai_organizer_open
    }

    /// Explicitly sets whether the Preview drawer is open.
    pub const fn set_preview_open(&mut self, open: bool) {
        self.preview_open = open;
    }

    /// Explicitly sets whether the AI Organizer drawer is open.
    pub const fn set_ai_organizer_open(&mut self, open: bool) {
        self.ai_organizer_open = open;
    }

    /// Returns the primary active right-hand drawer panel (preferring [`RightDrawer::AiOrganizer`]
    /// if both are open, [`RightDrawer::Preview`] if only Preview is open, or
    /// [`RightDrawer::Closed`] if neither is open).
    #[must_use]
    pub const fn right_drawer(&self) -> RightDrawer {
        if self.ai_organizer_open {
            RightDrawer::AiOrganizer
        } else if self.preview_open {
            RightDrawer::Preview
        } else {
            RightDrawer::Closed
        }
    }

    /// Appends a new tab at `location` with `default_view`, activates it, and returns its
    /// [`TabId`].
    pub fn open_tab(&mut self, location: Location, default_view: ViewMode, tab_id: TabId) -> TabId {
        self.open_tab_with_defaults(
            location,
            default_view,
            SortColumn::Name,
            SortDirection::Ascending,
            GroupBy::None,
            tab_id,
        )
    }

    /// Appends a new tab at `location` with explicit view, sort, and grouping defaults, activates
    /// it, and returns its [`TabId`].
    pub fn open_tab_with_defaults(
        &mut self,
        location: Location,
        default_view: ViewMode,
        sort_column: SortColumn,
        sort_direction: SortDirection,
        group_by: GroupBy,
        tab_id: TabId,
    ) -> TabId {
        self.tabs.push(TabState::new_with_sort_and_group(
            tab_id,
            location,
            default_view,
            sort_column,
            sort_direction,
            group_by,
        ));
        self.active_tab = self.tabs.len().saturating_sub(1);
        tab_id
    }

    /// Closes the tab identified by `tab_id`, preserving a valid `active_tab` index.
    ///
    /// Returns [`CloseTabOutcome::WindowShouldClose`] when closing the last remaining tab in the
    /// window, or [`CloseTabOutcome::TabClosed`] when at least one tab remains open.
    ///
    /// # Errors
    ///
    /// - Returns [`CoreError::InvalidTab`] if `tab_id` does not belong to this window.
    pub fn close_tab(&mut self, tab_id: TabId) -> Result<CloseTabOutcome, CoreError> {
        let Some(idx) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return Err(CoreError::InvalidTab(tab_id));
        };
        self.tabs.remove(idx);

        if self.tabs.is_empty() {
            self.active_tab = 0;
            return Ok(CloseTabOutcome::WindowShouldClose);
        }

        if idx < self.active_tab {
            self.active_tab = self.active_tab.saturating_sub(1);
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        }

        Ok(CloseTabOutcome::TabClosed)
    }

    /// Activates the tab identified by `tab_id`.
    ///
    /// # Errors
    ///
    /// - Returns [`CoreError::InvalidTab`] if `tab_id` does not belong to this window.
    pub fn activate_tab(&mut self, tab_id: TabId) -> Result<(), CoreError> {
        let Some(idx) = self.tabs.iter().position(|tab| tab.id == tab_id) else {
            return Err(CoreError::InvalidTab(tab_id));
        };
        self.active_tab = idx;
        Ok(())
    }

    /// Reorders the tab at `from_index` to `to_index`, keeping the same active tab selected.
    ///
    /// Returns `true` if the tab order changed, or `false` if either index is out of bounds or
    /// `from_index == to_index`.
    pub fn move_tab(&mut self, from_index: usize, to_index: usize) -> bool {
        if from_index >= self.tabs.len() || to_index >= self.tabs.len() || from_index == to_index {
            return false;
        }
        let active_id = self.tabs.get(self.active_tab).map(TabState::id);
        let tab = self.tabs.remove(from_index);
        self.tabs.insert(to_index, tab);
        if let Some(id) = active_id
            && let Some(new_active) = self.tabs.iter().position(|t| t.id == id)
        {
            self.active_tab = new_active;
        }
        true
    }

    /// Returns a shared reference to the active tab, or `None` if all tabs have been closed.
    #[must_use]
    pub fn active_tab(&self) -> Option<&TabState> {
        self.tabs.get(self.active_tab)
    }

    /// Returns a mutable reference to the active tab, or `None` if all tabs have been closed.
    #[must_use]
    pub fn active_tab_mut(&mut self) -> Option<&mut TabState> {
        self.tabs.get_mut(self.active_tab)
    }

    /// Replaces all tabs in this window with `tabs` and selects `active_tab` (clamped).
    ///
    /// Guarantees at least one tab remains open by ignoring empty `tabs` vectors.
    pub fn replace_tabs(&mut self, tabs: Vec<TabState>, active_tab: usize) {
        if tabs.is_empty() {
            return;
        }
        self.active_tab = active_tab.min(tabs.len().saturating_sub(1));
        self.tabs = tabs;
    }

    /// Toggles the specified right-hand drawer panel independently so Preview and AI Organizer
    /// can remain open simultaneously. Passing [`RightDrawer::Closed`] closes both drawers.
    pub const fn toggle_drawer(&mut self, drawer: RightDrawer) {
        match drawer {
            RightDrawer::Preview => self.preview_open = !self.preview_open,
            RightDrawer::AiOrganizer => self.ai_organizer_open = !self.ai_organizer_open,
            RightDrawer::Closed => {
                self.preview_open = false;
                self.ai_organizer_open = false;
            }
        }
    }
}

/// Top-level single-instance, multi-window application state shared across all open windows.
///
/// # Examples
///
/// ```
/// use std::path::PathBuf;
/// use explorer_core::{AppSettings, AppState, ClipboardIntent, ClipboardOp};
/// use explorer_fs::Location;
///
/// let mut app = AppState::new(AppSettings::default());
/// let win = app.open_window(Location::ThisPc);
/// let tab = app
///     .open_tab_in_active_window(Location::Fs(PathBuf::from(r"C:\")))
///     .unwrap();
/// assert_eq!(app.window(win).unwrap().active_tab().unwrap().id(), tab);
///
/// app.set_clipboard(Some(ClipboardIntent {
///     op: ClipboardOp::Copy,
///     paths: vec![PathBuf::from(r"C:\notes.txt")],
/// }));
/// assert!(app.clipboard().is_some());
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppState {
    windows: Vec<WindowState>,
    focused_window: Option<WindowId>,
    settings: AppSettings,
    clipboard: Option<ClipboardIntent>,
    next_window_id: u64,
    next_tab_id: u64,
}

impl AppState {
    /// Creates a new application state initialized with `settings` and no open windows.
    #[must_use]
    pub const fn new(settings: AppSettings) -> Self {
        Self {
            windows: Vec::new(),
            focused_window: None,
            settings,
            clipboard: None,
            next_window_id: 1,
            next_tab_id: 1,
        }
    }

    /// Opens a new window with a single tab at `initial_location`, focuses it, and returns its
    /// [`WindowId`].
    pub fn open_window(&mut self, initial_location: Location) -> WindowId {
        let window_id = WindowId(next_monotonic_id(&mut self.next_window_id));
        let tab_id = TabId(next_monotonic_id(&mut self.next_tab_id));
        let initial_tab = TabState::new_with_sort_and_group(
            tab_id,
            initial_location,
            self.settings.default_view,
            self.settings.default_sort_column,
            self.settings.default_sort_direction,
            self.settings.default_group_by,
        );
        self.windows.push(WindowState::new(window_id, initial_tab));
        self.focused_window = Some(window_id);
        window_id
    }

    /// Closes the window identified by `id`.
    ///
    /// If the closed window was focused, focus moves to the most recently opened remaining window
    /// (or `None` if no windows remain).
    ///
    /// # Errors
    ///
    /// - Returns [`CoreError::InvalidWindow`] if `id` does not correspond to an open window.
    pub fn close_window(&mut self, id: WindowId) -> Result<(), CoreError> {
        let Some(idx) = self.windows.iter().position(|win| win.id == id) else {
            return Err(CoreError::InvalidWindow(id));
        };
        self.windows.remove(idx);

        if self.focused_window == Some(id) {
            self.focused_window = self.windows.last().map(WindowState::id);
        }
        Ok(())
    }

    /// Marks the window identified by `id` as the currently focused window.
    ///
    /// # Errors
    ///
    /// - Returns [`CoreError::InvalidWindow`] if `id` does not correspond to an open window.
    pub fn focus_window(&mut self, id: WindowId) -> Result<(), CoreError> {
        if !self.windows.iter().any(|win| win.id == id) {
            return Err(CoreError::InvalidWindow(id));
        }
        self.focused_window = Some(id);
        Ok(())
    }

    /// Opens and activates a new tab at `location` inside the currently focused window.
    ///
    /// # Errors
    ///
    /// - Returns [`CoreError::NoActiveWindow`] if no window is currently open or focused.
    /// - Returns [`CoreError::InvalidWindow`] if the focused window ID no longer exists.
    pub fn open_tab_in_active_window(&mut self, location: Location) -> Result<TabId, CoreError> {
        let focused_id = self.focused_window.ok_or(CoreError::NoActiveWindow)?;
        self.open_tab_in_window(focused_id, location)
    }

    /// Opens and activates a new tab at `location` inside the specified window.
    ///
    /// # Errors
    ///
    /// - Returns [`CoreError::InvalidWindow`] if `window_id` does not correspond to an open window.
    pub fn open_tab_in_window(
        &mut self,
        window_id: WindowId,
        location: Location,
    ) -> Result<TabId, CoreError> {
        let default_view = self.settings.default_view;
        let sort_col = self.settings.default_sort_column;
        let sort_dir = self.settings.default_sort_direction;
        let group_by = self.settings.default_group_by;
        let Some(window) = self.windows.iter_mut().find(|win| win.id == window_id) else {
            return Err(CoreError::InvalidWindow(window_id));
        };
        let tab_id = TabId(next_monotonic_id(&mut self.next_tab_id));
        Ok(window.open_tab_with_defaults(
            location,
            default_view,
            sort_col,
            sort_dir,
            group_by,
            tab_id,
        ))
    }

    /// Replaces all tabs in `window_id` with newly allocated [`TabState`] entries (used when
    /// switching Workspaces), setting `active_tab_index` (clamped to valid bounds).
    ///
    /// # Errors
    ///
    /// - Returns [`CoreError::InvalidWindow`] if `window_id` does not correspond to an open window.
    pub fn replace_window_tabs(
        &mut self,
        window_id: WindowId,
        specs: &[(Location, ViewMode, SortColumn, SortDirection, GroupBy)],
        active_tab_index: usize,
    ) -> Result<(), CoreError> {
        let mut new_tabs = Vec::with_capacity(specs.len().max(1));
        if specs.is_empty() {
            let tab_id = TabId(next_monotonic_id(&mut self.next_tab_id));
            new_tabs.push(TabState::new_with_sort_and_group(
                tab_id,
                Location::ThisPc,
                self.settings.default_view,
                self.settings.default_sort_column,
                self.settings.default_sort_direction,
                self.settings.default_group_by,
            ));
        } else {
            for (loc, view, col, dir, group) in specs {
                let tab_id = TabId(next_monotonic_id(&mut self.next_tab_id));
                new_tabs.push(TabState::new_with_sort_and_group(
                    tab_id,
                    loc.clone(),
                    *view,
                    *col,
                    *dir,
                    *group,
                ));
            }
        }
        let Some(window) = self.windows.iter_mut().find(|win| win.id == window_id) else {
            return Err(CoreError::InvalidWindow(window_id));
        };
        window.replace_tabs(new_tabs, active_tab_index);
        Ok(())
    }

    /// Returns all currently open windows.
    #[must_use]
    pub fn windows(&self) -> &[WindowState] {
        &self.windows
    }

    /// Looks up an open window by `id`.
    #[must_use]
    pub fn window(&self, id: WindowId) -> Option<&WindowState> {
        self.windows.iter().find(|win| win.id == id)
    }

    /// Looks up a mutable reference to an open window by `id`.
    #[must_use]
    pub fn window_mut(&mut self, id: WindowId) -> Option<&mut WindowState> {
        self.windows.iter_mut().find(|win| win.id == id)
    }

    /// Returns the identifier of the currently focused window, if any.
    #[must_use]
    pub const fn focused_window_id(&self) -> Option<WindowId> {
        self.focused_window
    }

    /// Returns a shared reference to the currently focused window, if any.
    #[must_use]
    pub fn focused_window(&self) -> Option<&WindowState> {
        self.focused_window.and_then(|id| self.window(id))
    }

    /// Returns a mutable reference to the currently focused window, if any.
    #[must_use]
    pub fn focused_window_mut(&mut self) -> Option<&mut WindowState> {
        let id = self.focused_window?;
        self.window_mut(id)
    }

    /// Replaces or clears the application-wide clipboard intent shared across windows.
    pub fn set_clipboard(&mut self, intent: Option<ClipboardIntent>) {
        self.clipboard = intent;
    }

    /// Returns the current application-wide clipboard intent, if any.
    #[must_use]
    pub const fn clipboard(&self) -> Option<&ClipboardIntent> {
        self.clipboard.as_ref()
    }

    /// Returns a shared reference to the active [`AppSettings`].
    #[must_use]
    pub const fn settings(&self) -> &AppSettings {
        &self.settings
    }

    /// Returns a mutable reference to the active [`AppSettings`].
    #[must_use]
    pub const fn settings_mut(&mut self) -> &mut AppSettings {
        &mut self.settings
    }
}

const fn next_monotonic_id(counter: &mut u64) -> u64 {
    let id = *counter;
    *counter = counter.saturating_add(1);
    id
}

fn push_bounded(stack: &mut VecDeque<Location>, location: Location) {
    if stack.len() >= MAX_HISTORY_LEN {
        stack.pop_front();
    }
    stack.push_back(location);
}

fn parent_location(location: &Location) -> Option<Location> {
    match location {
        Location::ThisPc => None,
        Location::Linux | Location::NetworkLocations | Location::Shell { .. } => {
            Some(Location::ThisPc)
        }
        Location::Fs(path) => {
            if explorer_fs::is_recycle_bin_disk_path(path) {
                return Some(Location::Shell {
                    parsing_name: "shell:RecycleBinFolder".to_owned(),
                    display_name: CompactString::const_new("Recycle Bin"),
                });
            }
            parent_fs_location(path)
        }
        Location::ZipArchive {
            archive_path,
            inner_dir,
        } => {
            let trimmed = inner_dir.trim_end_matches(['/', '\\']);
            if trimmed.is_empty() {
                return parent_fs_location(archive_path);
            }

            let parent_inner = trimmed
                .rfind(['/', '\\'])
                .map_or("", |sep| trimmed[..sep].trim_end_matches(['/', '\\']));

            Some(Location::ZipArchive {
                archive_path: archive_path.clone(),
                inner_dir: CompactString::new(parent_inner),
            })
        }
        Location::Remote {
            scheme,
            host,
            port,
            username,
            path,
        } => {
            let trimmed = path.trim_end_matches('/');
            if trimmed.is_empty() {
                return Some(Location::ThisPc);
            }
            let parent_path = trimmed
                .rfind('/')
                .map_or("/", |idx| if idx == 0 { "/" } else { &trimmed[..idx] });
            Some(Location::Remote {
                scheme: *scheme,
                host: host.clone(),
                port: *port,
                username: username.clone(),
                path: CompactString::new(parent_path),
            })
        }
    }
}

fn parent_fs_location(path: &std::path::Path) -> Option<Location> {
    if path.as_os_str().is_empty() {
        return None;
    }

    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => Some(Location::Fs(parent.to_path_buf())),
        _ => Some(Location::ThisPc),
    }
}

#[cfg(test)]
mod tests {
    mod tab {
        use std::path::PathBuf;

        use compact_str::CompactString;
        use explorer_fs::Location;

        use crate::settings::ViewMode;
        use crate::sort::{SortColumn, SortDirection};
        use crate::state::{MAX_HISTORY_LEN, TabId, TabState};

        #[test]
        fn navigate_pushes_back_history_clears_forward_and_bumps_generation() {
            let loc_a = Location::Fs(PathBuf::from(r"C:\Alpha"));
            let loc_b = Location::Fs(PathBuf::from(r"C:\Beta"));
            let loc_c = Location::Fs(PathBuf::from(r"C:\Gamma"));

            let mut tab = TabState::new(TabId(1), loc_a.clone(), ViewMode::Details);
            assert_eq!(tab.id(), TabId(1));
            assert_eq!(tab.location(), &loc_a);
            assert_eq!(tab.sort_column, SortColumn::Name);
            assert_eq!(tab.sort_direction, SortDirection::Ascending);
            assert_eq!(tab.view_mode, ViewMode::Details);
            let gen0 = tab.generation();

            // Navigating to the current location is a no-op.
            tab.set_selection([0, 2]);
            tab.navigate(loc_a.clone());
            assert_eq!(tab.generation(), gen0);
            assert!(tab.back_stack().is_empty());
            assert_eq!(tab.selection(), &[0, 2]);

            // Navigating to a new location pushes back history, clears selection, and bumps generation.
            tab.navigate(loc_b.clone());
            assert_eq!(tab.location(), &loc_b);
            assert_eq!(tab.back_stack().len(), 1);
            assert_eq!(tab.back_stack().back(), Some(&loc_a));
            assert!(tab.forward_stack().is_empty());
            assert_eq!(tab.selection(), []);
            let gen1 = tab.generation();
            assert!(gen1 > gen0);

            // Go back once so forward_stack is populated, then navigate elsewhere to verify forward clears.
            assert!(tab.go_back());
            assert_eq!(tab.location(), &loc_a);
            assert_eq!(tab.forward_stack().len(), 1);
            let gen2 = tab.generation();
            assert!(gen2 > gen1);

            tab.navigate(loc_c.clone());
            assert_eq!(tab.location(), &loc_c);
            assert_eq!(tab.back_stack().len(), 1);
            assert_eq!(tab.back_stack().back(), Some(&loc_a));
            assert!(tab.forward_stack().is_empty());
            assert!(tab.generation() > gen2);
        }

        #[test]
        fn go_back_and_go_forward_restore_locations_without_losing_stack() {
            let loc_a = Location::Fs(PathBuf::from(r"C:\One"));
            let loc_b = Location::Fs(PathBuf::from(r"C:\Two"));
            let loc_c = Location::Fs(PathBuf::from(r"C:\Three"));

            let mut tab = TabState::new(TabId(7), loc_a.clone(), ViewMode::List);
            let initial_gen = tab.generation();

            // Back/forward on empty stacks are no-ops.
            assert!(!tab.can_go_back());
            assert!(!tab.can_go_forward());
            assert!(!tab.go_back());
            assert!(!tab.go_forward());
            assert_eq!(tab.generation(), initial_gen);

            tab.navigate(loc_b.clone());
            tab.navigate(loc_c.clone());
            assert!(tab.can_go_back());
            assert!(!tab.can_go_forward());

            // Walk back to A.
            assert!(tab.go_back());
            assert_eq!(tab.location(), &loc_b);
            assert!(tab.can_go_back());
            assert!(tab.can_go_forward());

            assert!(tab.go_back());
            assert_eq!(tab.location(), &loc_a);
            assert!(!tab.can_go_back());
            assert!(tab.can_go_forward());
            assert!(!tab.go_back());

            // Walk forward all the way back to C.
            assert!(tab.go_forward());
            assert_eq!(tab.location(), &loc_b);
            assert!(tab.go_forward());
            assert_eq!(tab.location(), &loc_c);
            assert!(!tab.can_go_forward());
            assert!(!tab.go_forward());
            assert_eq!(tab.back_stack().len(), 2);
            assert_eq!(tab.back_stack().front(), Some(&loc_a));
            assert_eq!(tab.back_stack().back(), Some(&loc_b));
        }

        #[test]
        fn history_stacks_cap_at_64_entries() {
            assert_eq!(MAX_HISTORY_LEN, 64);

            let mut tab = TabState::new(
                TabId(2),
                Location::Fs(PathBuf::from(r"C:\dir_0")),
                ViewMode::Details,
            );

            // Navigate 80 times so back_stack overflows 64 and evicts the oldest entries.
            for idx in 1..=80_usize {
                tab.navigate(Location::Fs(PathBuf::from(format!(r"C:\dir_{idx}"))));
            }

            assert_eq!(tab.location(), &Location::Fs(PathBuf::from(r"C:\dir_80")));
            assert_eq!(tab.back_stack().len(), MAX_HISTORY_LEN);
            assert_eq!(
                tab.back_stack().front(),
                Some(&Location::Fs(PathBuf::from(r"C:\dir_16")))
            );
            assert_eq!(
                tab.back_stack().back(),
                Some(&Location::Fs(PathBuf::from(r"C:\dir_79")))
            );

            // Stepping back 64 times exhausts back_stack and fills forward_stack to 64.
            for _ in 0..MAX_HISTORY_LEN {
                assert!(tab.go_back());
            }
            assert!(!tab.go_back());
            assert_eq!(tab.location(), &Location::Fs(PathBuf::from(r"C:\dir_16")));
            assert_eq!(tab.forward_stack().len(), MAX_HISTORY_LEN);
            assert_eq!(
                tab.forward_stack().front(),
                Some(&Location::Fs(PathBuf::from(r"C:\dir_80")))
            );
            assert_eq!(
                tab.forward_stack().back(),
                Some(&Location::Fs(PathBuf::from(r"C:\dir_17")))
            );
        }

        #[test]
        fn go_up_from_drive_root_transitions_to_this_pc() {
            let mut tab = TabState::new(
                TabId(3),
                Location::Fs(PathBuf::from(r"C:\Users\Demo")),
                ViewMode::Details,
            );

            assert!(tab.go_up());
            assert_eq!(tab.location(), &Location::Fs(PathBuf::from(r"C:\Users")));
            assert!(tab.go_up());
            assert_eq!(tab.location(), &Location::Fs(PathBuf::from(r"C:\")));

            // Drive root transitions to Location::ThisPc.
            assert!(tab.go_up());
            assert_eq!(tab.location(), &Location::ThisPc);

            // Already at ThisPc: go_up is a no-op returning false.
            let gen_at_this_pc = tab.generation();
            assert!(!tab.go_up());
            assert_eq!(tab.location(), &Location::ThisPc);
            assert_eq!(tab.generation(), gen_at_this_pc);

            // UNC share root also transitions to Location::ThisPc.
            let mut unc_tab = TabState::new(
                TabId(4),
                Location::Fs(PathBuf::from(r"\\fileserver\share\docs")),
                ViewMode::Details,
            );
            assert!(unc_tab.go_up());
            assert_eq!(
                unc_tab.location(),
                &Location::Fs(PathBuf::from(r"\\fileserver\share\"))
            );
            assert!(unc_tab.go_up());
            assert_eq!(unc_tab.location(), &Location::ThisPc);
            assert!(!unc_tab.go_up());

            // Extended verbatim drive root also transitions cleanly to Location::ThisPc.
            let mut verbatim_tab = TabState::new(
                TabId(9),
                Location::Fs(PathBuf::from(r"\\?\C:\nested")),
                ViewMode::Details,
            );
            assert!(verbatim_tab.go_up());
            assert_eq!(
                verbatim_tab.location(),
                &Location::Fs(PathBuf::from(r"\\?\C:\"))
            );
            assert!(verbatim_tab.go_up());
            assert_eq!(verbatim_tab.location(), &Location::ThisPc);

            // Empty FS path cannot go up.
            let mut empty_tab =
                TabState::new(TabId(10), Location::Fs(PathBuf::new()), ViewMode::Details);
            assert!(!empty_tab.go_up());
        }

        #[test]
        fn go_up_from_zip_root_transitions_to_parent_fs_directory() {
            let archive_path = PathBuf::from(r"C:\Projects\archive.zip");
            let mut tab = TabState::new(
                TabId(5),
                Location::ZipArchive {
                    archive_path: archive_path.clone(),
                    inner_dir: CompactString::new("docs/2026/"),
                },
                ViewMode::Details,
            );

            // Nested inner dir -> parent inner dir.
            assert!(tab.go_up());
            assert_eq!(
                tab.location(),
                &Location::ZipArchive {
                    archive_path: archive_path.clone(),
                    inner_dir: CompactString::new("docs"),
                }
            );

            // Top-level inner dir -> archive root ("").
            assert!(tab.go_up());
            assert_eq!(
                tab.location(),
                &Location::ZipArchive {
                    archive_path: archive_path.clone(),
                    inner_dir: CompactString::new(""),
                }
            );

            // Archive root -> parent filesystem directory containing archive.zip.
            assert!(tab.go_up());
            assert_eq!(tab.location(), &Location::Fs(PathBuf::from(r"C:\Projects")));

            // Back button returns inside the archive root cleanly.
            assert!(tab.go_back());
            assert_eq!(
                tab.location(),
                &Location::ZipArchive {
                    archive_path,
                    inner_dir: CompactString::new(""),
                }
            );

            // Archive located directly at a drive root transitions to that drive root, then ThisPc.
            let mut root_zip = TabState::new(
                TabId(11),
                Location::ZipArchive {
                    archive_path: PathBuf::from(r"C:\backup.zip"),
                    inner_dir: CompactString::new(r"nested\sub\"),
                },
                ViewMode::Details,
            );
            assert!(root_zip.go_up());
            assert_eq!(
                root_zip.location(),
                &Location::ZipArchive {
                    archive_path: PathBuf::from(r"C:\backup.zip"),
                    inner_dir: CompactString::new("nested"),
                }
            );
            assert!(root_zip.go_up());
            assert_eq!(
                root_zip.location(),
                &Location::ZipArchive {
                    archive_path: PathBuf::from(r"C:\backup.zip"),
                    inner_dir: CompactString::new(""),
                }
            );
            assert!(root_zip.go_up());
            assert_eq!(root_zip.location(), &Location::Fs(PathBuf::from(r"C:\")));
            assert!(root_zip.go_up());
            assert_eq!(root_zip.location(), &Location::ThisPc);
        }

        #[test]
        fn selection_supports_deduped_set_bidirectional_range_and_clears_on_navigation() {
            let mut tab = TabState::new(
                TabId(6),
                Location::Fs(PathBuf::from(r"C:\Items")),
                ViewMode::LargeIcons,
            );

            tab.set_selection([5, 1, 5, 3, 1]);
            assert_eq!(tab.selection(), &[1, 3, 5]);

            tab.select_range(2, 5);
            assert_eq!(tab.selection(), &[2, 3, 4, 5]);

            // Reverse direction Shift+Click selects inclusive ascending indices.
            tab.select_range(6, 3);
            assert_eq!(tab.selection(), &[3, 4, 5, 6]);

            // Single-item range.
            tab.select_range(4, 4);
            assert_eq!(tab.selection(), &[4]);

            // Navigation clears selection.
            tab.navigate(Location::Fs(PathBuf::from(r"C:\Items\Sub")));
            assert_eq!(tab.selection(), []);

            // Back and forward also clear selection.
            tab.set_selection([0, 1]);
            assert!(tab.go_back());
            assert_eq!(tab.selection(), []);

            tab.set_selection([2]);
            assert!(tab.go_forward());
            assert_eq!(tab.selection(), []);

            tab.set_selection([7]);
            tab.clear_selection();
            assert_eq!(tab.selection(), []);
        }

        #[test]
        fn next_generation_increments_monotonically() {
            let mut tab = TabState::new(TabId(8), Location::ThisPc, ViewMode::Details);
            let g0 = tab.generation();
            let g1 = tab.next_generation();
            let g2 = tab.next_generation();
            assert_eq!(g1, g0 + 1);
            assert_eq!(g2, g1 + 1);
            assert_eq!(tab.generation(), g2);
        }
    }

    mod window {
        use std::path::PathBuf;

        use explorer_fs::Location;

        use crate::error::CoreError;
        use crate::settings::ViewMode;
        use crate::state::{CloseTabOutcome, RightDrawer, TabId, TabState, WindowId, WindowState};

        #[test]
        fn closing_last_tab_signals_window_close_and_keeps_active_index_valid() {
            let mut win = WindowState::new(
                WindowId(1),
                TabState::new(TabId(1), Location::ThisPc, ViewMode::Details),
            );
            let t2 = win.open_tab(
                Location::Fs(PathBuf::from(r"C:\A")),
                ViewMode::List,
                TabId(2),
            );
            let t3 = win.open_tab(
                Location::Fs(PathBuf::from(r"C:\B")),
                ViewMode::LargeIcons,
                TabId(3),
            );

            // Newly opened tab becomes active.
            assert_eq!(t2, TabId(2));
            assert_eq!(t3, TabId(3));
            assert_eq!(win.active_tab().map(TabState::id), Some(TabId(3)));
            assert_eq!(win.active_tab_index(), 2);

            // Closing an earlier tab shifts active_tab left so TabId(3) stays active.
            assert_eq!(win.close_tab(TabId(1)).unwrap(), CloseTabOutcome::TabClosed);
            assert_eq!(win.tabs().len(), 2);
            assert_eq!(win.active_tab().map(TabState::id), Some(TabId(3)));
            assert_eq!(win.active_tab_index(), 1);

            // Open a fourth tab, activate the first (TabId(2)), and close a later non-active tab.
            let t4 = win.open_tab(
                Location::Fs(PathBuf::from(r"C:\C")),
                ViewMode::Details,
                TabId(4),
            );
            assert_eq!(t4, TabId(4));
            win.activate_tab(TabId(2)).unwrap();
            assert_eq!(win.active_tab_index(), 0);
            assert_eq!(win.close_tab(TabId(4)).unwrap(), CloseTabOutcome::TabClosed);
            assert_eq!(win.active_tab().map(TabState::id), Some(TabId(2)));
            assert_eq!(win.active_tab_index(), 0);

            // Activate rightmost tab (TabId(3)) and close it -> active clamps to TabId(2).
            win.activate_tab(TabId(3)).unwrap();
            assert_eq!(win.close_tab(TabId(3)).unwrap(), CloseTabOutcome::TabClosed);
            assert_eq!(win.tabs().len(), 1);
            assert_eq!(win.active_tab().map(TabState::id), Some(TabId(2)));
            assert_eq!(win.active_tab_index(), 0);

            // Closing an unknown tab id fails cleanly without mutating state.
            assert!(matches!(
                win.close_tab(TabId(999)),
                Err(CoreError::InvalidTab(TabId(999)))
            ));

            // Closing the final remaining tab signals WindowShouldClose and keeps index valid (0).
            assert_eq!(
                win.close_tab(TabId(2)).unwrap(),
                CloseTabOutcome::WindowShouldClose
            );
            assert_eq!(win.tabs(), []);
            assert_eq!(win.active_tab_index(), 0);
            assert!(win.active_tab().is_none());
            assert!(win.active_tab_mut().is_none());
        }

        #[test]
        fn activate_tab_switches_active_tab_and_rejects_unknown_id() {
            let mut win = WindowState::new(
                WindowId(2),
                TabState::new(TabId(10), Location::ThisPc, ViewMode::Details),
            );
            win.open_tab(
                Location::Fs(PathBuf::from(r"C:\Work")),
                ViewMode::Details,
                TabId(11),
            );
            assert_eq!(win.active_tab().map(TabState::id), Some(TabId(11)));

            win.activate_tab(TabId(10)).unwrap();
            assert_eq!(win.active_tab().map(TabState::id), Some(TabId(10)));
            assert_eq!(win.active_tab_index(), 0);

            // Mutating active tab updates the selected tab in place.
            win.active_tab_mut()
                .unwrap()
                .navigate(Location::Fs(PathBuf::from(r"C:\Docs")));
            assert_eq!(
                win.active_tab().map(TabState::location),
                Some(&Location::Fs(PathBuf::from(r"C:\Docs")))
            );

            assert!(matches!(
                win.activate_tab(TabId(404)),
                Err(CoreError::InvalidTab(TabId(404)))
            ));
        }

        #[test]
        fn toggle_drawer_switches_between_preview_ai_and_closed() {
            let mut win = WindowState::new(
                WindowId(3),
                TabState::new(TabId(1), Location::ThisPc, ViewMode::Details),
            );
            assert_eq!(win.right_drawer(), RightDrawer::Closed);
            assert!(!win.is_preview_open());
            assert!(!win.is_ai_organizer_open());

            win.toggle_drawer(RightDrawer::Preview);
            assert!(win.is_preview_open());
            assert!(!win.is_ai_organizer_open());
            assert_eq!(win.right_drawer(), RightDrawer::Preview);

            // Opening AI Organizer keeps Preview open simultaneously!
            win.toggle_drawer(RightDrawer::AiOrganizer);
            assert!(win.is_preview_open());
            assert!(win.is_ai_organizer_open());
            assert_eq!(win.right_drawer(), RightDrawer::AiOrganizer);

            // Toggling AI Organizer closes only AI Organizer, preserving Preview.
            win.toggle_drawer(RightDrawer::AiOrganizer);
            assert!(win.is_preview_open());
            assert!(!win.is_ai_organizer_open());
            assert_eq!(win.right_drawer(), RightDrawer::Preview);

            // Toggling Preview closes Preview as well.
            win.toggle_drawer(RightDrawer::Preview);
            assert!(!win.is_preview_open());
            assert!(!win.is_ai_organizer_open());
            assert_eq!(win.right_drawer(), RightDrawer::Closed);

            // `RightDrawer::Closed` closes both when open simultaneously.
            win.set_preview_open(true);
            win.set_ai_organizer_open(true);
            win.toggle_drawer(RightDrawer::Closed);
            assert!(!win.is_preview_open());
            assert!(!win.is_ai_organizer_open());
        }
    }

    mod app {
        use std::path::PathBuf;

        use explorer_fs::Location;

        use crate::error::CoreError;
        use crate::settings::{AppSettings, ViewMode};
        use crate::state::{AppState, ClipboardIntent, ClipboardOp, TabId, WindowId};

        #[test]
        fn multi_window_open_tab_targets_focused_window_and_shares_clipboard() {
            let settings = AppSettings {
                default_view: ViewMode::LargeIcons,
                ..AppSettings::default()
            };
            let mut app = AppState::new(settings);
            assert_eq!(app.focused_window_id(), None);
            assert!(app.clipboard().is_none());

            let w1 = app.open_window(Location::ThisPc);
            let w2 = app.open_window(Location::Fs(PathBuf::from(r"C:\Window2")));
            assert_ne!(w1, w2);
            assert_eq!(app.focused_window_id(), Some(w2));

            // Focus window 1 and open a new tab in the active window.
            app.focus_window(w1).unwrap();
            assert_eq!(app.focused_window_id(), Some(w1));

            let new_tab = app
                .open_tab_in_active_window(Location::Fs(PathBuf::from(r"C:\Downloads")))
                .unwrap();

            let win1 = app.window(w1).unwrap();
            let win2 = app.window(w2).unwrap();
            assert_eq!(win1.tabs().len(), 2);
            assert_eq!(win2.tabs().len(), 1);
            assert_eq!(win1.active_tab().unwrap().id(), new_tab);
            assert_eq!(
                win1.active_tab().unwrap().location(),
                &Location::Fs(PathBuf::from(r"C:\Downloads"))
            );
            assert_eq!(win1.active_tab().unwrap().view_mode, ViewMode::LargeIcons);

            // Clipboard intent is shared across all windows at AppState level.
            let intent = ClipboardIntent {
                op: ClipboardOp::Cut,
                paths: vec![PathBuf::from(r"C:\Downloads\report.pdf")],
            };
            app.set_clipboard(Some(intent.clone()));
            assert_eq!(app.clipboard(), Some(&intent));

            // Focusing window 2 still sees the exact same shared clipboard.
            app.focus_window(w2).unwrap();
            assert_eq!(app.clipboard(), Some(&intent));

            // Copy intent replaces Cut intent cleanly.
            let copy_intent = ClipboardIntent {
                op: ClipboardOp::Copy,
                paths: vec![PathBuf::from(r"C:\Window2\notes.txt")],
            };
            app.set_clipboard(Some(copy_intent.clone()));
            assert_eq!(app.clipboard(), Some(&copy_intent));

            app.set_clipboard(None);
            assert!(app.clipboard().is_none());
        }

        #[test]
        fn close_window_updates_focus_and_rejects_invalid_operations() {
            let mut app = AppState::new(AppSettings::default());

            // Opening a tab when no window exists fails cleanly without panicking.
            assert!(matches!(
                app.open_tab_in_active_window(Location::ThisPc),
                Err(CoreError::NoActiveWindow)
            ));

            let w1 = app.open_window(Location::ThisPc);
            let w2 = app.open_window(Location::Fs(PathBuf::from(r"C:\Second")));
            let w3 = app.open_window(Location::Fs(PathBuf::from(r"C:\Third")));
            assert_eq!(app.focused_window_id(), Some(w3));

            // Unknown window IDs return CoreError::InvalidWindow.
            let missing = WindowId(999);
            assert!(matches!(
                app.focus_window(missing),
                Err(CoreError::InvalidWindow(WindowId(999)))
            ));
            assert!(matches!(
                app.close_window(missing),
                Err(CoreError::InvalidWindow(WindowId(999)))
            ));

            // Closing a non-focused window leaves focus on w3.
            app.close_window(w1).unwrap();
            assert!(app.window(w1).is_none());
            assert_eq!(app.focused_window_id(), Some(w3));

            // Closing the focused window shifts focus to the remaining window (w2).
            app.close_window(w3).unwrap();
            assert!(app.window(w3).is_none());
            assert_eq!(app.focused_window_id(), Some(w2));
            assert_eq!(
                app.focused_window().map(super::super::WindowState::id),
                Some(w2)
            );
            assert!(app.focused_window_mut().is_some());

            // Closing the last window clears focus.
            app.close_window(w2).unwrap();
            assert_eq!(app.windows(), []);
            assert_eq!(app.focused_window_id(), None);
            assert!(app.focused_window().is_none());
            assert!(app.focused_window_mut().is_none());
            assert!(matches!(
                app.open_tab_in_active_window(Location::ThisPc),
                Err(CoreError::NoActiveWindow)
            ));

            // Window and tab IDs remain strictly monotonic even after all windows close.
            let w4 = app.open_window(Location::ThisPc);
            assert!(w4 > w3);
            assert!(app.window_mut(w4).is_some());
            assert!(matches!(
                app.open_tab_in_window(missing, Location::ThisPc),
                Err(CoreError::InvalidWindow(WindowId(999)))
            ));

            // Settings accessors allow reading and updating settings in place.
            assert!(!app.settings().show_hidden);
            app.settings_mut().show_hidden = true;
            assert!(app.settings().show_hidden);

            // Display formatting on IDs and CoreError variants.
            assert_eq!(WindowId(42).to_string(), "42");
            assert_eq!(TabId(7).to_string(), "7");
            assert!(
                CoreError::InvalidWindow(WindowId(42))
                    .to_string()
                    .contains("42")
            );
            assert!(CoreError::InvalidTab(TabId(7)).to_string().contains('7'));
            assert_ne!(CoreError::NoActiveWindow.to_string(), "");
        }

        #[test]
        fn move_tab_reorders_tabs_and_preserves_active_tab_selection() {
            let mut app = AppState::new(AppSettings::default());
            let win_id = app.open_window(Location::ThisPc);
            let t1 = app.window(win_id).unwrap().tabs()[0].id();
            let t2 = app
                .open_tab_in_window(win_id, Location::Fs(PathBuf::from(r"C:\")))
                .unwrap();
            let t3 = app
                .open_tab_in_window(win_id, Location::Fs(PathBuf::from(r"F:\")))
                .unwrap();
            let win = app.window_mut(win_id).unwrap();

            // Active tab starts at t3 (index 2).
            assert_eq!(win.active_tab_index(), 2);
            assert_eq!(
                win.tabs()
                    .iter()
                    .map(super::super::TabState::id)
                    .collect::<Vec<_>>(),
                vec![t1, t2, t3]
            );

            // Moving active tab t3 from index 2 to index 0 keeps t3 active.
            assert!(win.move_tab(2, 0));
            assert_eq!(
                win.tabs()
                    .iter()
                    .map(super::super::TabState::id)
                    .collect::<Vec<_>>(),
                vec![t3, t1, t2]
            );
            assert_eq!(win.active_tab_index(), 0);
            assert_eq!(win.active_tab().unwrap().id(), t3);

            // Moving inactive tab t2 from index 2 to index 0 shifts active tab t3 to index 1.
            assert!(win.move_tab(2, 0));
            assert_eq!(
                win.tabs()
                    .iter()
                    .map(super::super::TabState::id)
                    .collect::<Vec<_>>(),
                vec![t2, t3, t1]
            );
            assert_eq!(win.active_tab_index(), 1);
            assert_eq!(win.active_tab().unwrap().id(), t3);

            // No-op and out-of-bounds moves return false without mutating order.
            assert!(!win.move_tab(1, 1));
            assert!(!win.move_tab(0, 99));
            assert!(!win.move_tab(99, 0));
        }
    }
}
