//! Virtualized file list views (`Details`, `List`, `LargeIcons`), inline `F2` rename,
//! context menus, and keyboard/mouse file operations.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use compact_str::CompactString;

use explorer_core::{
    Locale, ShortcutAction, SortColumn, SortDirection, TextKey, ViewMode, format_bytes, tr,
};
use explorer_fs::{
    EntryFlags, ExtId, ExtInterner, FileEntry, IconCache, Location, RgbaImage, ThumbnailCache,
    is_per_file_icon_ext,
};
use explorer_search::{SearchHit, fold_search_text};
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, FocusHandle, ImageSource, InteractiveElement,
    IntoElement, KeyBinding, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit,
    ParentElement, Pixels, Point, Render, RenderImage, ScrollEvent, SharedString, Size,
    StatefulInteractiveElement, Styled, StyledImage, UniformListScrollHandle, Window, actions,
    deferred, div, img, px, rgb, rgba, uniform_list,
};
use image::{Frame, ImageBuffer, Rgba};
use lru::LruCache;
use serde::Serialize;

use crate::icons::{AppIcon, palette, render_icon, render_tinted_badge};
use crate::theme::FluentTheme;

const DETAILS_ROW_HEIGHT: f32 = 28.0;
const LIST_ROW_HEIGHT: f32 = 26.0;
const LARGE_ICON_GAP: f32 = 12.0;
const THUMBNAIL_EDGE_PX: u32 = 160;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const RENDER_ICON_CACHE_CAP: NonZeroUsize = NonZeroUsize::MIN.saturating_add(255);
const RENDER_PATH_ICON_CACHE_CAP: NonZeroUsize = NonZeroUsize::MIN.saturating_add(255);
const RENDER_THUMB_CACHE_CAP: NonZeroUsize = NonZeroUsize::MIN.saturating_add(255);

/// Default zoom step for Details mode (`100%`).
pub const ZOOM_STEP_DETAILS: u8 = 1;
/// Default zoom step for Large Icons mode (`132px` tiles).
pub const ZOOM_STEP_LARGE_ICONS: u8 = 5;
/// Maximum smooth zoom step (`Extra Large Icons`).
pub const ZOOM_STEP_MAX: u8 = 12;

/// Resolved layout metrics for a given Ctrl+Wheel zoom step (`0..=12`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZoomMetrics {
    pub view_mode: ViewMode,
    pub tile_width: f32,
    pub tile_height: f32,
    pub row_height: f32,
    pub preview_width: f32,
    pub preview_height: f32,
    pub icon_px: f32,
    pub zoom_pct: u16,
}

/// Maps a zoom step (`0..=12`) to its target [`ViewMode`] and proportional tile/row dimensions.
#[must_use]
pub fn zoom_step_metrics(step: u8) -> ZoomMetrics {
    let clamped = step.min(ZOOM_STEP_MAX);
    match clamped {
        0 => ZoomMetrics {
            view_mode: ViewMode::List,
            tile_width: 100.0,
            tile_height: LIST_ROW_HEIGHT,
            row_height: LIST_ROW_HEIGHT,
            preview_width: 16.0,
            preview_height: 16.0,
            icon_px: 16.0,
            zoom_pct: 85,
        },
        1 => ZoomMetrics {
            view_mode: ViewMode::Details,
            tile_width: 100.0,
            tile_height: DETAILS_ROW_HEIGHT,
            row_height: DETAILS_ROW_HEIGHT,
            preview_width: 16.0,
            preview_height: 16.0,
            icon_px: 16.0,
            zoom_pct: 100,
        },
        s => {
            let offset = f32::from(s - 2);
            let tile_width = 84.0 + offset * 16.0;
            let tile_height = (tile_width * 1.05).round();
            let row_height = tile_height + 14.0;
            let preview_width = (tile_width - 18.0).max(56.0);
            let preview_height = (tile_height - 48.0).max(46.0);
            let icon_px = (preview_height * 0.78).clamp(36.0, 136.0);
            let zoom_pct = 100_u16.saturating_add(u16::from(s - 1).saturating_mul(15));
            ZoomMetrics {
                view_mode: ViewMode::LargeIcons,
                tile_width,
                tile_height,
                row_height,
                preview_width,
                preview_height,
                icon_px,
                zoom_pct,
            }
        }
    }
}

/// Maps a [`ViewMode`] to its default zoom step.
#[must_use]
pub const fn default_zoom_step_for_view(mode: ViewMode) -> u8 {
    match mode {
        ViewMode::List => 0,
        ViewMode::Details => ZOOM_STEP_DETAILS,
        ViewMode::LargeIcons => ZOOM_STEP_LARGE_ICONS,
    }
}

/// In-app GPUI drag payload carried while dragging files or folders onto sidebar folders,
/// subfolders, or split panes.
#[derive(Clone)]
pub struct DraggedEntries {
    pub paths: Vec<PathBuf>,
    pub archive_source: Option<(PathBuf, Vec<String>)>,
    pub source_pane: usize,
    pub label: SharedString,
    pub theme: FluentTheme,
    pub locale: Locale,
}

/// Floating Fluent 2 ghost badge rendered beside the pointer during an in-app file/folder drag.
struct DraggedEntriesView(DraggedEntries, Point<Pixels>);

impl Render for DraggedEntriesView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let d = &self.0;
        let offset = self.1;
        let is_copy = d.archive_source.is_some() || window.modifiers().control;
        let action_badge = if is_copy {
            tr(d.locale, TextKey::TransferCopying)
        } else {
            tr(d.locale, TextKey::TransferMoving)
        };
        let item_count = d
            .archive_source
            .as_ref()
            .map_or(d.paths.len(), |(_, items)| items.len());
        let count_text = if item_count > 1 {
            format!("{} ({item_count})", d.label)
        } else {
            d.label.to_string()
        };
        // GPUI positions the drag view at `mouse_position - cursor_offset`; adding `offset` back
        // via non-interactive padding anchors the badge right next to the cursor tip even on wide rows.
        div().pl(offset.x + px(14.0)).pt(offset.y + px(12.0)).child(
            div()
                .px(px(12.0))
                .py(px(7.0))
                .max_w(px(260.0))
                .rounded(px(8.0))
                .bg(rgb(d.theme.surface))
                .border_1()
                .border_color(rgb(d.theme.accent))
                .shadow_lg()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(render_icon(AppIcon::Folder, 14.0, palette::FOLDER))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_xs()
                        .font_medium()
                        .text_color(rgb(d.theme.text_primary))
                        .child(count_text),
                )
                .child(
                    div()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(d.theme.selection_bg())
                        .text_xs()
                        .font_semibold()
                        .text_color(rgb(d.theme.accent))
                        .child(action_badge),
                ),
        )
    }
}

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

