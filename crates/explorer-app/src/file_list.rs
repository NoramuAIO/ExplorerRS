//! Virtualized file list views (`Details`, `List`, `LargeIcons`), inline `F2` rename,
//! context menus, and keyboard/mouse file operations.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;

use explorer_core::{Locale, SortColumn, SortDirection, TextKey, ViewMode, format_bytes, tr};
use explorer_fs::{
    EntryFlags, ExtId, ExtInterner, FileEntry, IconCache, Location, RgbaImage, ThumbnailCache,
    is_per_file_icon_ext,
};
use explorer_search::SearchHit;
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{
    AnyElement, App, Context, Entity, FocusHandle, ImageSource, InteractiveElement, IntoElement,
    KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Point,
    RenderImage, StatefulInteractiveElement, Styled, UniformListScrollHandle, Window, actions,
    deferred, div, img, px, rgb, uniform_list,
};
use image::{Frame, ImageBuffer, Rgba};
use lru::LruCache;
use serde::Serialize;

use crate::icons::{AppIcon, palette, render_icon, render_tinted_badge};
use crate::theme::FluentTheme;

const DETAILS_ROW_HEIGHT: f32 = 28.0;
const LIST_ROW_HEIGHT: f32 = 26.0;
const LARGE_ICON_ROW_HEIGHT: f32 = 128.0;
const LARGE_ICON_COLUMNS: usize = 5;
const THUMBNAIL_EDGE_PX: u32 = 96;
const RENDER_ICON_CACHE_CAP: NonZeroUsize = NonZeroUsize::MIN.saturating_add(255);
const RENDER_PATH_ICON_CACHE_CAP: NonZeroUsize = NonZeroUsize::MIN.saturating_add(255);
const RENDER_THUMB_CACHE_CAP: NonZeroUsize = NonZeroUsize::MIN.saturating_add(255);

const RESERVED_DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

actions!(
    file_list,
    [
        SelectAll,
        RenameSelected,
        NewFolder,
        UndoFileOp,
        CopySelected,
        CutSelected,
        PasteClipboard,
        DeleteSelected,
        DeletePermanentSelected,
        OpenProperties,
        OpenSelected,
        CancelInlineEdit,
    ]
);

/// Registers keyboard shortcuts scoped to the `"FileList"` key context.
pub fn register_file_list_keybindings(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-a", SelectAll, Some("FileList")),
        KeyBinding::new("f2", RenameSelected, Some("FileList")),
        KeyBinding::new("ctrl-shift-n", NewFolder, Some("FileList")),
        KeyBinding::new("ctrl-z", UndoFileOp, Some("FileList")),
        KeyBinding::new("ctrl-c", CopySelected, Some("FileList")),
        KeyBinding::new("ctrl-x", CutSelected, Some("FileList")),
        KeyBinding::new("ctrl-v", PasteClipboard, Some("FileList")),
        KeyBinding::new("delete", DeleteSelected, Some("FileList")),
        KeyBinding::new("shift-delete", DeletePermanentSelected, Some("FileList")),
        KeyBinding::new("alt-enter", OpenProperties, Some("FileList")),
        KeyBinding::new("enter", OpenSelected, Some("FileList")),
        KeyBinding::new("escape", CancelInlineEdit, Some("FileList")),
        KeyBinding::new("escape", CancelInlineEdit, Some("ExplorerWindow")),
    ]);
}

/// Validation failure reasons for Windows filenames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilenameValidationError {
    /// Name is empty or whitespace-only.
    Empty,
    /// Name contains illegal Win32 characters (`<>:"/\|?*` or ASCII control chars).
    InvalidChars,
    /// Name ends with a trailing space or dot.
    TrailingSpaceOrDot,
    /// Name matches a reserved Win32 device name (`CON`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`, etc.).
    ReservedDeviceName,
}

impl FilenameValidationError {
    /// Maps this validation error to its localized [`TextKey`].
    #[must_use]
    pub const fn to_text_key(self) -> TextKey {
        match self {
            Self::Empty => TextKey::InvalidFilenameEmpty,
            Self::InvalidChars => TextKey::InvalidFilenameChars,
            Self::TrailingSpaceOrDot => TextKey::InvalidFilenameTrailing,
            Self::ReservedDeviceName => TextKey::InvalidFilenameReserved,
        }
    }
}

/// Validates `name` against Windows filesystem naming rules.
///
/// Rejects empty/whitespace-only names, Win32 illegal characters (`<>:"/\|?*` and control chars),
/// trailing spaces or dots, and reserved Win32 device names (`CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`–`COM9`, `LPT1`–`LPT9`, with or without an extension).
///
/// # Errors
///
/// Returns [`FilenameValidationError`] describing why `name` is invalid on Windows.
pub fn validate_windows_filename(name: &str) -> Result<(), FilenameValidationError> {
    if name.trim().is_empty() {
        return Err(FilenameValidationError::Empty);
    }

    if name.chars().any(|ch| {
        matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (ch as u32) < 0x20
    }) {
        return Err(FilenameValidationError::InvalidChars);
    }

    if name.ends_with(' ') || name.ends_with('.') {
        return Err(FilenameValidationError::TrailingSpaceOrDot);
    }

    let stem = name.split('.').next().unwrap_or(name);
    if RESERVED_DEVICE_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return Err(FilenameValidationError::ReservedDeviceName);
    }

    Ok(())
}

/// Computes the byte range to pre-select when initiating inline `F2` rename.
///
/// Directories select the entire name (`0..name.len()`). Files select the stem before the final
/// `.` when a non-leading extension exists (for example `"archive.tar.gz"` -> `0..11`), and select
/// the full name for dotfiles without a secondary extension (for example `".gitignore"` -> `0..10`).
#[must_use]
pub fn filename_stem_selection_range(name: &str, is_dir: bool) -> Range<usize> {
    if is_dir {
        return 0..name.len();
    }
    match name.rfind('.') {
        Some(dot_idx) if dot_idx > 0 => 0..dot_idx,
        _ => 0..name.len(),
    }
}

/// JSON request payload sent to `explorer-shell-helper.exe` on standard input.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ShellMenuRequestPayload {
    /// Owner window handle (`HWND` as `isize`).
    pub owner_hwnd: isize,
    /// Horizontal screen coordinate in physical pixels.
    pub screen_x: i32,
    /// Vertical screen coordinate in physical pixels.
    pub screen_y: i32,
    /// Target filesystem paths for the classic Windows Shell context menu.
    pub paths: Vec<PathBuf>,
}