/// Registers keyboard shortcuts scoped to the `"FileList"` key context, honoring user overrides.
pub fn register_file_list_keybindings(cx: &mut App, shortcuts: &BTreeMap<String, String>) {
    use crate::titlebar::dynamic_keybinding;
    let bindings = [
        KeyBinding::new("ctrl-a", SelectAll, Some("FileList")),
        dynamic_keybinding(
            ShortcutAction::Rename,
            shortcuts,
            RenameSelected,
            Some("FileList"),
            cx,
        ),
        dynamic_keybinding(
            ShortcutAction::NewFolder,
            shortcuts,
            NewFolder,
            Some("FileList"),
            cx,
        ),
        KeyBinding::new("ctrl-z", UndoFileOp, Some("FileList")),
        KeyBinding::new("ctrl-c", CopySelected, Some("FileList")),
        KeyBinding::new("ctrl-x", CutSelected, Some("FileList")),
        KeyBinding::new("ctrl-v", PasteClipboard, Some("FileList")),
        dynamic_keybinding(
            ShortcutAction::Delete,
            shortcuts,
            DeleteSelected,
            Some("FileList"),
            cx,
        ),
        dynamic_keybinding(
            ShortcutAction::DeletePermanent,
            shortcuts,
            DeletePermanentSelected,
            Some("FileList"),
            cx,
        ),
        dynamic_keybinding(
            ShortcutAction::Properties,
            shortcuts,
            OpenProperties,
            Some("FileList"),
            cx,
        ),
        KeyBinding::new("enter", OpenSelected, Some("FileList")),
        KeyBinding::new("escape", CancelInlineEdit, Some("FileList")),
        KeyBinding::new("escape", CancelInlineEdit, Some("ExplorerWindow")),
    ];
    cx.bind_keys(bindings);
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
    /// Whether the classic Windows Shell menu should render in Windows Dark Mode.
    pub dark_mode: bool,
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
        .creation_flags(CREATE_NO_WINDOW)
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

/// Opens `dir` in Windows Terminal (`wt.exe`), falling back to a new PowerShell or `cmd.exe`
/// console window (`CREATE_NEW_CONSOLE`) so it always launches reliably from a GUI subsystem app.
pub fn open_in_terminal(dir: &Path) {
    let target_dir = if dir.is_dir() {
        dir
    } else {
        dir.parent().unwrap_or(dir)
    };
    let raw = target_dir.to_string_lossy();
    let trimmed = raw.trim_end_matches('\\');
    let wt_arg = if trimmed.len() == 2 && trimmed.ends_with(':') {
        format!("{trimmed}\\.")
    } else {
        trimmed.to_owned()
    };

    if Command::new("wt.exe")
        .arg("-d")
        .arg(&wt_arg)
        .current_dir(target_dir)
        .spawn()
        .is_ok()
    {
        return;
    }

    if Command::new("powershell.exe")
        .arg("-NoExit")
        .current_dir(target_dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .is_ok()
    {
        return;
    }

    if let Err(err) = Command::new("cmd.exe")
        .arg("/K")
        .current_dir(target_dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
    {
        tracing::warn!(?err, path = %target_dir.display(), "failed to launch terminal");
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
type RenderShellIconLru = Rc<RefCell<LruCache<String, Arc<RenderImage>>>>;
type RenderThumbLru = Rc<RefCell<LruCache<(PathBuf, u32), Arc<RenderImage>>>>;

/// Shared icon and thumbnail caches paired with bounded GPU-ready `RenderImage` LRU maps.
pub struct FileListRenderCaches {
    icon_cache: Arc<IconCache>,
    thumbnail_cache: Arc<ThumbnailCache>,
    render_icons: RenderIconLru,
    render_large_icons: RenderIconLru,
    render_path_icons: RenderPathIconLru,
    render_shell_icons: RenderShellIconLru,
    render_thumbs: RenderThumbLru,
    failed_icons: HashSet<(ExtId, bool)>,
    failed_large_icons: HashSet<(ExtId, bool)>,
    failed_path_icons: HashSet<PathBuf>,
    failed_shell_icons: HashSet<String>,
    failed_thumbs: HashSet<(PathBuf, u32)>,
    pending_icons: HashSet<(ExtId, bool)>,
    pending_large_icons: HashSet<(ExtId, bool)>,
    pending_path_icons: HashSet<PathBuf>,
    pending_shell_icons: HashSet<String>,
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
            render_large_icons: Rc::new(RefCell::new(LruCache::new(RENDER_ICON_CACHE_CAP))),
            render_path_icons: Rc::new(RefCell::new(LruCache::new(RENDER_PATH_ICON_CACHE_CAP))),
            render_shell_icons: Rc::new(RefCell::new(LruCache::new(RENDER_PATH_ICON_CACHE_CAP))),
            render_thumbs: Rc::new(RefCell::new(LruCache::new(RENDER_THUMB_CACHE_CAP))),
            failed_icons: HashSet::new(),
            failed_large_icons: HashSet::new(),
            failed_path_icons: HashSet::new(),
            failed_shell_icons: HashSet::new(),
            failed_thumbs: HashSet::new(),
            pending_icons: HashSet::new(),
            pending_large_icons: HashSet::new(),
            pending_path_icons: HashSet::new(),
            pending_shell_icons: HashSet::new(),
            pending_thumbs: HashSet::new(),
        }
    }

    /// Clears negative-cache entries so a manual directory refresh can retry failed loads.
    pub fn clear_failed(&mut self) {
        self.failed_icons.clear();
        self.failed_large_icons.clear();
        self.failed_path_icons.clear();
        self.failed_shell_icons.clear();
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
    OpenInNewTab,
    OpenInSplitPane,
    OpenFileLocation,
    CopyPath,
    ExtractHere,
    Cut,
    Copy,
    Paste,
    Rename,
    Delete,
    DeletePermanent,
    RestoreItem,
    EmptyRecycleBin,
    OpenInTerminal,
    OpenInVsCode,
    PinToggle,
    AiOrganize,
    Properties,
    WindowsShellMenu,
}

/// Timeout after which incremental type-ahead prefix typing resets to a fresh search.
const TYPEAHEAD_TIMEOUT: Duration = Duration::from_millis(900);

/// Incremental keyboard type-ahead jump state (Windows Explorer / Dolphin style).
#[derive(Debug, Default, Clone)]
pub struct TypeAheadState {
    buffer: String,
    last_key_at: Option<Instant>,
    seq: u64,
}

impl TypeAheadState {
    /// Clears any active type-ahead prefix buffer.
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.last_key_at = None;
        self.seq = self.seq.wrapping_add(1);
    }

    /// Returns the currently visible type-ahead query if it has not expired.
    #[must_use]
    pub fn active_query(&self) -> Option<&str> {
        let last = self.last_key_at?;
        if last.elapsed() > TYPEAHEAD_TIMEOUT || self.buffer.is_empty() {
            None
        } else {
            Some(self.buffer.as_str())
        }
    }

    /// Returns the monotonic sequence number used to expire the HUD pill automatically.
    #[must_use]
    pub const fn seq(&self) -> u64 {
        self.seq
    }

    /// Pushes a typed character and resolves the matching entry index across `len` items using
    /// Turkish-safe prefix folding, multi-character incremental narrowing, and single-letter
    /// wrap-around cycling (`s` -> next `s` -> next `s`).
    pub fn push_char<'a>(
        &mut self,
        ch: char,
        now: Instant,
        current: Option<usize>,
        len: usize,
        name_at: impl Fn(usize) -> Option<&'a str>,
    ) -> Option<usize> {
        let expired = self
            .last_key_at
            .is_none_or(|t| now.saturating_duration_since(t) > TYPEAHEAD_TIMEOUT);
        if expired {
            self.buffer.clear();
        }
        self.last_key_at = Some(now);
        self.seq = self.seq.wrapping_add(1);

        if len == 0 {
            self.buffer.push(ch);
            return None;
        }

        let prev = self.buffer.clone();
        self.buffer.push(ch);

        let folded_buf = fold_search_text(&self.buffer);
        let is_single_char = self.buffer.chars().count() == 1;

        if let Some(matched) = find_typeahead_match(
            &name_at,
            len,
            current,
            folded_buf.as_str(),
            is_single_char && current.is_some(),
        ) {
            return Some(matched);
        }

        // Windows Explorer single-letter cycling: if pressing the same letter repeatedly (`s`, `s`)
        // does not match `"ss..."`, keep the buffer at `"s"` and cycle to the next `"s..."` item.
        if !prev.is_empty() {
            let folded_ch = fold_search_text(&ch.to_string());
            let all_same = self
                .buffer
                .chars()
                .all(|c| fold_search_text(&c.to_string()) == folded_ch);
            if all_same {
                self.buffer.clear();
                self.buffer.push(ch);
                return find_typeahead_match(&name_at, len, current, folded_ch.as_str(), true);
            }
        }

        None
    }
}

/// Finds the nearest item index whose Turkish-folded name starts with `folded_prefix`.
///
/// When `cycle_next` is `true` and `current` is `Some(cur)`, searches `(cur + 1)..len` then
/// `0..=cur`. Otherwise searches starting at `current.unwrap_or(0)` wrapping around.
pub fn find_typeahead_match<'a>(
    name_at: &impl Fn(usize) -> Option<&'a str>,
    len: usize,
    current: Option<usize>,
    folded_prefix: &str,
    cycle_next: bool,
) -> Option<usize> {
    if len == 0 || folded_prefix.is_empty() {
        return None;
    }
    let start = match current {
        Some(cur) if cycle_next => (cur + 1) % len,
        Some(cur) if cur < len => cur,
        _ => 0,
    };
    for offset in 0..len {
        let idx = (start + offset) % len;
        if let Some(name) = name_at(idx) {
            let folded_name = fold_search_text(name);
            if folded_name.starts_with(folded_prefix) {
                return Some(idx);
            }
        }
    }
    None
}

/// Callback invoked when clicking empty background space to clear the current selection.
pub type ClearSelectionCallback = Box<dyn Fn(&mut Window, &mut App)>;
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
/// Callback invoked to lazily fetch a native virtual Windows Shell item icon (Network devices, Media Servers, Recycle Bin).
pub type RequestShellIconCallback = Box<dyn Fn(String, &mut App)>;
/// Callback invoked to lazily fetch a thumbnail.
pub type RequestThumbnailCallback = Box<dyn Fn(PathBuf, EntryFlags, &mut App)>;
/// Callback invoked on key-down inside the file list (type-ahead jump & arrow navigation).
pub type KeyDownCallback = Box<dyn Fn(&KeyDownEvent, &mut Window, &mut App)>;
/// Callback invoked when marquee rubber-band selection updates the selected indices live.
pub type MarqueeSelectCallback = Box<dyn Fn(Vec<usize>, &mut Window, &mut App)>;
/// Callback invoked when Ctrl + Mouse Wheel adjusts the zoom step (`+1` zoom in, `-1` zoom out).
pub type ZoomDeltaCallback = Box<dyn Fn(i8, &mut Window, &mut App)>;
/// Callback invoked when dragged entries (filesystem or archive) are dropped onto a folder.
pub type DropIntoFolderCallback = Box<dyn Fn(PathBuf, DraggedEntries, bool, &mut Window, &mut App)>;
/// Callback invoked to open an Access Denied folder as Administrator.
pub type OpenAsAdminCallback = Box<dyn Fn(&mut Window, &mut App)>;

/// Callbacks connecting [`FileListState`] rendering to [`crate::shell::ExplorerWindow`].
#[expect(
    clippy::struct_field_names,
    reason = "Callback fields use standard on_* event naming"
)]
pub struct FileListCallbacks {
    pub on_clear_selection: ClearSelectionCallback,
    pub on_select: SelectEntryCallback,
    pub on_marquee_select: MarqueeSelectCallback,
    pub on_open_index: OpenIndexCallback,
    pub on_open_context_menu: OpenContextMenuCallback,
    pub on_sort_column: SortColumnCallback,
    pub on_request_icon: RequestIconCallback,
    pub on_request_large_icon: RequestIconCallback,
    pub on_request_path_icon: RequestPathIconCallback,
    pub on_request_shell_icon: RequestShellIconCallback,
    pub on_request_thumbnail: RequestThumbnailCallback,
    pub on_drop_into_folder: DropIntoFolderCallback,
    pub on_zoom_delta: ZoomDeltaCallback,
    pub on_key_down: KeyDownCallback,
    pub on_open_as_admin: OpenAsAdminCallback,
}

/// Active rubber-band (marquee) drag selection state in window coordinates.
#[derive(Debug, Clone)]
pub struct MarqueeSelection {
    pub anchor: Point<Pixels>,
    pub current: Point<Pixels>,
    pub active: bool,
    pub additive: bool,
    pub base_selection: Vec<usize>,
}

/// Shared cell tracking an armed left-button drag `(index, origin_position)` before threshold.
pub type PendingDragCell = Rc<Cell<Option<(usize, Point<Pixels>)>>>;
/// Shared cell tracking an active rubber-band marquee drag on empty background space.
pub type MarqueeCell = Rc<RefCell<Option<MarqueeSelection>>>;