/// Executes a prepared `explorer-shell-helper` [`Command`] with `payload` piped to stdin.
///
/// Maps spawn failures, I/O errors, or non-zero child exit codes to a non-fatal `Err(String)`
/// and logs a warning without panicking.
///
/// # Errors
///
/// Returns an `Err(String)` if spawning fails, writing stdin fails, or the child exits non-zero.
pub fn run_shell_menu_command(
    cmd: &mut Command,
    payload: &ShellMenuRequestPayload,
) -> Result<(), String> {
    let json = serde_json::to_string(payload)
        .map_err(|err| format!("failed to serialize shell menu request: {err}"))?;

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn explorer-shell-helper: {err}"))?;

    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(json.as_bytes())
    {
        tracing::warn!(
            ?err,
            "failed to write request JSON to explorer-shell-helper"
        );
        return Err(format!("failed to write request JSON: {err}"));
    }

    let output = child
        .wait_with_output()
        .map_err(|err| format!("failed waiting for explorer-shell-helper: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        tracing::warn!(
            code = output.status.code(),
            stderr = %stderr.trim(),
            "explorer-shell-helper exited with non-zero status"
        );
        return Err(format!(
            "explorer-shell-helper exited with status {:?}",
            output.status.code()
        ));
    }

    Ok(())
}

/// Executes `explorer-shell-helper.exe` synchronously (intended for background executors)
/// returning when the classic Windows Shell context menu finishes.
pub fn run_shell_menu_helper(payload: &ShellMenuRequestPayload) {
    if payload.paths.is_empty() {
        return;
    }
    let helper_exe = resolve_shell_helper_path();
    let mut cmd = Command::new(&helper_exe);
    if let Err(err) = run_shell_menu_command(&mut cmd, payload) {
        tracing::warn!(%err, helper = %helper_exe.display(), "shell context menu helper failed");
    }
}

fn resolve_shell_helper_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("explorer-shell-helper.exe");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("explorer-shell-helper.exe")
}

/// Opens `dir` in Windows Terminal (`wt.exe`), falling back to `powershell.exe`.
pub fn open_in_terminal(dir: &Path) {
    let wt_res = Command::new("wt.exe").arg("-d").arg(dir).spawn();
    if wt_res.is_ok() {
        return;
    }
    let ps_cmd = format!(
        "Set-Location -LiteralPath '{}'",
        dir.to_string_lossy().replace('\'', "''")
    );
    if let Err(err) = Command::new("powershell.exe")
        .args(["-NoExit", "-Command", &ps_cmd])
        .spawn()
    {
        tracing::warn!(?err, path = %dir.display(), "failed to launch terminal");
    }
}

/// Returns the path to Visual Studio Code if present on `PATH` or in `%LOCALAPPDATA%`.
#[must_use]
pub fn find_vscode_executable() -> Option<PathBuf> {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for candidate in ["Code.exe", "code.cmd"] {
                let full = dir.join(candidate);
                if full.is_file() {
                    return Some(full);
                }
            }
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let user_install = PathBuf::from(local_app_data)
            .join("Programs")
            .join("Microsoft VS Code")
            .join("Code.exe");
        if user_install.is_file() {
            return Some(user_install);
        }
    }
    None
}

/// Opens `target` in Visual Studio Code if installed.
pub fn open_in_vscode(target: &Path) {
    let Some(exe) = find_vscode_executable() else {
        return;
    };
    if let Err(err) = Command::new(&exe).arg(target).spawn() {
        tracing::warn!(?err, exe = %exe.display(), target = %target.display(), "failed to launch VS Code");
    }
}

/// Reversible file operation stored on the per-window `Ctrl+Z` undo stack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoAction {
    /// Reverts an inline rename (`from` -> `to`) by renaming `to` back to `from`.
    Rename {
        /// Original path before the rename.
        from: PathBuf,
        /// New path after the rename.
        to: PathBuf,
    },
    /// Reverts a move operation by moving each destination path back to its original location.
    Move {
        /// `(original_src, moved_dst)` pairs recorded when the move succeeded.
        moves: Vec<(PathBuf, PathBuf)>,
    },
}

/// Floating GPUI context menu state.
#[derive(Debug, Clone)]
pub struct ContextMenuState {
    /// Window-relative anchor position where the menu was opened.
    pub position: Point<Pixels>,
    /// Index of the right-clicked entry, or `None` when right-clicking background space.
    pub target_index: Option<usize>,
}

type RenderIconLru = Rc<RefCell<LruCache<(ExtId, bool), Arc<RenderImage>>>>;
type RenderPathIconLru = Rc<RefCell<LruCache<PathBuf, Arc<RenderImage>>>>;
type RenderThumbLru = Rc<RefCell<LruCache<(PathBuf, u32), Arc<RenderImage>>>>;

/// Shared icon and thumbnail caches paired with bounded GPU-ready `RenderImage` LRU maps.
pub struct FileListRenderCaches {
    icon_cache: Arc<IconCache>,
    thumbnail_cache: Arc<ThumbnailCache>,
    render_icons: RenderIconLru,
    render_path_icons: RenderPathIconLru,
    render_thumbs: RenderThumbLru,
    failed_icons: HashSet<(ExtId, bool)>,
    failed_path_icons: HashSet<PathBuf>,
    failed_thumbs: HashSet<(PathBuf, u32)>,
    pending_icons: HashSet<(ExtId, bool)>,
    pending_path_icons: HashSet<PathBuf>,
    pending_thumbs: HashSet<(PathBuf, u32)>,
}

impl FileListRenderCaches {
    /// Creates a new render cache wrapper around shared [`IconCache`] and [`ThumbnailCache`].
    #[must_use]
    pub fn new(icon_cache: Arc<IconCache>, thumbnail_cache: Arc<ThumbnailCache>) -> Self {
        Self {
            icon_cache,
            thumbnail_cache,
            render_icons: Rc::new(RefCell::new(LruCache::new(RENDER_ICON_CACHE_CAP))),
            render_path_icons: Rc::new(RefCell::new(LruCache::new(RENDER_PATH_ICON_CACHE_CAP))),
            render_thumbs: Rc::new(RefCell::new(LruCache::new(RENDER_THUMB_CACHE_CAP))),
            failed_icons: HashSet::new(),
            failed_path_icons: HashSet::new(),
            failed_thumbs: HashSet::new(),
            pending_icons: HashSet::new(),
            pending_path_icons: HashSet::new(),
            pending_thumbs: HashSet::new(),
        }
    }

    /// Clears negative-cache entries so a manual directory refresh can retry failed loads.
    pub fn clear_failed(&mut self) {
        self.failed_icons.clear();
        self.failed_path_icons.clear();
        self.failed_thumbs.clear();
    }
}

/// Converts an RGBA8 [`RgbaImage`] into a BGRA8 GPUI [`RenderImage`].
#[must_use]
pub fn rgba_to_render_image(src: &RgbaImage) -> Option<Arc<RenderImage>> {
    if src.width == 0 || src.height == 0 {
        return None;
    }
    let mut bgra = Vec::with_capacity(src.pixels.len());
    for chunk in src.pixels.as_chunks::<4>().0 {
        bgra.push(chunk[2]);
        bgra.push(chunk[1]);
        bgra.push(chunk[0]);
        bgra.push(chunk[3]);
    }
    let buf: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(src.width, src.height, bgra)?;
    let frame = Frame::new(buf);
    Some(Arc::new(RenderImage::new(vec![frame])))
}

/// Context menu action dispatched from the GPUI floating context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextMenuAction {
    Open,
    OpenFileLocation,
    Cut,
    Copy,
    Paste,
    Rename,
    Delete,
    OpenInTerminal,
    OpenInVsCode,
    PinToggle,
    AiOrganize,
    Properties,
    WindowsShellMenu,
}