/// View-local UI state for one virtualized file list pane (scroll handle, focus, inline rename,
/// context menu, selection anchor, rubber-band marquee, zoom step, type-ahead buffer, and undo stack).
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
    pub deferred_select: Rc<Cell<Option<usize>>>,
    pub marquee: MarqueeCell,
    pub zoom_step: u8,
    pub undo_stack: Vec<UndoAction>,
    pub typeahead: TypeAheadState,
}

impl FileListState {
    /// Initializes a new [`FileListState`] for a pane.
    pub fn new(rename_input: Entity<InputState>, focus_handle: FocusHandle) -> Self {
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
            deferred_select: Rc::new(Cell::new(None)),
            marquee: Rc::new(RefCell::new(None)),
            zoom_step: ZOOM_STEP_DETAILS,
            undo_stack: Vec::new(),
            typeahead: TypeAheadState::default(),
        }
    }
}

impl FileListRenderCaches {
    /// Requests an icon in the background if not already cached, negative-cached, or pending.
    pub fn ensure_icon_requested(
        &mut self,
        ext_id: ExtId,
        ext: Option<String>,
        is_dir: bool,
        cx: &mut Context<crate::shell::ExplorerWindow>,
    ) {
        let key = (ext_id, is_dir);
        if self.render_icons.borrow().contains(&key)
            || self.failed_icons.contains(&key)
            || !self.pending_icons.insert(key)
        {
            return;
        }
        let icon_cache = Arc::clone(&self.icon_cache);
        cx.spawn(async move |weak, cx| {
            let ext_owned = ext.unwrap_or_default();
            let loaded = cx
                .background_executor()
                .spawn(async move { icon_cache.get_or_load_ext(ext_id, &ext_owned, is_dir) })
                .await;
            let _ = weak.update(cx, |win, cx| {
                win.render_caches.pending_icons.remove(&key);
                if let Ok(rgba) = loaded
                    && let Some(render_img) = rgba_to_render_image(&rgba)
                {
                    win.render_caches
                        .render_icons
                        .borrow_mut()
                        .put(key, render_img);
                    cx.notify();
                } else {
                    win.render_caches.failed_icons.insert(key);
                }
            });
        })
        .detach();
    }

    /// Requests a high-resolution icon (`SHIL_JUMBO`) for Large Icons grid view in the background.
    pub fn ensure_large_icon_requested(
        &mut self,
        ext_id: ExtId,
        ext: Option<String>,
        is_dir: bool,
        cx: &mut Context<crate::shell::ExplorerWindow>,
    ) {
        let key = (ext_id, is_dir);
        if self.render_large_icons.borrow().contains(&key)
            || self.failed_large_icons.contains(&key)
            || !self.pending_large_icons.insert(key)
        {
            return;
        }
        let icon_cache = Arc::clone(&self.icon_cache);
        cx.spawn(async move |weak, cx| {
            let ext_owned = ext.unwrap_or_default();
            let loaded = cx
                .background_executor()
                .spawn(async move { icon_cache.get_or_load_ext_large(ext_id, &ext_owned, is_dir) })
                .await;
            let _ = weak.update(cx, |win, cx| {
                win.render_caches.pending_large_icons.remove(&key);
                if let Ok(rgba) = loaded
                    && let Some(render_img) = rgba_to_render_image(&rgba)
                {
                    win.render_caches
                        .render_large_icons
                        .borrow_mut()
                        .put(key, render_img);
                    cx.notify();
                } else {
                    win.render_caches.failed_large_icons.insert(key);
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
        cx: &mut Context<crate::shell::ExplorerWindow>,
    ) {
        if self.render_path_icons.borrow().contains(&path)
            || self.failed_path_icons.contains(&path)
            || !self.pending_path_icons.insert(path.clone())
        {
            return;
        }
        let icon_cache = Arc::clone(&self.icon_cache);
        let key = path.clone();
        cx.spawn(async move |weak, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { icon_cache.get_or_load_path(&path, flags) })
                .await;
            let _ = weak.update(cx, |win, cx| {
                win.render_caches.pending_path_icons.remove(&key);
                if let Ok(rgba) = loaded
                    && let Some(render_img) = rgba_to_render_image(&rgba)
                {
                    win.render_caches
                        .render_path_icons
                        .borrow_mut()
                        .put(key, render_img);
                    cx.notify();
                } else {
                    win.render_caches.failed_path_icons.insert(key);
                }
            });
        })
        .detach();
    }

    /// Requests a native Windows Shell icon for a virtual Shell parsing name (Network devices,
    /// Media Servers, Recycle Bin items) in the background if not already cached or pending.
    pub fn ensure_shell_icon_requested(
        &mut self,
        parsing_name: String,
        cx: &mut Context<crate::shell::ExplorerWindow>,
    ) {
        if parsing_name.is_empty()
            || self.render_shell_icons.borrow().contains(&parsing_name)
            || self.failed_shell_icons.contains(&parsing_name)
            || !self.pending_shell_icons.insert(parsing_name.clone())
        {
            return;
        }
        let icon_cache = Arc::clone(&self.icon_cache);
        let key = parsing_name.clone();
        cx.spawn(async move |weak, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { icon_cache.get_or_load_shell_icon(&parsing_name) })
                .await;
            let _ = weak.update(cx, |win, cx| {
                win.render_caches.pending_shell_icons.remove(&key);
                if let Ok(rgba) = loaded
                    && let Some(render_img) = rgba_to_render_image(&rgba)
                {
                    win.render_caches
                        .render_shell_icons
                        .borrow_mut()
                        .put(key, render_img);
                    cx.notify();
                } else {
                    win.render_caches.failed_shell_icons.insert(key);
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
        cx: &mut Context<crate::shell::ExplorerWindow>,
    ) {
        let key = (path.clone(), THUMBNAIL_EDGE_PX);
        if self.render_thumbs.borrow().contains(&key)
            || self.failed_thumbs.contains(&key)
            || !self.pending_thumbs.insert(key.clone())
        {
            return;
        }
        let thumb_cache = Arc::clone(&self.thumbnail_cache);
        cx.spawn(async move |weak, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move { thumb_cache.get_or_load(&path, flags, THUMBNAIL_EDGE_PX) })
                .await;
            let _ = weak.update(cx, |win, cx| {
                win.render_caches.pending_thumbs.remove(&key);
                if let Ok(Some(rgba)) = loaded
                    && let Some(render_img) = rgba_to_render_image(&rgba)
                {
                    win.render_caches
                        .render_thumbs
                        .borrow_mut()
                        .put(key, render_img);
                    cx.notify();
                } else {
                    win.render_caches.failed_thumbs.insert(key);
                }
            });
        })
        .detach();
    }
}

/// Snapshot of view properties needed to render one virtualized file list pane.
pub struct FileListRenderProps<'a> {
    pub pane_idx: usize,
    pub pane_id: u64,
    pub caches: &'a FileListRenderCaches,
    pub location: &'a Location,
    pub entries: &'a Arc<Vec<FileEntry>>,
    pub shell_parsing_names: &'a Arc<HashMap<CompactString, String>>,
    pub interner: &'a Arc<ExtInterner>,
    pub selection: &'a [usize],
    pub dimmed_paths: &'a Arc<HashSet<PathBuf>>,
    pub view_mode: ViewMode,
    pub zoom_step: u8,
    pub sort_column: SortColumn,
    pub sort_direction: SortDirection,
    pub is_loading: bool,
    pub load_error: Option<&'a str>,
    pub load_error_is_access_denied: bool,
    pub search_active: bool,
    pub search_hits: &'a Arc<Vec<SearchHit>>,
    pub search_root: Option<&'a Path>,
    pub typeahead_query: Option<&'a str>,
    pub viewport_width: Pixels,
    pub theme: FluentTheme,
    pub locale: Locale,
}

/// Computes the entry indices intersected by a marquee selection rectangle in window coordinates.
#[allow(clippy::too_many_arguments)]
fn compute_marquee_hit_indices(
    anchor: Point<Pixels>,
    current: Point<Pixels>,
    list_bounds: gpui_kit::Bounds<Pixels>,
    scroll_offset: Point<Pixels>,
    view_mode: ViewMode,
    zoom_metrics: ZoomMetrics,
    viewport_width: Pixels,
    entry_count: usize,
) -> Vec<usize> {
    if entry_count == 0 {
        return Vec::new();
    }
    let origin_x = f32::from(list_bounds.origin.x);
    let origin_y = f32::from(list_bounds.origin.y);
    let scroll_y = -f32::from(scroll_offset.y);

    let sel_left = f32::from(anchor.x).min(f32::from(current.x)) - origin_x;
    let sel_right = f32::from(anchor.x).max(f32::from(current.x)) - origin_x;
    let sel_top = f32::from(anchor.y).min(f32::from(current.y)) - origin_y + scroll_y;
    let sel_bottom = f32::from(anchor.y).max(f32::from(current.y)) - origin_y + scroll_y;

    let mut hits = Vec::new();
    match view_mode {
        ViewMode::Details | ViewMode::List => {
            let row_h = if view_mode == ViewMode::List {
                LIST_ROW_HEIGHT
            } else {
                DETAILS_ROW_HEIGHT
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let first = (sel_top / row_h).floor().max(0.0) as usize;
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let last = (sel_bottom / row_h).floor().max(0.0) as usize;
            if sel_bottom >= 0.0 && first < entry_count {
                let end = last.min(entry_count.saturating_sub(1));
                hits.extend(first..=end);
            }
        }
        ViewMode::LargeIcons => {
            let cols =
                compute_grid_columns_for_tile(f32::from(viewport_width), zoom_metrics.tile_width);
            let row_h = zoom_metrics.row_height;
            let stride_x = zoom_metrics.tile_width + LARGE_ICON_GAP;
            for idx in 0..entry_count {
                let r = idx / cols;
                let c = idx % cols;
                #[allow(clippy::cast_precision_loss)]
                let tile_left = 12.0 + (c as f32) * stride_x;
                let tile_right = tile_left + zoom_metrics.tile_width;
                #[allow(clippy::cast_precision_loss)]
                let tile_top = 6.0 + (r as f32) * row_h;
                let tile_bottom = tile_top + zoom_metrics.tile_height;
                if tile_right >= sel_left
                    && tile_left <= sel_right
                    && tile_bottom >= sel_top
                    && tile_top <= sel_bottom
                {
                    hits.push(idx);
                }
            }
        }
    }
    hits
}

/// Renders the virtualized [`FileListState`] (`Details`, `List`, or `LargeIcons`) plus rubber-band
/// marquee selection, Ctrl+Wheel smooth zoom, drag-and-drop targets, and type-ahead HUD pill.
#[expect(
    clippy::too_many_lines,
    reason = "Renders virtualized file list container with marquee selection, zoom, drag/drop, type-ahead HUD, and empty/error states"
)]
pub fn render_file_list(
    state: &FileListState,
    props: &FileListRenderProps<'_>,
    cb: FileListCallbacks,
) -> AnyElement {
    let selected_set: HashSet<usize> = props.selection.iter().copied().collect();
    let cb = Rc::new(cb);
    let pane_id = props.pane_id;
    let zoom_metrics = zoom_step_metrics(props.zoom_step);

    let cb_clear = Rc::clone(&cb);
    let cb_bg = Rc::clone(&cb);
    let cb_key = Rc::clone(&cb);
    let cb_zoom = Rc::clone(&cb);
    let cb_marquee = Rc::clone(&cb);
    let cb_pane_drop = Rc::clone(&cb);
    let pending_drag_up = Rc::clone(&state.pending_drag);
    let marquee_down = Rc::clone(&state.marquee);
    let marquee_move = Rc::clone(&state.marquee);
    let marquee_up = Rc::clone(&state.marquee);
    let scroll_for_marquee = state.scroll_handle.clone();
    let base_sel_snapshot = props.selection.to_vec();
    let entry_count = if props.search_active {
        props.search_hits.len()
    } else {
        props.entries.len()
    };
    let effective_view_mode = if props.search_active {
        ViewMode::Details
    } else {
        props.view_mode
    };
    let viewport_width = props.viewport_width;
    let pane_fs_dir = match props.location {
        Location::Fs(p) => Some(p.clone()),
        _ => None,
    };
    let pane_idx = props.pane_idx;

    let mut container = div()
        .id(("file-list-root", pane_id))
        .relative()
        .flex_1()
        .h_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(props.theme.bg_canvas())
        .key_context("FileList")
        .track_focus(&state.focus_handle)
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            (cb_key.on_key_down)(event, window, cx);
        })
        .on_scroll(move |event: &ScrollEvent, window, cx| {
            if event.modifiers.control {
                let dy = f32::from(event.delta.pixel_delta(px(28.0)).y);
                if dy.abs() > 0.1 {
                    cx.stop_propagation();
                    let step_delta = if dy > 0.0 { 1 } else { -1 };
                    (cb_zoom.on_zoom_delta)(step_delta, window, cx);
                }
            }
        })
        .on_mouse_down(
            MouseButton::Left,
            move |event: &MouseDownEvent, window, cx| {
                let additive = event.modifiers.control;
                *marquee_down.borrow_mut() = Some(MarqueeSelection {
                    anchor: event.position,
                    current: event.position,
                    active: false,
                    additive,
                    base_selection: if additive {
                        base_sel_snapshot.clone()
                    } else {
                        Vec::new()
                    },
                });
                if !additive {
                    (cb_clear.on_clear_selection)(window, cx);
                }
            },
        )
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
        .on_mouse_up(MouseButton::Left, move |_, window, _| {
            pending_drag_up.set(None);
            if marquee_up.borrow_mut().take().is_some() {
                window.refresh();
            }
        })
        .on_mouse_move(move |event: &MouseMoveEvent, window, cx| {
            if event.pressed_button == Some(MouseButton::Left) {
                let next_indices = {
                    let mut guard = marquee_move.borrow_mut();
                    if let Some(m) = guard.as_mut() {
                        m.current = event.position;
                        let dx = (f32::from(m.current.x) - f32::from(m.anchor.x)).abs();
                        let dy = (f32::from(m.current.y) - f32::from(m.anchor.y)).abs();
                        if !m.active && (dx > 4.0 || dy > 4.0) {
                            m.active = true;
                        }
                        if m.active {
                            let base = &scroll_for_marquee.0.borrow().base_handle;
                            let list_bounds = base.bounds();
                            let scroll_offset = base.offset();
                            let mut hits = compute_marquee_hit_indices(
                                m.anchor,
                                m.current,
                                list_bounds,
                                scroll_offset,
                                effective_view_mode,
                                zoom_metrics,
                                viewport_width,
                                entry_count,
                            );
                            if m.additive {
                                hits.extend(m.base_selection.iter().copied());
                                hits.sort_unstable();
                                hits.dedup();
                            }
                            Some(hits)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                };
                if let Some(indices) = next_indices {
                    (cb_marquee.on_marquee_select)(indices, window, cx);
                }
            } else if marquee_move.borrow_mut().take().is_some() {
                window.refresh();
            }
        });

    if let Some(target_dir) = pane_fs_dir {
        let drop_theme = props.theme;
        container = container
            .can_drop(move |drag: &dyn std::any::Any, _, _| {
                drag.downcast_ref::<DraggedEntries>()
                    .is_some_and(|d| d.source_pane != pane_idx)
            })
            .drag_over::<DraggedEntries>(move |style, dragged, _, _| {
                if dragged.source_pane == pane_idx {
                    style
                } else {
                    style.border_2().border_color(rgb(drop_theme.accent))
                }
            })
            .on_drop::<DraggedEntries>(move |dragged, window, cx| {
                if dragged.source_pane != pane_idx {
                    let is_copy = window.modifiers().control;
                    (cb_pane_drop.on_drop_into_folder)(
                        target_dir.clone(),
                        dragged.clone(),
                        is_copy,
                        window,
                        cx,
                    );
                }
            });
    }

    if state.drop_highlight {
        container = container.border_2().border_color(rgb(props.theme.accent));
    }

    if props.search_active {
        if props.search_hits.is_empty() && props.is_loading {
            container = container.child(
                div()
                    .id(("file-list-search-loading", pane_id))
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
                            .font_medium()
                            .text_color(rgb(props.theme.text_primary))
                            .child(tr(props.locale, TextKey::Searching)),
                    ),
            );
        } else if props.search_hits.is_empty() && !props.is_loading {
            container = container.child(
                div()
                    .id(("file-list-search-empty", pane_id))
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
                        props.theme.text_muted,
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
            if props.is_loading {
                container = container.child(
                    div()
                        .w_full()
                        .px(px(14.0))
                        .py(px(5.0))
                        .bg(props.theme.selection_bg())
                        .border_b_1()
                        .border_color(props.theme.selection_border())
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(render_icon(AppIcon::Search, 13.0, props.theme.accent))
                        .child(
                            div()
                                .text_xs()
                                .font_medium()
                                .text_color(rgb(props.theme.text_primary))
                                .child(format!(
                                    "{} ({})",
                                    tr(props.locale, TextKey::Searching),
                                    props.search_hits.len()
                                )),
                        ),
                );
            }
            container = container
                .child(render_search_header(props.theme, props.locale))
                .child(render_search_rows(state, props, &selected_set, &cb));
        }
    } else if props.entries.is_empty() && props.is_loading {
        let is_linux = matches!(props.location, Location::Fs(p) if explorer_fs::is_wsl_unc_path(p));
        let is_network = matches!(
            props.location,
            Location::Shell { parsing_name, .. }
                if !parsing_name.eq_ignore_ascii_case("shell:RecycleBinFolder")
        );
        let (badge_icon, badge_color) = if is_linux {
            (AppIcon::Linux, palette::LINUX)
        } else if is_network {
            (AppIcon::Network, palette::NETWORK)
        } else {
            (AppIcon::Folder, palette::FOLDER)
        };
        container = container.child(
            div()
                .id(("file-list-loading", pane_id))
                .flex_1()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(12.0))
                .child(render_tinted_badge(
                    badge_icon,
                    48.0,
                    22.0,
                    badge_color,
                    props.theme.dwm_dark,
                ))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(props.theme.text_muted))
                        .child(tr(props.locale, TextKey::Loading)),
                ),
        );
    } else if props.entries.is_empty() && !props.is_loading {
        let empty_or_err = if let Some(err) = props.load_error {
            if props.load_error_is_access_denied {
                let cb_admin = Rc::clone(&cb);
                let primary_fg = if props.theme.dwm_dark {
                    0x000F_172A
                } else {
                    0x00FF_FFFF
                };
                div()
                    .id(("file-list-error", pane_id))
                    .flex_1()
                    .size_full()
                    .px(px(24.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(12.0))
                    .child(render_tinted_badge(
                        AppIcon::ShieldAlert,
                        52.0,
                        24.0,
                        props.theme.danger,
                        props.theme.dwm_dark,
                    ))
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .text_color(rgb(props.theme.text_primary))
                            .child(tr(props.locale, TextKey::AccessDeniedTitle)),
                    )
                    .child(
                        div()
                            .max_w(px(420.0))
                            .text_center()
                            .text_xs()
                            .text_color(rgb(props.theme.text_secondary))
                            .child(tr(props.locale, TextKey::AccessDeniedMessage)),
                    )
                    .child(
                        div()
                            .id(("file-list-open-admin", pane_id))
                            .px(px(14.0))
                            .py(px(7.0))
                            .rounded(px(7.0))
                            .bg(rgb(props.theme.accent))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .text_xs()
                            .font_semibold()
                            .text_color(rgb(primary_fg))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                (cb_admin.on_open_as_admin)(window, cx);
                            })
                            .child(render_icon(AppIcon::ShieldAlert, 13.0, primary_fg))
                            .child(tr(props.locale, TextKey::AccessDeniedOpenAsAdmin)),
                    )
            } else {
                div()
                    .id(("file-list-error", pane_id))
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
            }
        } else {
            div()
                .id(("file-list-empty", pane_id))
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
                let width_px = f32::from(props.viewport_width);
                let show_modified = width_px >= 360.0;
                let show_kind = width_px >= 480.0;
                let show_size = width_px >= 240.0;
                container = container.child(render_details_header(
                    pane_id,
                    props.sort_column,
                    props.sort_direction,
                    show_modified,
                    show_kind,
                    show_size,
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
                    show_modified,
                    show_kind,
                    show_size,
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
                    false,
                    false,
                    false,
                    &cb,
                ));
            }
            ViewMode::LargeIcons => {
                container = container.child(render_uniform_grid(state, props, &selected_set, &cb));
            }
        }
    }

    if let Some(m) = state.marquee.borrow().as_ref()
        && m.active
    {
        let list_bounds = state.scroll_handle.0.borrow().base_handle.bounds();
        let header_offset = if effective_view_mode == ViewMode::Details {
            28.0_f32
        } else {
            0.0_f32
        };
        let root_origin_x = f32::from(list_bounds.origin.x);
        let root_origin_y = f32::from(list_bounds.origin.y) - header_offset;
        let left = (f32::from(m.anchor.x).min(f32::from(m.current.x)) - root_origin_x).max(0.0);
        let top = (f32::from(m.anchor.y).min(f32::from(m.current.y)) - root_origin_y).max(0.0);
        let width = (f32::from(m.anchor.x) - f32::from(m.current.x))
            .abs()
            .max(2.0);
        let height = (f32::from(m.anchor.y) - f32::from(m.current.y))
            .abs()
            .max(2.0);
        container = container.child(
            div()
                .id(("marquee-rect", pane_id))
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(width))
                .h(px(height))
                .rounded(px(3.0))
                .bg(rgba((props.theme.accent << 8) | 0x26))
                .border_1()
                .border_color(rgb(props.theme.accent)),
        );
    }

    if let Some(ta) = props.typeahead_query
        && !ta.is_empty()
    {
        container = container.child(
            div()
                .id(("typeahead-hud", pane_id))
                .absolute()
                .right(px(14.0))
                .bottom(px(14.0))
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(7.0))
                .bg(rgb(props.theme.surface))
                .border_1()
                .border_color(rgb(props.theme.accent))
                .shadow_md()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .text_xs()
                .font_semibold()
                .text_color(rgb(props.theme.text_primary))
                .child(render_icon(AppIcon::Search, 12.0, props.theme.accent))
                .child(ta.to_owned()),
        );
    }

    container.into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Responsive Details header toggles columns for narrow split panes"
)]
fn render_details_header(
    pane_id: u64,
    sort_col: SortColumn,
    sort_dir: SortDirection,
    show_modified: bool,
    show_kind: bool,
    show_size: bool,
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
        let hdr_id = pane_id.saturating_mul(16).saturating_add(col as u64);
        let mut cell = div()
            .id(("col-hdr", hdr_id))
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
            cell = cell.flex_1().min_w(px(100.0));
        }
        if align_right {
            cell = cell.justify_end();
        }
        cell.child(label)
    };

    let mut hdr = div()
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
        ));
    if show_modified {
        hdr = hdr.child(header_cell(
            SortColumn::Modified,
            TextKey::ColumnModified,
            Some(150.0),
            false,
        ));
    }
    if show_kind {
        hdr = hdr.child(header_cell(
            SortColumn::Kind,
            TextKey::ColumnKind,
            Some(110.0),
            false,
        ));
    }
    if show_size {
        hdr = hdr.child(header_cell(
            SortColumn::Size,
            TextKey::ColumnSize,
            Some(96.0),
            true,
        ));
    }
    hdr
}