/// Callback invoked when selecting a row/tile by index (`ctrl`, `shift`).
pub type SelectEntryCallback = Box<dyn Fn(usize, bool, bool, &mut Window, &mut App)>;
/// Callback invoked when opening a row/tile by index.
pub type OpenIndexCallback = Box<dyn Fn(usize, &mut Window, &mut App)>;
/// Callback invoked when opening a context menu (`index`, `position`, `shift`).
pub type OpenContextMenuCallback =
    Box<dyn Fn(Option<usize>, Point<Pixels>, bool, &mut Window, &mut App)>;
/// Callback invoked when clicking a Details column header to sort.
pub type SortColumnCallback = Box<dyn Fn(SortColumn, &mut Window, &mut App)>;
/// Callback invoked to lazily fetch an extension icon.
pub type RequestIconCallback = Box<dyn Fn(ExtId, Option<String>, bool, &mut App)>;
/// Callback invoked to lazily fetch a per-file icon (`.lnk`, `.exe`, `.ico`, `.url`).
pub type RequestPathIconCallback = Box<dyn Fn(PathBuf, EntryFlags, &mut App)>;
/// Callback invoked to lazily fetch a thumbnail.
pub type RequestThumbnailCallback = Box<dyn Fn(PathBuf, EntryFlags, &mut App)>;
/// Callback invoked to initiate an OLE drag from an entry index.
pub type DragStartCallback = Box<dyn Fn(usize, &mut Window, &mut App)>;

/// Callbacks connecting [`FileListState`] rendering to [`crate::shell::ExplorerWindow`].
#[expect(
    clippy::struct_field_names,
    reason = "Callback fields use standard on_* event naming"
)]
pub struct FileListCallbacks {
    pub on_select: SelectEntryCallback,
    pub on_open_index: OpenIndexCallback,
    pub on_open_context_menu: OpenContextMenuCallback,
    pub on_sort_column: SortColumnCallback,
    pub on_request_icon: RequestIconCallback,
    pub on_request_path_icon: RequestPathIconCallback,
    pub on_request_thumbnail: RequestThumbnailCallback,
    pub on_drag_start: DragStartCallback,
}

/// Shared cell tracking an armed left-button drag `(index, origin_position)` before threshold.
pub type PendingDragCell = Rc<Cell<Option<(usize, Point<Pixels>)>>>;

/// View-local UI state for the virtualized file list (scroll handle, inline rename, context menu,
/// selection anchor, undo stack, and render caches).
pub struct FileListState {
    pub scroll_handle: UniformListScrollHandle,
    pub focus_handle: FocusHandle,
    pub selection_anchor: Option<usize>,
    pub renaming_index: Option<usize>,
    pub rename_input: Entity<InputState>,
    pub rename_error: Option<TextKey>,
    pub context_menu: Option<ContextMenuState>,
    pub drop_highlight: bool,
    pub pending_drag: PendingDragCell,
    pub undo_stack: Vec<UndoAction>,
    pub caches: FileListRenderCaches,
}

impl FileListState {
    /// Initializes a new [`FileListState`] with shared [`IconCache`] and [`ThumbnailCache`].
    pub fn new(
        icon_cache: Arc<IconCache>,
        thumbnail_cache: Arc<ThumbnailCache>,
        rename_input: Entity<InputState>,
        focus_handle: FocusHandle,
    ) -> Self {
        Self {
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle,
            selection_anchor: None,
            renaming_index: None,
            rename_input,
            rename_error: None,
            context_menu: None,
            drop_highlight: false,
            pending_drag: Rc::new(Cell::new(None)),
            undo_stack: Vec::new(),
            caches: FileListRenderCaches::new(icon_cache, thumbnail_cache),
        }
    }

    /// Clears negative-cached icon and thumbnail misses on directory refresh.
    pub fn clear_failed_caches(&mut self) {
        self.caches.clear_failed();
    }

    /// Requests an icon in the background if not already cached, negative-cached, or pending.
    pub fn ensure_icon_requested(
        &mut self,
        ext_id: ExtId,
        ext: Option<String>,
        is_dir: bool,
        generation: u64,
        cx: &mut Context<crate::shell::ExplorerWindow>,
    ) {
        let key = (ext_id, is_dir);
        if self.caches.render_icons.borrow().contains(&key)
            || self.caches.failed_icons.contains(&key)
            || !self.caches.pending_icons.insert(key)
        {
            return;
        }
        let icon_cache = Arc::clone(&self.caches.icon_cache);
        cx.spawn(async move |weak, cx| {
            let ext_owned = ext.unwrap_or_default();
            let loaded = cx
                .background_executor()
                .spawn(async move { icon_cache.get_or_load_ext(ext_id, &ext_owned, is_dir) })
                .await;
            let _ = weak.update(cx, |win, cx| {
                win.file_list.caches.pending_icons.remove(&key);
                if win.active_generation() != generation {
                    return;
                }
                if let Ok(rgba) = loaded
                    && let Some(render_img) = rgba_to_render_image(&rgba)
                {
                    win.file_list
                        .caches
                        .render_icons
                        .borrow_mut()
                        .put(key, render_img);
                    cx.notify();
                } else {
                    win.file_list.caches.failed_icons.insert(key);
                }
            });
        })
        .detach();
    }

    /// Requests a per-file icon (`.lnk`, `.exe`, `.ico`, `.url`) in the background if not already
    /// cached, negative-cached, or pending.
    pub fn ensure_path_icon_requested(
        &mut self,
        path: PathBuf,
        flags: EntryFlags,
        generation: u64,
        cx: &mut Context<crate::shell::ExplorerWindow>,
    ) {
        if self.caches.render_path_icons.borrow().contains(&path)
            || self.caches.failed_path_icons.contains(&path)
            || !self.caches.pending_path_icons.insert(path.clone())
        {
            return;
        }
        let icon_cache = Arc::clone(&self.caches.icon_cache);
        let key = path.clone();
        cx.spawn(async move |weak, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { icon_cache.get_or_load_path(&path, flags) })
                .await;
            let _ = weak.update(cx, |win, cx| {
                win.file_list.caches.pending_path_icons.remove(&key);
                if win.active_generation() != generation {
                    return;
                }
                if let Ok(rgba) = loaded
                    && let Some(render_img) = rgba_to_render_image(&rgba)
                {
                    win.file_list
                        .caches
                        .render_path_icons
                        .borrow_mut()
                        .put(key, render_img);
                    cx.notify();
                } else {
                    win.file_list.caches.failed_path_icons.insert(key);
                }
            });
        })
        .detach();
    }

    /// Requests a thumbnail in the background if not already cached, negative-cached, or pending.
    ///
    /// Cloud-only placeholders (`EntryFlags::CLOUD_PLACEHOLDER`) are passed through to
    /// [`ThumbnailCache::get_or_load`], which enforces `SIIGBF_INCACHEONLY` so offline files are
    /// never hydrated.
    pub fn ensure_thumbnail_requested(
        &mut self,
        path: PathBuf,
        flags: EntryFlags,
        generation: u64,
        cx: &mut Context<crate::shell::ExplorerWindow>,
    ) {
        let key = (path.clone(), THUMBNAIL_EDGE_PX);
        if self.caches.render_thumbs.borrow().contains(&key)
            || self.caches.failed_thumbs.contains(&key)
            || !self.caches.pending_thumbs.insert(key.clone())
        {
            return;
        }
        let thumb_cache = Arc::clone(&self.caches.thumbnail_cache);
        cx.spawn(async move |weak, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { thumb_cache.get_or_load(&path, flags, THUMBNAIL_EDGE_PX) })
                .await;
            let _ = weak.update(cx, |win, cx| {
                win.file_list.caches.pending_thumbs.remove(&key);
                if win.active_generation() != generation {
                    return;
                }
                if let Ok(Some(rgba)) = loaded
                    && let Some(render_img) = rgba_to_render_image(&rgba)
                {
                    win.file_list
                        .caches
                        .render_thumbs
                        .borrow_mut()
                        .put(key, render_img);
                    cx.notify();
                } else {
                    win.file_list.caches.failed_thumbs.insert(key);
                }
            });
        })
        .detach();
    }
}

/// Snapshot of view properties needed to render the virtualized file list.
pub struct FileListRenderProps<'a> {
    pub location: &'a Location,
    pub entries: &'a Arc<Vec<FileEntry>>,
    pub interner: &'a Arc<ExtInterner>,
    pub selection: &'a [usize],
    pub view_mode: ViewMode,
    pub sort_column: SortColumn,
    pub sort_direction: SortDirection,
    pub is_loading: bool,
    pub load_error: Option<&'a str>,
    pub search_active: bool,
    pub search_hits: &'a Arc<Vec<SearchHit>>,
    pub search_root: Option<&'a Path>,
    pub theme: FluentTheme,
    pub locale: Locale,
}

/// Renders the virtualized [`FileListState`] (`Details`, `List`, or `LargeIcons`) plus any
/// floating GPUI context menu overlay.
#[expect(
    clippy::too_many_lines,
    reason = "Renders virtualized file list container with drag/drop and empty/error states"
)]
pub fn render_file_list(
    state: &FileListState,
    props: &FileListRenderProps<'_>,
    cb: FileListCallbacks,
) -> AnyElement {
    let selected_set: HashSet<usize> = props.selection.iter().copied().collect();
    let cb = Rc::new(cb);

    let cb_bg = Rc::clone(&cb);
    let cb_drag = Rc::clone(&cb);
    let pending_drag_move = Rc::clone(&state.pending_drag);
    let pending_drag_up = Rc::clone(&state.pending_drag);
    let mut container = div()
        .id("file-list-root")
        .relative()
        .flex_1()
        .h_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(props.theme.bg_canvas())
        .key_context("FileList")
        .track_focus(&state.focus_handle)
        .on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                (cb_bg.on_open_context_menu)(
                    None,
                    event.position,
                    event.modifiers.shift,
                    window,
                    cx,
                );
            },
        )
        .on_mouse_up(MouseButton::Left, move |_, _, _| {
            pending_drag_up.set(None);
        })
        .on_mouse_move(move |event: &MouseMoveEvent, window, cx| {
            if event.pressed_button == Some(MouseButton::Left)
                && let Some((idx, origin)) = pending_drag_move.get()
            {
                let dx = (f32::from(event.position.x) - f32::from(origin.x)).abs();
                let dy = (f32::from(event.position.y) - f32::from(origin.y)).abs();
                if dx > 4.0 || dy > 4.0 {
                    pending_drag_move.set(None);
                    (cb_drag.on_drag_start)(idx, window, cx);
                }
            }
        });

    if state.drop_highlight {
        container = container.border_2().border_color(rgb(props.theme.accent));
    }

    if props.search_active {
        if props.search_hits.is_empty() && !props.is_loading {
            container = container.child(
                div()
                    .id("file-list-search-empty")
                    .flex_1()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(12.0))
                    .child(render_tinted_badge(
                        AppIcon::Search,
                        48.0,
                        22.0,
                        props.theme.accent,
                        props.theme.dwm_dark,
                    ))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(props.theme.text_muted))
                            .child(tr(props.locale, TextKey::SearchNoResults)),
                    ),
            );
        } else {
            container = container
                .child(render_search_header(props.theme, props.locale))
                .child(render_search_rows(state, props, &selected_set, &cb));
        }
    } else if props.entries.is_empty() && !props.is_loading {
        let empty_or_err = if let Some(err) = props.load_error {
            div()
                .id("file-list-error")
                .flex_1()
                .size_full()
                .px(px(24.0))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .child(render_tinted_badge(
                    AppIcon::Info,
                    44.0,
                    20.0,
                    props.theme.danger,
                    props.theme.dwm_dark,
                ))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(props.theme.danger))
                        .child(err.to_owned()),
                )
        } else {
            div()
                .id("file-list-empty")
                .flex_1()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.0))
                .child(render_tinted_badge(
                    AppIcon::Folder,
                    48.0,
                    22.0,
                    palette::FOLDER,
                    props.theme.dwm_dark,
                ))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(props.theme.text_muted))
                        .child(tr(props.locale, TextKey::EmptyFolder)),
                )
        };
        container = container.child(empty_or_err);
    } else {
        match props.view_mode {
            ViewMode::Details => {
                container = container.child(render_details_header(
                    props.sort_column,
                    props.sort_direction,
                    props.theme,
                    props.locale,
                    &cb,
                ));
                container = container.child(render_uniform_rows(
                    state,
                    props,
                    &selected_set,
                    DETAILS_ROW_HEIGHT,
                    false,
                    &cb,
                ));
            }
            ViewMode::List => {
                container = container.child(render_uniform_rows(
                    state,
                    props,
                    &selected_set,
                    LIST_ROW_HEIGHT,
                    true,
                    &cb,
                ));
            }
            ViewMode::LargeIcons => {
                container = container.child(render_uniform_grid(state, props, &selected_set, &cb));
            }
        }
    }

    container.into_any_element()
}