#[expect(
    clippy::too_many_arguments,
    clippy::fn_params_excessive_bools,
    clippy::too_many_lines,
    reason = "Virtualized Details/List rows resolve selection, dimmed state, icons, inline rename, and drag-drop"
)]
fn render_uniform_rows(
    state: &FileListState,
    props: &FileListRenderProps<'_>,
    selected_set: &HashSet<usize>,
    row_height: f32,
    compact_list: bool,
    show_modified: bool,
    show_kind: bool,
    show_size: bool,
    cb: &Rc<FileListCallbacks>,
) -> AnyElement {
    let pane_idx = props.pane_idx;
    let pane_id = props.pane_id;
    let entries = Arc::clone(props.entries);
    let shell_parsing_names = Arc::clone(props.shell_parsing_names);
    let interner = Arc::clone(props.interner);
    let location = props.location.clone();
    let dimmed_paths = Arc::clone(props.dimmed_paths);
    let is_network_shell = matches!(
        &location,
        Location::Shell { parsing_name, .. }
            if !parsing_name.eq_ignore_ascii_case("shell:RecycleBinFolder")
    );
    let theme = props.theme;
    let locale = props.locale;
    let renaming_index = state.renaming_index;
    let rename_input = state.rename_input.clone();
    let rename_error = state.rename_error;
    let selected_set = selected_set.clone();
    let selected_snapshot: Arc<Vec<usize>> = Arc::new(props.selection.to_vec());
    let selected_count = selected_snapshot.len();
    let pending_drag = Rc::clone(&state.pending_drag);
    let deferred_select = Rc::clone(&state.deferred_select);
    let cb = Rc::clone(cb);

    let render_icons = Rc::clone(&props.caches.render_icons);
    let render_path_icons = Rc::clone(&props.caches.render_path_icons);
    let render_shell_icons = Rc::clone(&props.caches.render_shell_icons);

    uniform_list(
        ("file-list-rows", pane_id),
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
                let entry_fs_path = match &location {
                    Location::Fs(dir) => Some(dir.join(entry.name.as_str())),
                    _ => None,
                };
                let is_dimmed = entry_fs_path
                    .as_ref()
                    .is_some_and(|p| dimmed_paths.contains(p));
                let (drag_paths, drag_archive) = match &location {
                    Location::Fs(dir) => {
                        let paths = if is_selected && selected_snapshot.len() > 1 {
                            selected_snapshot
                                .iter()
                                .filter_map(|&sel_i| entries.get(sel_i))
                                .map(|e| dir.join(e.name.as_str()))
                                .collect()
                        } else {
                            vec![dir.join(entry.name.as_str())]
                        };
                        (paths, None)
                    }
                    Location::ZipArchive {
                        archive_path,
                        inner_dir,
                    } => {
                        let to_inner = |name: &str| {
                            if inner_dir.is_empty() {
                                name.to_owned()
                            } else {
                                format!("{inner_dir}/{name}")
                            }
                        };
                        let inner_list: Vec<String> = if is_selected && selected_snapshot.len() > 1
                        {
                            selected_snapshot
                                .iter()
                                .filter_map(|&sel_i| entries.get(sel_i))
                                .map(|e| to_inner(e.name.as_str()))
                                .collect()
                        } else {
                            vec![to_inner(entry.name.as_str())]
                        };
                        (Vec::new(), Some((archive_path.clone(), inner_list)))
                    }
                    _ => (Vec::new(), None),
                };
                let icon = if matches!(&location, Location::Shell { .. })
                    && let Some(parsing_name) = shell_parsing_names.get(&entry.name)
                    && !parsing_name.is_empty()
                {
                    let cached = render_shell_icons.borrow_mut().get(parsing_name).cloned();
                    if cached.is_none() {
                        (cb.on_request_shell_icon)(parsing_name.clone(), cx);
                    }
                    cached
                } else if !entry.flags.is_dir()
                    && ext_str.as_deref().is_some_and(is_per_file_icon_ext)
                    && let Some(full_path) = entry_fs_path.clone()
                {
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
                    pane_idx,
                    pane_id,
                    idx,
                    entry,
                    entry_fs_path,
                    drag_paths,
                    drag_archive,
                    ext_str.as_deref(),
                    icon,
                    is_network_shell,
                    is_selected,
                    selected_count,
                    is_dimmed,
                    is_renaming,
                    &rename_input,
                    rename_error,
                    row_height,
                    compact_list,
                    show_modified,
                    show_kind,
                    show_size,
                    theme,
                    locale,
                    &pending_drag,
                    &deferred_select,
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
    clippy::fn_params_excessive_bools,
    reason = "Details/List row rendering with inline rename, dimmed cut/drag feedback, folder drop target, and metadata columns"
)]
fn render_row_item(
    pane_idx: usize,
    pane_id: u64,
    idx: usize,
    entry: &FileEntry,
    entry_fs_path: Option<PathBuf>,
    drag_paths: Vec<PathBuf>,
    drag_archive: Option<(PathBuf, Vec<String>)>,
    ext: Option<&str>,
    icon: Option<Arc<RenderImage>>,
    is_network_shell: bool,
    is_selected: bool,
    selected_count: usize,
    is_dimmed: bool,
    is_renaming: bool,
    rename_input: &Entity<InputState>,
    rename_error: Option<TextKey>,
    row_height: f32,
    compact_list: bool,
    show_modified: bool,
    show_kind: bool,
    show_size: bool,
    theme: FluentTheme,
    locale: Locale,
    pending_drag: &PendingDragCell,
    deferred_select: &Rc<Cell<Option<usize>>>,
    cb: &Rc<FileListCallbacks>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let cb_left = Rc::clone(cb);
    let cb_up = Rc::clone(cb);
    let cb_right = Rc::clone(cb);
    let pending_drag = Rc::clone(pending_drag);
    let deferred_drag = Rc::clone(deferred_select);
    let deferred_down = Rc::clone(deferred_select);
    let deferred_up = Rc::clone(deferred_select);

    let icon_el = if let Some(render_img) = icon {
        img(ImageSource::Render(render_img))
            .w(px(16.0))
            .h(px(16.0))
            .flex_shrink_0()
            .into_any_element()
    } else if is_network_shell && !entry.flags.is_dir() {
        render_icon(AppIcon::Network, 15.0, palette::NETWORK).into_any_element()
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
            .min_w(px(90.0))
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

    let row_el_id = pane_id.saturating_mul(1_000_000).saturating_add(idx as u64);
    let mut row = div()
        .id(("file-row", row_el_id))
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
    if is_dimmed {
        row = row.opacity(0.45);
    }

    if !is_renaming {
        if !drag_paths.is_empty() || drag_archive.is_some() {
            let drag_payload = DraggedEntries {
                paths: drag_paths,
                archive_source: drag_archive,
                source_pane: pane_idx,
                label: entry.name.to_string().into(),
                theme,
                locale,
            };
            row = row.on_drag(drag_payload, move |dragged, offset, _window, cx| {
                deferred_drag.set(None);
                cx.new(|_| DraggedEntriesView(dragged.clone(), offset))
            });
        }
        if entry.flags.is_dir()
            && let Some(folder_dst) = entry_fs_path
        {
            let cb_drop = Rc::clone(cb);
            let folder_check = folder_dst.clone();
            let drop_tint = if theme.dwm_dark {
                rgba(0x94A3_B84A)
            } else {
                rgba(0x6474_8B3D)
            };
            row = row
                .can_drop(move |drag: &dyn std::any::Any, _, _| {
                    drag.downcast_ref::<DraggedEntries>()
                        .is_some_and(|d| !d.paths.iter().any(|p| p == &folder_check))
                })
                .drag_over::<DraggedEntries>(move |style, _, _, _| {
                    style
                        .bg(drop_tint)
                        .border_1()
                        .border_color(rgb(theme.accent))
                })
                .on_drop::<DraggedEntries>(move |dragged, window, cx| {
                    let is_copy = window.modifiers().control;
                    (cb_drop.on_drop_into_folder)(
                        folder_dst.clone(),
                        dragged.clone(),
                        is_copy,
                        window,
                        cx,
                    );
                });
        }
        row = row
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if event.click_count >= 2 {
                        pending_drag.set(None);
                        deferred_down.set(None);
                        (cb_left.on_open_index)(idx, window, cx);
                    } else if is_selected
                        && selected_count > 1
                        && !event.modifiers.control
                        && !event.modifiers.shift
                    {
                        // Preserve multi-selection on MouseDown so dragging moves all selected items.
                        deferred_down.set(Some(idx));
                    } else {
                        pending_drag.set(None);
                        deferred_down.set(None);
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
            .on_mouse_up(MouseButton::Left, move |_, window, cx| {
                if !cx.has_active_drag() && deferred_up.take() == Some(idx) {
                    (cb_up.on_select)(idx, false, false, window, cx);
                }
            })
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
        if show_modified {
            let modified_text = format_modified_ns(entry.modified_ns);
            row = row.child(
                div()
                    .w(px(150.0))
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(modified_text),
            );
        }
        if show_kind {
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
            row = row.child(
                div()
                    .w(px(110.0))
                    .flex_shrink_0()
                    .truncate()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .child(kind_text),
            );
        }
        if show_size {
            let size_text = if entry.flags.is_dir() {
                String::new()
            } else {
                format_bytes(entry.size, locale).to_string()
            };
            row = row.child(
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
    let pane_idx = props.pane_idx;
    let pane_id = props.pane_id;
    let interner = Arc::clone(props.interner);
    let search_root = props.search_root.map(Path::to_path_buf);
    let theme = props.theme;
    let locale = props.locale;
    let selected_set = selected_set.clone();
    let selected_snapshot: Arc<Vec<usize>> = Arc::new(props.selection.to_vec());
    let cb = Rc::clone(cb);
    let render_icons = Rc::clone(&props.caches.render_icons);
    let render_path_icons = Rc::clone(&props.caches.render_path_icons);

    uniform_list(
        ("search-results-rows", pane_id),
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
                let is_sel = selected_set.contains(&idx);
                let drag_paths = if is_sel && selected_snapshot.len() > 1 {
                    selected_snapshot
                        .iter()
                        .filter_map(|&sel_i| hits.get(sel_i).map(|h| h.path.clone()))
                        .collect()
                } else {
                    vec![hit.path.clone()]
                };
                items.push(render_search_hit_row(
                    pane_idx,
                    pane_id,
                    idx,
                    hit,
                    drag_paths,
                    icon,
                    search_root.as_deref(),
                    is_sel,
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
    clippy::too_many_lines,
    reason = "Search result row renders real shell icon, drag payload, relative parent path, and metadata"
)]
fn render_search_hit_row(
    pane_idx: usize,
    pane_id: u64,
    idx: usize,
    hit: &SearchHit,
    drag_paths: Vec<PathBuf>,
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

    let hit_el_id = pane_id.saturating_mul(1_000_000).saturating_add(idx as u64);
    let drag_payload = DraggedEntries {
        paths: drag_paths,
        archive_source: None,
        source_pane: pane_idx,
        label: hit.name.to_string().into(),
        theme,
        locale,
    };
    div()
        .id(("search-hit-row", hit_el_id))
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
        .on_drag(drag_payload, |dragged, offset, _window, cx| {
            cx.new(|_| DraggedEntriesView(dragged.clone(), offset))
        })
        .on_mouse_down(
            MouseButton::Left,
            move |event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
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

/// Computes the number of Large Icons grid columns that fit inside `avail_width_px` for a given
/// tile width (scaled by Ctrl + Mouse Wheel zoom).
#[must_use]
pub fn compute_grid_columns_for_tile(avail_width_px: f32, tile_width: f32) -> usize {
    let usable = (avail_width_px - 24.0 + LARGE_ICON_GAP).max(tile_width);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let cols = (usable / (tile_width + LARGE_ICON_GAP)).floor() as usize;
    cols.max(1)
}

#[expect(
    clippy::too_many_lines,
    reason = "Virtualized Large Icons grid resolves shell icons, per-file icons, thumbnails, zoom metrics, and drag-drop"
)]
fn render_uniform_grid(
    state: &FileListState,
    props: &FileListRenderProps<'_>,
    selected_set: &HashSet<usize>,
    cb: &Rc<FileListCallbacks>,
) -> AnyElement {
    let pane_idx = props.pane_idx;
    let pane_id = props.pane_id;
    let entries = Arc::clone(props.entries);
    let shell_parsing_names = Arc::clone(props.shell_parsing_names);
    let interner = Arc::clone(props.interner);
    let location = props.location.clone();
    let dimmed_paths = Arc::clone(props.dimmed_paths);
    let is_network_shell = matches!(
        &location,
        Location::Shell { parsing_name, .. }
            if !parsing_name.eq_ignore_ascii_case("shell:RecycleBinFolder")
    );
    let theme = props.theme;
    let locale = props.locale;
    let renaming_index = state.renaming_index;
    let rename_input = state.rename_input.clone();
    let rename_error = state.rename_error;
    let selected_set = selected_set.clone();
    let selected_snapshot: Arc<Vec<usize>> = Arc::new(props.selection.to_vec());
    let selected_count = selected_snapshot.len();
    let pending_drag = Rc::clone(&state.pending_drag);
    let deferred_select = Rc::clone(&state.deferred_select);
    let cb = Rc::clone(cb);
    let metrics = zoom_step_metrics(props.zoom_step.max(2));
    let columns =
        compute_grid_columns_for_tile(f32::from(props.viewport_width), metrics.tile_width);
    let row_count = entries.len().div_ceil(columns);

    let render_large_icons = Rc::clone(&props.caches.render_large_icons);
    let render_path_icons = Rc::clone(&props.caches.render_path_icons);
    let render_shell_icons = Rc::clone(&props.caches.render_shell_icons);
    let render_thumbs = Rc::clone(&props.caches.render_thumbs);

    uniform_list(
        ("file-list-grid", pane_id),
        row_count,
        move |range, _window, cx| {
            let mut grid_rows = Vec::with_capacity(range.len());
            for grid_row in range {
                let start = grid_row * columns;
                let end = (start + columns).min(entries.len());
                let mut row_div = div()
                    .h(px(metrics.row_height))
                    .w_full()
                    .px(px(12.0))
                    .py(px(6.0))
                    .flex()
                    .flex_row()
                    .gap(px(LARGE_ICON_GAP));

                for idx in start..end {
                    let Some(entry) = entries.get(idx) else {
                        continue;
                    };
                    let is_selected = selected_set.contains(&idx);
                    let is_renaming = renaming_index == Some(idx);
                    let ext_str = interner.resolve(entry.ext_id).map(|s| s.to_string());
                    let entry_fs_path = match &location {
                        Location::Fs(dir) => Some(dir.join(entry.name.as_str())),
                        _ => None,
                    };
                    let is_dimmed = entry_fs_path
                        .as_ref()
                        .is_some_and(|p| dimmed_paths.contains(p));
                    let (drag_paths, drag_archive) = match &location {
                        Location::Fs(dir) => {
                            let paths = if is_selected && selected_snapshot.len() > 1 {
                                selected_snapshot
                                    .iter()
                                    .filter_map(|&sel_i| entries.get(sel_i))
                                    .map(|e| dir.join(e.name.as_str()))
                                    .collect()
                            } else {
                                vec![dir.join(entry.name.as_str())]
                            };
                            (paths, None)
                        }
                        Location::ZipArchive {
                            archive_path,
                            inner_dir,
                        } => {
                            let to_inner = |name: &str| {
                                if inner_dir.is_empty() {
                                    name.to_owned()
                                } else {
                                    format!("{inner_dir}/{name}")
                                }
                            };
                            let inner_list: Vec<String> =
                                if is_selected && selected_snapshot.len() > 1 {
                                    selected_snapshot
                                        .iter()
                                        .filter_map(|&sel_i| entries.get(sel_i))
                                        .map(|e| to_inner(e.name.as_str()))
                                        .collect()
                                } else {
                                    vec![to_inner(entry.name.as_str())]
                                };
                            (Vec::new(), Some((archive_path.clone(), inner_list)))
                        }
                        _ => (Vec::new(), None),
                    };
                    let is_shell_item = matches!(&location, Location::Shell { .. });
                    let uses_path_icon = matches!(&location, Location::Fs(_))
                        && !entry.flags.is_dir()
                        && ext_str.as_deref().is_some_and(is_per_file_icon_ext);

                    let mut visual = None;
                    let mut is_thumbnail = false;
                    if is_shell_item {
                        if let Some(parsing_name) = shell_parsing_names.get(&entry.name)
                            && !parsing_name.is_empty()
                        {
                            if let Some(icon) = render_shell_icons.borrow_mut().get(parsing_name) {
                                visual = Some(Arc::clone(icon));
                            } else {
                                (cb.on_request_shell_icon)(parsing_name.clone(), cx);
                            }
                        }
                    } else if !entry.flags.is_dir()
                        && let Some(full_path) = entry_fs_path.clone()
                    {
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
                            is_thumbnail = true;
                        } else {
                            (cb.on_request_thumbnail)(full_path, entry.flags, cx);
                        }
                    }
                    if visual.is_none() && !uses_path_icon && !is_shell_item {
                        visual = render_large_icons
                            .borrow_mut()
                            .get(&(entry.ext_id, entry.flags.is_dir()))
                            .cloned();
                        if visual.is_none() {
                            (cb.on_request_large_icon)(
                                entry.ext_id,
                                ext_str,
                                entry.flags.is_dir(),
                                cx,
                            );
                        }
                    }

                    row_div = row_div.child(render_grid_tile(
                        pane_idx,
                        pane_id,
                        idx,
                        entry,
                        entry_fs_path,
                        drag_paths,
                        drag_archive,
                        visual,
                        is_thumbnail,
                        is_network_shell,
                        is_selected,
                        selected_count,
                        is_dimmed,
                        is_renaming,
                        metrics,
                        &rename_input,
                        rename_error,
                        theme,
                        locale,
                        &pending_drag,
                        &deferred_select,
                        &cb,
                    ));
                }
                grid_rows.push(row_div);
            }
            grid_rows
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
    clippy::fn_params_excessive_bools,
    reason = "Grid tile rendering takes item metadata, zoom metrics, drag-drop, inline rename state, and callbacks"
)]
fn render_grid_tile(
    pane_idx: usize,
    pane_id: u64,
    idx: usize,
    entry: &FileEntry,
    entry_fs_path: Option<PathBuf>,
    drag_paths: Vec<PathBuf>,
    drag_archive: Option<(PathBuf, Vec<String>)>,
    visual: Option<Arc<RenderImage>>,
    is_thumbnail: bool,
    is_network_shell: bool,
    is_selected: bool,
    selected_count: usize,
    is_dimmed: bool,
    is_renaming: bool,
    metrics: ZoomMetrics,
    rename_input: &Entity<InputState>,
    rename_error: Option<TextKey>,
    theme: FluentTheme,
    locale: Locale,
    pending_drag: &PendingDragCell,
    deferred_select: &Rc<Cell<Option<usize>>>,
    cb: &Rc<FileListCallbacks>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let cb_left = Rc::clone(cb);
    let cb_up = Rc::clone(cb);
    let cb_right = Rc::clone(cb);
    let pending_drag = Rc::clone(pending_drag);
    let deferred_drag = Rc::clone(deferred_select);
    let deferred_down = Rc::clone(deferred_select);
    let deferred_up = Rc::clone(deferred_select);
    let badge_box = (metrics.icon_px * 0.94).clamp(38.0, 120.0);
    let badge_glyph = (badge_box * 0.48).clamp(18.0, 56.0);

    let preview_el = if let Some(render_img) = visual {
        if is_thumbnail {
            div()
                .w(px(metrics.preview_width))
                .h(px(metrics.preview_height))
                .rounded(px(8.0))
                .bg(theme.bg_card())
                .border_1()
                .border_color(rgb(theme.border_subtle))
                .overflow_hidden()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(ImageSource::Render(render_img))
                        .w_full()
                        .h_full()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element()
        } else {
            div()
                .w(px(metrics.preview_width))
                .h(px(metrics.preview_height))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    img(ImageSource::Render(render_img))
                        .w(px(metrics.icon_px))
                        .h(px(metrics.icon_px))
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element()
        }
    } else if is_network_shell && !entry.flags.is_dir() {
        div()
            .w(px(metrics.preview_width))
            .h(px(metrics.preview_height))
            .flex()
            .items_center()
            .justify_center()
            .child(render_tinted_badge(
                AppIcon::Network,
                badge_box,
                badge_glyph,
                palette::NETWORK,
                theme.dwm_dark,
            ))
            .into_any_element()
    } else if entry.flags.is_dir() {
        div()
            .w(px(metrics.preview_width))
            .h(px(metrics.preview_height))
            .flex()
            .items_center()
            .justify_center()
            .child(render_tinted_badge(
                AppIcon::Folder,
                badge_box,
                badge_glyph,
                palette::FOLDER,
                theme.dwm_dark,
            ))
            .into_any_element()
    } else {
        div()
            .w(px(metrics.preview_width))
            .h(px(metrics.preview_height))
            .flex()
            .items_center()
            .justify_center()
            .child(render_tinted_badge(
                AppIcon::File,
                badge_box,
                badge_glyph,
                theme.accent,
                theme.dwm_dark,
            ))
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

    let tile_el_id = pane_id.saturating_mul(1_000_000).saturating_add(idx as u64);
    let mut tile = div()
        .id(("file-tile", tile_el_id))
        .w(px(metrics.tile_width))
        .h(px(metrics.tile_height))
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
    if is_dimmed {
        tile = tile.opacity(0.45);
    }

    if !is_renaming {
        if !drag_paths.is_empty() || drag_archive.is_some() {
            let drag_payload = DraggedEntries {
                paths: drag_paths,
                archive_source: drag_archive,
                source_pane: pane_idx,
                label: entry.name.to_string().into(),
                theme,
                locale,
            };
            tile = tile.on_drag(drag_payload, move |dragged, offset, _window, cx| {
                deferred_drag.set(None);
                cx.new(|_| DraggedEntriesView(dragged.clone(), offset))
            });
        }
        if entry.flags.is_dir()
            && let Some(folder_dst) = entry_fs_path
        {
            let cb_drop = Rc::clone(cb);
            let folder_check = folder_dst.clone();
            let drop_tint = if theme.dwm_dark {
                rgba(0x94A3_B84A)
            } else {
                rgba(0x6474_8B3D)
            };
            tile = tile
                .can_drop(move |drag: &dyn std::any::Any, _, _| {
                    drag.downcast_ref::<DraggedEntries>()
                        .is_some_and(|d| !d.paths.iter().any(|p| p == &folder_check))
                })
                .drag_over::<DraggedEntries>(move |style, _, _, _| {
                    style
                        .bg(drop_tint)
                        .border_1()
                        .border_color(rgb(theme.accent))
                })
                .on_drop::<DraggedEntries>(move |dragged, window, cx| {
                    let is_copy = window.modifiers().control;
                    (cb_drop.on_drop_into_folder)(
                        folder_dst.clone(),
                        dragged.clone(),
                        is_copy,
                        window,
                        cx,
                    );
                });
        }
        tile = tile
            .on_mouse_down(
                MouseButton::Left,
                move |event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if event.click_count >= 2 {
                        pending_drag.set(None);
                        deferred_down.set(None);
                        (cb_left.on_open_index)(idx, window, cx);
                    } else if is_selected
                        && selected_count > 1
                        && !event.modifiers.control
                        && !event.modifiers.shift
                    {
                        // Preserve multi-selection on MouseDown so dragging moves all selected items.
                        deferred_down.set(Some(idx));
                    } else {
                        pending_drag.set(None);
                        deferred_down.set(None);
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
            .on_mouse_up(MouseButton::Left, move |_, window, cx| {
                if !cx.has_active_drag() && deferred_up.take() == Some(idx) {
                    (cb_up.on_select)(idx, false, false, window, cx);
                }
            })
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

/// Context state describing available actions and viewport bounds for [`render_context_menu_overlay`].
#[expect(
    clippy::struct_excessive_bools,
    reason = "Context menu capability flags control Windows 11-style menu visibility"
)]
#[derive(Debug, Clone, Copy)]
pub struct ContextMenuProps {
    pub has_selection: bool,
    pub has_clipboard: bool,
    pub has_vscode: bool,
    pub search_active: bool,
    pub is_folder_target: bool,
    pub can_split_pane: bool,
    pub is_archive_target: bool,
    pub is_archive_view: bool,
    pub is_recycle_bin: bool,
    pub pin_state: Option<bool>,
    pub viewport: Size<Pixels>,
}

/// Renders the Windows 11-style floating GPUI context menu overlay with automatic viewport clamping
/// so right-clicking near the bottom or right window edges never hides the menu off-screen.
#[expect(
    clippy::too_many_lines,
    reason = "Windows 11-style context menu builds quick-action bar, context rows, and viewport clamping"
)]
pub fn render_context_menu_overlay(
    menu: &ContextMenuState,
    props: ContextMenuProps,
    theme: FluentTheme,
    locale: Locale,
    on_action: impl Fn(ContextMenuAction, &mut Window, &mut App) + 'static,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let on_dismiss = Rc::new(on_dismiss);
    let on_dismiss_bg = Rc::clone(&on_dismiss);

    let quick_btn = |id: &'static str,
                     icon: AppIcon,
                     label_key: TextKey,
                     action: ContextMenuAction,
                     enabled: bool,
                     danger: bool| {
        let on_act = Rc::clone(&on_action);
        let icon_color = if !enabled {
            theme.border
        } else if danger {
            theme.danger
        } else {
            theme.text_primary
        };
        let label_color = if !enabled {
            theme.text_muted
        } else if danger {
            theme.danger
        } else {
            theme.text_secondary
        };
        let mut btn = div()
            .id(id)
            .flex_1()
            .min_w(px(0.0))
            .h(px(44.0))
            .px(px(2.0))
            .rounded(px(6.0))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(2.0))
            .child(render_icon(icon, 14.0, icon_color))
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_center()
                    .text_size(px(9.5))
                    .text_color(rgb(label_color))
                    .child(tr(locale, label_key)),
            );
        if enabled {
            btn = btn
                .cursor_pointer()
                .hover(move |s| {
                    if danger {
                        s.bg(theme.danger_hover_bg())
                    } else {
                        s.bg(theme.hover_bg())
                    }
                })
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    on_act(action, window, cx);
                });
        }
        btn
    };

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
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    on_act(action, window, cx);
                });
        }
        row
    };

    let divider = || {
        div()
            .h(px(1.0))
            .w_full()
            .my(px(3.0))
            .bg(rgb(theme.border_subtle))
    };

    let mut row_count: usize = 0;
    let mut divider_count: usize = 0;

    let mut rows: Vec<AnyElement> = Vec::new();
    if props.is_recycle_bin {
        if props.has_selection {
            rows.push(
                item(
                    "ctx-restore",
                    AppIcon::Refresh,
                    theme.accent,
                    TextKey::RestoreItem,
                    ContextMenuAction::RestoreItem,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
            rows.push(
                item(
                    "ctx-del-perm",
                    AppIcon::Trash,
                    theme.danger,
                    TextKey::RecycleBinDeletePermanent,
                    ContextMenuAction::DeletePermanent,
                    true,
                    true,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        rows.push(
            item(
                "ctx-empty-recycle",
                AppIcon::Trash,
                theme.danger,
                TextKey::EmptyRecycleBin,
                ContextMenuAction::EmptyRecycleBin,
                true,
                true,
            )
            .into_any_element(),
        );
        row_count += 1;
        if props.has_selection {
            rows.push(divider().into_any_element());
            divider_count += 1;
            rows.push(
                item(
                    "ctx-props",
                    AppIcon::Info,
                    theme.text_secondary,
                    TextKey::Properties,
                    ContextMenuAction::Properties,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
    } else {
        // Windows 11 top quick-action icon strip: Cut | Copy | Paste | Rename | Delete
        let quick_bar = div()
            .w_full()
            .px(px(2.0))
            .py(px(2.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .child(quick_btn(
                "ctx-q-cut",
                AppIcon::Scissors,
                TextKey::Cut,
                ContextMenuAction::Cut,
                props.has_selection && !props.is_archive_view,
                false,
            ))
            .child(quick_btn(
                "ctx-q-copy",
                AppIcon::Copy,
                TextKey::Copy,
                ContextMenuAction::Copy,
                props.has_selection,
                false,
            ))
            .child(quick_btn(
                "ctx-q-paste",
                AppIcon::Clipboard,
                TextKey::Paste,
                ContextMenuAction::Paste,
                props.has_clipboard && !props.is_archive_view,
                false,
            ))
            .child(quick_btn(
                "ctx-q-rename",
                AppIcon::Pencil,
                TextKey::Rename,
                ContextMenuAction::Rename,
                props.has_selection && !props.search_active && !props.is_archive_view,
                false,
            ))
            .child(quick_btn(
                "ctx-q-delete",
                AppIcon::Trash,
                TextKey::Delete,
                ContextMenuAction::Delete,
                props.has_selection && !props.is_archive_view,
                true,
            ));
        rows.push(quick_bar.into_any_element());
        rows.push(divider().into_any_element());
        divider_count += 1;

        if props.has_selection {
            rows.push(
                item(
                    "ctx-open",
                    AppIcon::FolderOpen,
                    palette::FOLDER,
                    TextKey::Open,
                    ContextMenuAction::Open,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.is_folder_target && menu.target_index.is_some() {
            rows.push(
                item(
                    "ctx-open-tab",
                    AppIcon::Plus,
                    theme.accent,
                    TextKey::OpenInNewTab,
                    ContextMenuAction::OpenInNewTab,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
            if props.can_split_pane {
                rows.push(
                    item(
                        "ctx-open-split",
                        AppIcon::Columns,
                        theme.accent,
                        TextKey::OpenInSplitPane,
                        ContextMenuAction::OpenInSplitPane,
                        true,
                        false,
                    )
                    .into_any_element(),
                );
                row_count += 1;
            }
        }
        if props.search_active && menu.target_index.is_some() {
            rows.push(
                item(
                    "ctx-open-location",
                    AppIcon::ExternalLink,
                    theme.accent,
                    TextKey::OpenFileLocation,
                    ContextMenuAction::OpenFileLocation,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.is_archive_target {
            rows.push(
                item(
                    "ctx-extract-here",
                    AppIcon::Archive,
                    palette::ARCHIVE,
                    TextKey::ExtractHere,
                    ContextMenuAction::ExtractHere,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.has_selection {
            rows.push(
                item(
                    "ctx-copy-path",
                    AppIcon::Copy,
                    theme.text_secondary,
                    TextKey::CopyPath,
                    ContextMenuAction::CopyPath,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if let Some(is_pinned) = props.pin_state {
            let (key, color) = if is_pinned {
                (TextKey::UnpinFromQuickAccess, theme.accent)
            } else {
                (TextKey::PinToQuickAccess, palette::FOLDER)
            };
            rows.push(
                item(
                    "ctx-pin-toggle",
                    AppIcon::Pin,
                    color,
                    key,
                    ContextMenuAction::PinToggle,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }

        rows.push(divider().into_any_element());
        divider_count += 1;

        rows.push(
            item(
                "ctx-term",
                AppIcon::Terminal,
                theme.text_secondary,
                TextKey::OpenInTerminal,
                ContextMenuAction::OpenInTerminal,
                true,
                false,
            )
            .into_any_element(),
        );
        row_count += 1;

        if props.has_vscode {
            rows.push(
                item(
                    "ctx-vscode",
                    AppIcon::Code,
                    palette::THIS_PC,
                    TextKey::OpenInVsCode,
                    ContextMenuAction::OpenInVsCode,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }

        rows.push(
            item(
                "ctx-ai",
                AppIcon::Sparkles,
                palette::AI,
                TextKey::AiOrganizeWithAi,
                ContextMenuAction::AiOrganize,
                true,
                false,
            )
            .into_any_element(),
        );
        row_count += 1;

        rows.push(divider().into_any_element());
        divider_count += 1;

        rows.push(
            item(
                "ctx-props",
                AppIcon::Info,
                theme.text_secondary,
                TextKey::Properties,
                ContextMenuAction::Properties,
                props.has_selection,
                false,
            )
            .into_any_element(),
        );
        row_count += 1;

        rows.push(
            item(
                "ctx-win-menu",
                AppIcon::Layers,
                theme.text_secondary,
                TextKey::WindowsShellMenu,
                ContextMenuAction::WindowsShellMenu,
                props.has_selection,
                false,
            )
            .into_any_element(),
        );
        row_count += 1;
    }

    let menu_w: f32 = 276.0;
    let quick_bar_h: f32 = if props.is_recycle_bin { 0.0 } else { 50.0 };
    #[allow(clippy::cast_precision_loss)]
    let menu_h: f32 = quick_bar_h + (row_count as f32) * 30.0 + (divider_count as f32) * 8.0 + 18.0;

    let vp_w = f32::from(props.viewport.width).max(320.0);
    let vp_h = f32::from(props.viewport.height).max(240.0);
    let clamped_x = f32::from(menu.position.x)
        .min((vp_w - menu_w - 8.0).max(8.0))
        .max(8.0);
    let raw_y = f32::from(menu.position.y);
    let clamped_y = if raw_y + menu_h + 8.0 > vp_h {
        (raw_y - menu_h)
            .max(8.0)
            .min((vp_h - menu_h - 8.0).max(8.0))
    } else {
        raw_y.max(8.0)
    };

    let mut panel = div()
        .id("context-menu-panel")
        .absolute()
        .left(px(clamped_x))
        .top(px(clamped_y))
        .w(px(menu_w))
        .p(px(6.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .rounded(px(10.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .shadow_lg()
        // Stop MouseDown from bubbling to `#context-menu-backdrop`, which otherwise dismisses
        // and unmounts the panel before child `.on_click(...)` handlers fire on MouseUp.
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        });
    for el in rows {
        panel = panel.child(el);
    }

    deferred(
        div()
            .id("context-menu-backdrop")
            .occlude()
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

    mod typeahead {
        use std::time::{Duration, Instant};

        use super::super::TypeAheadState;

        #[test]
        fn jumps_to_nearest_prefix_cycles_single_letter_and_supports_turkish_folding() {
            let names = [
                "Alpha",
                "Belgeler",
                "Downloads",
                "Sample.txt",
                "SteamLibrary",
                "Şablonlar",
                "İstanbul",
            ];
            let lookup = |i: usize| names.get(i).copied();
            let t0 = Instant::now();
            let mut ta = TypeAheadState::default();

            // Pressing 's' from nothing jumps straight to "Sample.txt" (index 3).
            assert_eq!(ta.push_char('s', t0, None, names.len(), lookup), Some(3));
            // Typing 't' within timeout narrows to "SteamLibrary" (index 4).
            assert_eq!(
                ta.push_char(
                    't',
                    t0 + Duration::from_millis(200),
                    Some(3),
                    names.len(),
                    lookup
                ),
                Some(4)
            );

            // After timeout, pressing 's' again jumps from index 4 -> wraps around to index 3 ("Sample.txt").
            let t1 = t0 + Duration::from_secs(2);
            assert_eq!(ta.push_char('s', t1, Some(4), names.len(), lookup), Some(3));
            // Pressing 's' again cycles to index 4 ("SteamLibrary") when "ss" does not match.
            assert_eq!(
                ta.push_char(
                    's',
                    t1 + Duration::from_millis(150),
                    Some(3),
                    names.len(),
                    lookup
                ),
                Some(4)
            );

            // Turkish 'ş' matches "Şablonlar" (index 5), and 'i' matches "İstanbul" (index 6).
            let t2 = t1 + Duration::from_secs(2);
            assert_eq!(ta.push_char('ş', t2, None, names.len(), lookup), Some(5));
            let t3 = t2 + Duration::from_secs(2);
            assert_eq!(ta.push_char('i', t3, None, names.len(), lookup), Some(6));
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
                dark_mode: true,
            };

            let result = run_shell_menu_command(&mut cmd, &payload);
            assert!(
                result.is_err(),
                "non-zero helper exit code must return a non-fatal error"
            );
        }
    }
}