fn render_details_header(
    sort_col: SortColumn,
    sort_dir: SortDirection,
    theme: FluentTheme,
    locale: Locale,
    cb: &Rc<FileListCallbacks>,
) -> gpui_kit::Div {
    let arrow = match sort_dir {
        SortDirection::Ascending => " ▲",
        SortDirection::Descending => " ▼",
    };
    let header_cell = |col: SortColumn, key: TextKey, width: Option<f32>, align_right: bool| {
        let label = if sort_col == col {
            format!("{}{}", tr(locale, key), arrow)
        } else {
            tr(locale, key).to_owned()
        };
        let cb_col = Rc::clone(cb);
        let mut cell = div()
            .id(("col-hdr", col as usize))
            .h_full()
            .px(px(8.0))
            .flex()
            .items_center()
            .cursor_pointer()
            .text_xs()
            .font_semibold()
            .text_color(rgb(theme.text_muted))
            .hover(|s| s.text_color(rgb(theme.text_primary)))
            .on_click(move |_, window, cx| {
                (cb_col.on_sort_column)(col, window, cx);
            });
        if let Some(w) = width {
            cell = cell.w(px(w)).flex_shrink_0();
        } else {
            cell = cell.flex_1().min_w(px(160.0));
        }
        if align_right {
            cell = cell.justify_end();
        }
        cell.child(label)
    };

    div()
        .h(px(28.0))
        .w_full()
        .px(px(8.0))
        .flex()
        .flex_row()
        .items_center()
        .border_b_1()
        .border_color(rgb(theme.border))
        .bg(theme.bg_chrome())
        .child(header_cell(
            SortColumn::Name,
            TextKey::ColumnName,
            None,
            false,
        ))
        .child(header_cell(
            SortColumn::Modified,
            TextKey::ColumnModified,
            Some(150.0),
            false,
        ))
        .child(header_cell(
            SortColumn::Kind,
            TextKey::ColumnKind,
            Some(110.0),
            false,
        ))
        .child(header_cell(
            SortColumn::Size,
            TextKey::ColumnSize,
            Some(96.0),
            true,
        ))
}

fn render_uniform_rows(
    state: &FileListState,
    props: &FileListRenderProps<'_>,
    selected_set: &HashSet<usize>,
    row_height: f32,
    compact_list: bool,
    cb: &Rc<FileListCallbacks>,
) -> AnyElement {
    let entries = Arc::clone(props.entries);
    let interner = Arc::clone(props.interner);
    let location = props.location.clone();
    let theme = props.theme;
    let locale = props.locale;
    let renaming_index = state.renaming_index;
    let rename_input = state.rename_input.clone();
    let rename_error = state.rename_error;
    let selected_set = selected_set.clone();
    let pending_drag = Rc::clone(&state.pending_drag);
    let cb = Rc::clone(cb);

    let render_icons = Rc::clone(&state.caches.render_icons);
    let render_path_icons = Rc::clone(&state.caches.render_path_icons);

    uniform_list(
        "file-list-rows",
        entries.len(),
        move |range, _window, cx| {
            let mut items = Vec::with_capacity(range.len());
            for idx in range {
                let Some(entry) = entries.get(idx) else {
                    continue;
                };
                let is_selected = selected_set.contains(&idx);
                let is_renaming = renaming_index == Some(idx);
                let ext_str = interner.resolve(entry.ext_id).map(|s| s.to_string());
                let icon = if !entry.flags.is_dir()
                    && ext_str.as_deref().is_some_and(is_per_file_icon_ext)
                    && let Location::Fs(dir) = &location
                {
                    let full_path = dir.join(entry.name.as_str());
                    let cached = render_path_icons.borrow_mut().get(&full_path).cloned();
                    if cached.is_none() {
                        (cb.on_request_path_icon)(full_path, entry.flags, cx);
                    }
                    cached
                } else {
                    let cached = render_icons
                        .borrow_mut()
                        .get(&(entry.ext_id, entry.flags.is_dir()))
                        .cloned();
                    if cached.is_none() {
                        (cb.on_request_icon)(
                            entry.ext_id,
                            ext_str.clone(),
                            entry.flags.is_dir(),
                            cx,
                        );
                    }
                    cached
                };

                items.push(render_row_item(
                    idx,
                    entry,
                    ext_str.as_deref(),
                    icon,
                    is_selected,
                    is_renaming,
                    &rename_input,
                    rename_error,
                    row_height,
                    compact_list,
                    theme,
                    locale,
                    &pending_drag,
                    &cb,
                ));
            }
            items
        },
    )
    .flex_1()
    .size_full()
    .track_scroll(&state.scroll_handle)
    .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Details/List row rendering with inline rename and metadata columns"
)]
fn render_row_item(
    idx: usize,
    entry: &FileEntry,
    ext: Option<&str>,
    icon: Option<Arc<RenderImage>>,
    is_selected: bool,
    is_renaming: bool,
    rename_input: &Entity<InputState>,
    rename_error: Option<TextKey>,
    row_height: f32,
    compact_list: bool,
    theme: FluentTheme,
    locale: Locale,
    pending_drag: &PendingDragCell,
    cb: &Rc<FileListCallbacks>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let cb_left = Rc::clone(cb);
    let cb_right = Rc::clone(cb);
    let pending_drag = Rc::clone(pending_drag);

    let icon_el = if let Some(render_img) = icon {
        img(ImageSource::Render(render_img))
            .w(px(16.0))
            .h(px(16.0))
            .flex_shrink_0()
            .into_any_element()
    } else if entry.flags.is_dir() {
        render_icon(AppIcon::Folder, 15.0, palette::FOLDER).into_any_element()
    } else {
        render_icon(AppIcon::File, 15.0, theme.text_muted).into_any_element()
    };

    let name_el = if is_renaming {
        let mut edit_box = div()
            .flex_1()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .w(px(260.0))
                    .child(Input::new(rename_input).cleanable(false)),
            );
        if let Some(err_key) = rename_error {
            edit_box = edit_box.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x00E8_5D5D))
                    .child(tr(locale, err_key)),
            );
        }
        edit_box.into_any_element()
    } else {
        div()
            .flex_1()
            .min_w(px(140.0))
            .truncate()
            .text_xs()
            .text_color(rgb(if entry.flags.contains(EntryFlags::HIDDEN) {
                theme.text_muted
            } else {
                theme.text_primary
            }))
            .child(entry.name.to_string())
            .into_any_element()
    };

    let mut row = div()
        .id(("file-row", idx))
        .h(px(row_height))
        .w_full()
        .px(px(14.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .bg(if is_selected {
            theme.selection_bg()
        } else {
            theme.bg_canvas()
        })
        .hover(|s| {
            if is_selected {
                s
            } else {
                s.bg(theme.hover_bg())
            }
        });
    if is_selected {
        row = row.border_1().border_color(theme.selection_border());
    }

    if !is_renaming {
        row = row
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, window, cx| {
                    if event.click_count >= 2 {
                        pending_drag.set(None);
                        (cb_left.on_open_index)(idx, window, cx);
                    } else {
                        pending_drag.set(Some((idx, event.position)));
                        (cb_left.on_select)(
                            idx,
                            event.modifiers.control,
                            event.modifiers.shift,
                            window,
                            cx,
                        );
                    }
                },
            )
            .on_mouse_down(
                MouseButton::Right,
                move |event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    (cb_right.on_open_context_menu)(
                        Some(idx),
                        event.position,
                        event.modifiers.shift,
                        window,
                        cx,
                    );
                },
            );
    }

    row = row.child(icon_el).child(name_el);
    if entry.flags.is_cloud_placeholder() {
        row = row.child(render_icon(AppIcon::Cloud, 13.0, palette::THIS_PC));
    }

    if !compact_list {
        let modified_text = format_modified_ns(entry.modified_ns);
        let kind_text = if entry.flags.is_dir() {
            tr(locale, TextKey::KindFolder).to_owned()
        } else if let Some(ext_val) = ext {
            format!(
                "{} {}",
                ext_val.to_ascii_uppercase(),
                tr(locale, TextKey::KindFile)
            )
        } else {
            tr(locale, TextKey::KindFile).to_owned()
        };
        let size_text = if entry.flags.is_dir() {
            String::new()
        } else {
            format_bytes(entry.size, locale).to_string()
        };

        row = row
            .child(
                div()
                    .w(px(150.0))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(modified_text),
            )
            .child(
                div()
                    .w(px(110.0))
                    .flex_shrink_0()
                    .truncate()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(kind_text),
            )
            .child(
                div()
                    .w(px(96.0))
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(size_text),
            );
    }

    row
}

fn relative_parent_display(path: &Path, search_root: Option<&Path>) -> String {
    let Some(parent) = path.parent() else {
        return String::new();
    };
    if let Some(root) = search_root
        && let Ok(rel) = parent.strip_prefix(root)
    {
        let s = rel.to_string_lossy();
        return if s.is_empty() {
            ".".to_owned()
        } else {
            s.into_owned()
        };
    }
    parent.to_string_lossy().into_owned()
}

fn render_search_header(theme: FluentTheme, locale: Locale) -> gpui_kit::Div {
    let header_cell = |key: TextKey, width: Option<f32>, align_right: bool| {
        let mut cell = div()
            .h_full()
            .px(px(8.0))
            .flex()
            .items_center()
            .text_xs()
            .font_semibold()
            .text_color(rgb(theme.text_muted));
        if let Some(w) = width {
            cell = cell.w(px(w)).flex_shrink_0();
        } else {
            cell = cell.flex_1().min_w(px(140.0));
        }
        if align_right {
            cell = cell.justify_end();
        }
        cell.child(tr(locale, key))
    };

    div()
        .h(px(28.0))
        .w_full()
        .px(px(8.0))
        .flex()
        .flex_row()
        .items_center()
        .border_b_1()
        .border_color(rgb(theme.border))
        .bg(theme.bg_chrome())
        .child(header_cell(TextKey::ColumnName, None, false))
        .child(header_cell(TextKey::ColumnLocation, Some(220.0), false))
        .child(header_cell(TextKey::ColumnModified, Some(150.0), false))
        .child(header_cell(TextKey::ColumnSize, Some(96.0), true))
}

fn render_search_rows(
    state: &FileListState,
    props: &FileListRenderProps<'_>,
    selected_set: &HashSet<usize>,
    cb: &Rc<FileListCallbacks>,
) -> AnyElement {
    let hits = Arc::clone(props.search_hits);
    let interner = Arc::clone(props.interner);
    let search_root = props.search_root.map(Path::to_path_buf);
    let theme = props.theme;
    let locale = props.locale;
    let selected_set = selected_set.clone();
    let cb = Rc::clone(cb);
    let render_icons = Rc::clone(&state.caches.render_icons);
    let render_path_icons = Rc::clone(&state.caches.render_path_icons);

    uniform_list(
        "search-results-rows",
        hits.len(),
        move |range, _window, cx| {
            let mut items = Vec::with_capacity(range.len());
            for idx in range {
                let Some(hit) = hits.get(idx) else {
                    continue;
                };
                let ext_opt = hit.path.extension().and_then(|e| e.to_str());
                let icon = if !hit.flags.is_dir() && ext_opt.is_some_and(is_per_file_icon_ext) {
                    let cached = render_path_icons.borrow_mut().get(&hit.path).cloned();
                    if cached.is_none() {
                        (cb.on_request_path_icon)(hit.path.clone(), hit.flags, cx);
                    }
                    cached
                } else {
                    let ext_id = if hit.flags.is_dir() {
                        ExtId::NONE
                    } else {
                        ext_opt.map_or(ExtId::NONE, |e| interner.intern(e))
                    };
                    let cached = render_icons
                        .borrow_mut()
                        .get(&(ext_id, hit.flags.is_dir()))
                        .cloned();
                    if cached.is_none() {
                        (cb.on_request_icon)(
                            ext_id,
                            ext_opt.map(str::to_owned),
                            hit.flags.is_dir(),
                            cx,
                        );
                    }
                    cached
                };
                items.push(render_search_hit_row(
                    idx,
                    hit,
                    icon,
                    search_root.as_deref(),
                    selected_set.contains(&idx),
                    theme,
                    locale,
                    &cb,
                ));
            }
            items
        },
    )
    .flex_1()
    .size_full()
    .track_scroll(&state.scroll_handle)
    .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Search result row renders real shell icon, relative parent path, and metadata"
)]
fn render_search_hit_row(
    idx: usize,
    hit: &SearchHit,
    icon: Option<Arc<RenderImage>>,
    search_root: Option<&Path>,
    is_selected: bool,
    theme: FluentTheme,
    locale: Locale,
    cb: &Rc<FileListCallbacks>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let parent_rel = relative_parent_display(&hit.path, search_root);
    let modified_text = format_modified_ns(hit.modified_ns);
    let size_text = if hit.flags.is_dir() {
        String::new()
    } else {
        format_bytes(hit.size, locale).to_string()
    };
    let cb_left = Rc::clone(cb);
    let cb_right = Rc::clone(cb);

    let icon_el = if let Some(render_img) = icon {
        img(ImageSource::Render(render_img))
            .w(px(16.0))
            .h(px(16.0))
            .flex_shrink_0()
            .into_any_element()
    } else if hit.flags.is_dir() {
        render_icon(AppIcon::Folder, 15.0, palette::FOLDER).into_any_element()
    } else {
        render_icon(AppIcon::File, 15.0, theme.text_muted).into_any_element()
    };

    div()
        .id(("search-hit-row", idx))
        .h(px(DETAILS_ROW_HEIGHT))
        .w_full()
        .px(px(12.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .cursor_pointer()
        .bg(if is_selected {
            theme.selection_bg()
        } else {
            theme.surface_translucent()
        })
        .hover(|s| {
            if is_selected {
                s
            } else {
                s.bg(theme.hover_bg())
            }
        })
        .on_mouse_down(
            MouseButton::Left,
            move |event: &MouseDownEvent, window, cx| {
                if event.click_count >= 2 {
                    (cb_left.on_open_index)(idx, window, cx);
                } else {
                    (cb_left.on_select)(
                        idx,
                        event.modifiers.control,
                        event.modifiers.shift,
                        window,
                        cx,
                    );
                }
            },
        )
        .on_mouse_down(
            MouseButton::Right,
            move |event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                (cb_right.on_open_context_menu)(
                    Some(idx),
                    event.position,
                    event.modifiers.shift,
                    window,
                    cx,
                );
            },
        )
        .child(icon_el)
        .child(
            div()
                .flex_1()
                .min_w(px(140.0))
                .truncate()
                .text_xs()
                .text_color(rgb(if hit.flags.contains(EntryFlags::HIDDEN) {
                    theme.text_muted
                } else {
                    theme.text_primary
                }))
                .child(hit.name.to_string()),
        )
        .child(search_meta_cell(parent_rel, 220.0, false, theme))
        .child(search_meta_cell(modified_text, 150.0, false, theme))
        .child(search_meta_cell(size_text, 96.0, true, theme))
}

fn search_meta_cell(
    text: String,
    width: f32,
    align_right: bool,
    theme: FluentTheme,
) -> gpui_kit::Div {
    let mut cell = div()
        .w(px(width))
        .flex_shrink_0()
        .truncate()
        .text_xs()
        .text_color(rgb(theme.text_muted));
    if align_right {
        cell = cell.flex().justify_end();
    }
    cell.child(text)
}

fn render_uniform_grid(
    state: &FileListState,
    props: &FileListRenderProps<'_>,
    selected_set: &HashSet<usize>,
    cb: &Rc<FileListCallbacks>,
) -> AnyElement {
    let entries = Arc::clone(props.entries);
    let interner = Arc::clone(props.interner);
    let location = props.location.clone();
    let theme = props.theme;
    let locale = props.locale;
    let renaming_index = state.renaming_index;
    let rename_input = state.rename_input.clone();
    let rename_error = state.rename_error;
    let selected_set = selected_set.clone();
    let pending_drag = Rc::clone(&state.pending_drag);
    let cb = Rc::clone(cb);
    let row_count = entries.len().div_ceil(LARGE_ICON_COLUMNS);

    let render_icons = Rc::clone(&state.caches.render_icons);
    let render_path_icons = Rc::clone(&state.caches.render_path_icons);
    let render_thumbs = Rc::clone(&state.caches.render_thumbs);

    uniform_list("file-list-grid", row_count, move |range, _window, cx| {
        let mut grid_rows = Vec::with_capacity(range.len());
        for grid_row in range {
            let start = grid_row * LARGE_ICON_COLUMNS;
            let end = (start + LARGE_ICON_COLUMNS).min(entries.len());
            let mut row_div = div()
                .h(px(LARGE_ICON_ROW_HEIGHT))
                .w_full()
                .px(px(12.0))
                .py(px(6.0))
                .flex()
                .flex_row()
                .gap(px(12.0));

            for idx in start..end {
                let Some(entry) = entries.get(idx) else {
                    continue;
                };
                let is_selected = selected_set.contains(&idx);
                let is_renaming = renaming_index == Some(idx);
                let ext_str = interner.resolve(entry.ext_id).map(|s| s.to_string());
                let uses_path_icon = matches!(&location, Location::Fs(_))
                    && !entry.flags.is_dir()
                    && ext_str.as_deref().is_some_and(is_per_file_icon_ext);

                let mut visual = None;
                if !entry.flags.is_dir()
                    && let Location::Fs(dir) = &location
                {
                    let full_path = dir.join(entry.name.as_str());
                    if uses_path_icon {
                        if let Some(icon) = render_path_icons.borrow_mut().get(&full_path) {
                            visual = Some(Arc::clone(icon));
                        } else {
                            (cb.on_request_path_icon)(full_path, entry.flags, cx);
                        }
                    } else if let Some(thumb) = render_thumbs
                        .borrow_mut()
                        .get(&(full_path.clone(), THUMBNAIL_EDGE_PX))
                    {
                        visual = Some(Arc::clone(thumb));
                    } else {
                        (cb.on_request_thumbnail)(full_path, entry.flags, cx);
                    }
                }
                if visual.is_none() && !uses_path_icon {
                    visual = render_icons
                        .borrow_mut()
                        .get(&(entry.ext_id, entry.flags.is_dir()))
                        .cloned();
                    if visual.is_none() {
                        (cb.on_request_icon)(entry.ext_id, ext_str, entry.flags.is_dir(), cx);
                    }
                }

                row_div = row_div.child(render_grid_tile(
                    idx,
                    entry,
                    visual,
                    is_selected,
                    is_renaming,
                    &rename_input,
                    rename_error,
                    theme,
                    locale,
                    &pending_drag,
                    &cb,
                ));
            }
            grid_rows.push(row_div);
        }
        grid_rows
    })
    .flex_1()
    .size_full()
    .track_scroll(&state.scroll_handle)
    .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Grid tile rendering takes item metadata, inline rename state, and callbacks"
)]
fn render_grid_tile(
    idx: usize,
    entry: &FileEntry,
    visual: Option<Arc<RenderImage>>,
    is_selected: bool,
    is_renaming: bool,
    rename_input: &Entity<InputState>,
    rename_error: Option<TextKey>,
    theme: FluentTheme,
    locale: Locale,
    pending_drag: &PendingDragCell,
    cb: &Rc<FileListCallbacks>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let cb_left = Rc::clone(cb);
    let cb_right = Rc::clone(cb);
    let pending_drag = Rc::clone(pending_drag);

    let preview_el = if let Some(render_img) = visual {
        img(ImageSource::Render(render_img))
            .w(px(64.0))
            .h(px(64.0))
            .rounded(px(6.0))
            .into_any_element()
    } else if entry.flags.is_dir() {
        render_tinted_badge(AppIcon::Folder, 60.0, 28.0, palette::FOLDER, theme.dwm_dark)
            .into_any_element()
    } else {
        render_tinted_badge(AppIcon::File, 60.0, 26.0, theme.accent, theme.dwm_dark)
            .into_any_element()
    };

    let label_el = if is_renaming {
        let mut edit_box = div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(Input::new(rename_input).cleanable(false));
        if let Some(err_key) = rename_error {
            edit_box = edit_box.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x00E8_5D5D))
                    .truncate()
                    .child(tr(locale, err_key)),
            );
        }
        edit_box.into_any_element()
    } else {
        div()
            .w_full()
            .truncate()
            .text_center()
            .text_xs()
            .text_color(rgb(theme.text_primary))
            .child(entry.name.to_string())
            .into_any_element()
    };

    let mut tile = div()
        .id(("file-tile", idx))
        .w(px(118.0))
        .h(px(114.0))
        .p(px(8.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_start()
        .gap(px(6.0))
        .rounded(px(10.0))
        .cursor_pointer()
        .bg(if is_selected {
            theme.selection_bg()
        } else {
            theme.bg_canvas()
        })
        .hover(|s| {
            if is_selected {
                s
            } else {
                s.bg(theme.hover_bg())
            }
        });
    if is_selected {
        tile = tile.border_1().border_color(theme.selection_border());
    }

    if !is_renaming {
        tile = tile
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, window, cx| {
                    if event.click_count >= 2 {
                        pending_drag.set(None);
                        (cb_left.on_open_index)(idx, window, cx);
                    } else {
                        pending_drag.set(Some((idx, event.position)));
                        (cb_left.on_select)(
                            idx,
                            event.modifiers.control,
                            event.modifiers.shift,
                            window,
                            cx,
                        );
                    }
                },
            )
            .on_mouse_down(
                MouseButton::Right,
                move |event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    (cb_right.on_open_context_menu)(
                        Some(idx),
                        event.position,
                        event.modifiers.shift,
                        window,
                        cx,
                    );
                },
            );
    }

    tile.child(preview_el).child(label_el)
}

/// Renders the floating GPUI context menu overlay when [`FileListState::context_menu`] is open.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::fn_params_excessive_bools,
    reason = "GPUI context menu overlay builder"
)]
pub fn render_context_menu_overlay(
    menu: &ContextMenuState,
    has_selection: bool,
    has_clipboard: bool,
    has_vscode: bool,
    search_active: bool,
    pin_state: Option<bool>,
    theme: FluentTheme,
    locale: Locale,
    on_action: impl Fn(ContextMenuAction, &mut Window, &mut App) + 'static,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let on_dismiss = Rc::new(on_dismiss);
    let on_dismiss_bg = Rc::clone(&on_dismiss);

    let item = |id: &'static str,
                icon: AppIcon,
                icon_color: u32,
                key: TextKey,
                action: ContextMenuAction,
                enabled: bool,
                danger: bool| {
        let on_act = Rc::clone(&on_action);
        let fg = if !enabled {
            theme.text_muted
        } else if danger {
            theme.danger
        } else {
            theme.text_primary
        };
        let ic = if enabled { icon_color } else { theme.border };
        let mut row = div()
            .id(id)
            .w_full()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(9.0))
            .text_xs()
            .text_color(rgb(fg))
            .child(render_icon(icon, 14.0, ic))
            .child(tr(locale, key));

        if enabled {
            row = row
                .cursor_pointer()
                .hover(move |s| {
                    if danger {
                        s.bg(theme.danger_hover_bg())
                    } else {
                        s.bg(theme.hover_bg())
                    }
                })
                .on_click(move |_, window, cx| {
                    on_act(action, window, cx);
                });
        }
        row
    };

    let mut panel = div()
        .id("context-menu-panel")
        .absolute()
        .left(menu.position.x)
        .top(menu.position.y)
        .w(px(244.0))
        .p(px(5.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .rounded(px(10.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .shadow_lg()
        .child(item(
            "ctx-open",
            AppIcon::FolderOpen,
            palette::FOLDER,
            TextKey::Open,
            ContextMenuAction::Open,
            has_selection,
            false,
        ));
    if search_active && menu.target_index.is_some() {
        panel = panel.child(item(
            "ctx-open-location",
            AppIcon::ExternalLink,
            theme.accent,
            TextKey::OpenFileLocation,
            ContextMenuAction::OpenFileLocation,
            has_selection,
            false,
        ));
    }
    panel = panel
        .child(item(
            "ctx-cut",
            AppIcon::Scissors,
            theme.text_secondary,
            TextKey::Cut,
            ContextMenuAction::Cut,
            has_selection,
            false,
        ))
        .child(item(
            "ctx-copy",
            AppIcon::Copy,
            theme.text_secondary,
            TextKey::Copy,
            ContextMenuAction::Copy,
            has_selection,
            false,
        ))
        .child(item(
            "ctx-paste",
            AppIcon::Clipboard,
            theme.text_secondary,
            TextKey::Paste,
            ContextMenuAction::Paste,
            has_clipboard,
            false,
        ))
        .child(item(
            "ctx-rename",
            AppIcon::Pencil,
            theme.text_secondary,
            TextKey::Rename,
            ContextMenuAction::Rename,
            has_selection && !search_active,
            false,
        ))
        .child(item(
            "ctx-delete",
            AppIcon::Trash,
            theme.danger,
            TextKey::Delete,
            ContextMenuAction::Delete,
            has_selection,
            true,
        ))
        .child(
            div()
                .h(px(1.0))
                .w_full()
                .my(px(3.0))
                .bg(rgb(theme.border_subtle)),
        )
        .child(item(
            "ctx-term",
            AppIcon::Terminal,
            theme.text_secondary,
            TextKey::OpenInTerminal,
            ContextMenuAction::OpenInTerminal,
            true,
            false,
        ));

    if has_vscode {
        panel = panel.child(item(
            "ctx-vscode",
            AppIcon::Code,
            palette::THIS_PC,
            TextKey::OpenInVsCode,
            ContextMenuAction::OpenInVsCode,
            true,
            false,
        ));
    }

    if let Some(is_pinned) = pin_state {
        let (key, color) = if is_pinned {
            (TextKey::UnpinFromQuickAccess, theme.accent)
        } else {
            (TextKey::PinToQuickAccess, palette::FOLDER)
        };
        panel = panel.child(item(
            "ctx-pin-toggle",
            AppIcon::Pin,
            color,
            key,
            ContextMenuAction::PinToggle,
            true,
            false,
        ));
    }

    panel = panel
        .child(item(
            "ctx-ai",
            AppIcon::Sparkles,
            palette::AI,
            TextKey::AiOrganizeWithAi,
            ContextMenuAction::AiOrganize,
            true,
            false,
        ))
        .child(
            div()
                .h(px(1.0))
                .w_full()
                .my(px(3.0))
                .bg(rgb(theme.border_subtle)),
        )
        .child(item(
            "ctx-props",
            AppIcon::Info,
            theme.text_secondary,
            TextKey::Properties,
            ContextMenuAction::Properties,
            has_selection,
            false,
        ))
        .child(item(
            "ctx-win-menu",
            AppIcon::Layers,
            theme.text_secondary,
            TextKey::WindowsShellMenu,
            ContextMenuAction::WindowsShellMenu,
            has_selection,
            false,
        ));

    deferred(
        div()
            .id("context-menu-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                on_dismiss_bg(window, cx);
            })
            .on_mouse_down(MouseButton::Right, move |_, window, cx| {
                on_dismiss(window, cx);
            })
            .child(panel),
    )
    .into_any_element()
}

fn format_modified_ns(ns: i64) -> String {
    if ns <= 0 {
        return String::new();
    }
    let secs = ns / 1_000_000_000;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (
        year,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    mod rename {
        use super::super::{filename_stem_selection_range, validate_windows_filename};

        #[test]
        fn rejects_invalid_win32_chars_and_reserved_device_names() {
            for invalid in ["a:b.txt", "CON.txt", "nul", "file.", "   "] {
                assert!(
                    validate_windows_filename(invalid).is_err(),
                    "expected `{invalid}` to be rejected"
                );
            }
        }

        #[test]
        fn selects_stem_before_last_dot_for_files_and_full_name_for_dirs() {
            assert_eq!(
                filename_stem_selection_range("archive.tar.gz", false),
                0..11
            );
            assert_eq!(filename_stem_selection_range(".gitignore", false), 0..10);
            assert_eq!(filename_stem_selection_range("v1.0", true), 0..4);
        }
    }

    mod shell_menu {
        use std::path::PathBuf;
        use std::process::Command;

        use super::super::{ShellMenuRequestPayload, run_shell_menu_command};

        #[test]
        fn handles_helper_nonzero_exit_without_panicking() {
            let mut cmd = Command::new("cmd");
            cmd.args(["/C", "exit", "1"]);
            let payload = ShellMenuRequestPayload {
                owner_hwnd: 0,
                screen_x: 100,
                screen_y: 200,
                paths: vec![PathBuf::from(r"C:\test.txt")],
            };

            let result = run_shell_menu_command(&mut cmd, &payload);
            assert!(
                result.is_err(),
                "non-zero helper exit code must return a non-fatal error"
            );
        }
    }
}
