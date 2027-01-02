//! Windows 11-style Fluent 2 floating context menu with dynamic Registry Shell tool discovery
//! (7-Zip, `WinRAR`, `RSCode`, VS Code, Visual Studio, Git Bash, Git GUI, Notepad++, `PowerToys`,
//! Microsoft Defender, etc.), `Shift + Right-Click` extended actions (`Open PowerShell here`,
//! `Run as different user`, custom Shift items), `New >` cascading submenu (`HKCR\.<ext>\ShellNew`),
//! user-customizable commands, and isolated `explorer-shell-helper.exe` dark-mode Properties &
//! classic Shell menu launchers.

use std::io::Write as _;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;

use explorer_core::{ContextMenuConfig, Locale, TextKey, tr};
use explorer_fs::{
    DiscoveredShellTool, ExtId, ExtInterner, discover_new_item_templates, discover_shell_tools,
    extract_exe_path_from_command, resolve_powershell_icon_spec, resolve_terminal_icon_spec,
};
use gpui_kit::{
    AnyElement, App, ImageSource, InteractiveElement, IntoElement, MouseButton, ObjectFit,
    ParentElement, Pixels, Point, RenderImage, Size, StatefulInteractiveElement, Styled,
    StyledImage, Window, deferred, div, img, px, rgb,
};
use serde::Serialize;

use crate::file_list::FileListRenderCaches;
use crate::icons::{AppIcon, palette, render_icon};
use crate::theme::FluentTheme;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

/// Built-in context menu item IDs configurable inside Settings -> `Context & New`.
pub const BUILTIN_MENU_ITEMS: &[(&str, TextKey, bool)] = &[
    ("builtin:open", TextKey::Open, false),
    ("builtin:run_as_admin", TextKey::RunAsAdmin, false),
    (
        "builtin:run_as_diff_user",
        TextKey::RunAsDifferentUser,
        true,
    ),
    ("builtin:open_new_tab", TextKey::OpenInNewTab, false),
    ("builtin:open_split_pane", TextKey::OpenInSplitPane, false),
    ("builtin:extract_here", TextKey::ExtractHere, false),
    ("builtin:copy_path", TextKey::CopyPath, false),
    ("builtin:create_shortcut", TextKey::CreateShortcut, false),
    ("builtin:pin_toggle", TextKey::PinToQuickAccess, false),
    ("builtin:undo", TextKey::UndoAction, false),
    ("builtin:open_terminal", TextKey::OpenInTerminal, false),
    ("builtin:open_powershell", TextKey::OpenPowerShellHere, true),
    ("builtin:new_submenu", TextKey::ContextMenuNew, false),
    ("builtin:ai_organize", TextKey::AiOrganizeWithAi, false),
    ("builtin:properties", TextKey::Properties, false),
    (
        "builtin:windows_shell_menu",
        TextKey::WindowsShellMenu,
        false,
    ),
];

/// Actions triggered from the Fluent 2 floating context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextMenuAction {
    Open,
    RunAsAdmin,
    RunAsDifferentUser,
    OpenInNewTab,
    OpenInSplitPane,
    OpenFileLocation,
    ExtractHere,
    CopyPath,
    CreateShortcut,
    Cut,
    Copy,
    Paste,
    Rename,
    Delete,
    DeletePermanent,
    RestoreItem,
    EmptyRecycleBin,
    Undo,
    PinToggle,
    OpenInTerminal,
    OpenInPowerShell,
    AiOrganize,
    ToggleNewSubmenu,
    CreateNewTemplate(String),
    CreateNewCustom { label: String, extension: String },
    RunDiscoveredTool(String),
    RunCustomCommand { command: String, args: String },
    Properties,
    WindowsShellMenu,
}

/// Floating GPUI context menu state.
#[derive(Debug, Clone)]
pub struct ContextMenuState {
    /// Window-relative anchor position where the menu was opened.
    pub position: Point<Pixels>,
    /// Index of the right-clicked entry, or `None` when right-clicking background space.
    pub target_index: Option<usize>,
    /// Whether `Shift` was held on right-click (enables extended Shift items).
    pub shift_held: bool,
    /// Whether the `New >` cascading submenu is expanded.
    pub new_submenu_open: bool,
}

/// JSON request payload sent to `explorer-shell-helper.exe` for classic Shell context menu.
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

/// JSON request payload sent to `explorer-shell-helper.exe --properties` for dark-mode native
/// Windows Properties dialogs.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ShellPropertiesRequestPayload {
    /// Owner window handle (`HWND` as `isize`).
    pub owner_hwnd: isize,
    /// Target filesystem paths to inspect in native Windows Properties.
    pub paths: Vec<PathBuf>,
    /// Whether the native Windows Properties dialog should render in Dark Mode.
    pub dark_mode: bool,
}

/// Executes a prepared `explorer-shell-helper` [`Command`] with `payload` piped to stdin.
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
    run_helper_json(cmd, &json)
}

fn run_helper_json(cmd: &mut Command, json: &str) -> Result<(), String> {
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

/// Executes `explorer-shell-helper.exe` synchronously (for background executors) to display the
/// classic Windows Shell context menu.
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

/// Launches `explorer-shell-helper.exe --properties` detached so the native Windows Properties
/// dialog opens immediately in Dark/Light mode without blocking `ExplorerRS`.
pub fn spawn_shell_properties_helper(
    payload: &ShellPropertiesRequestPayload,
) -> Result<(), String> {
    if payload.paths.is_empty() {
        return Err("empty properties path list".to_owned());
    }
    let helper_exe = resolve_shell_helper_path();
    let json = serde_json::to_string(payload)
        .map_err(|err| format!("failed to serialize properties request: {err}"))?;
    let mut child = Command::new(&helper_exe)
        .arg("--properties")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|err| format!("failed to spawn explorer-shell-helper --properties: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(json.as_bytes());
    }
    Ok(())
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

/// Opens `dir` in Windows Terminal (`wt.exe`) if installed, otherwise launches Command Prompt
/// (`cmd.exe /K`) — never PowerShell (PowerShell is launched explicitly via [`open_in_powershell`]).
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

    if let Err(err) = Command::new("cmd.exe")
        .arg("/K")
        .current_dir(target_dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
    {
        tracing::warn!(?err, path = %target_dir.display(), "failed to launch cmd.exe");
    }
}

/// Opens `dir` in PowerShell (`pwsh.exe` if installed, else `powershell.exe -NoExit`) for
/// `Shift + Right-Click` -> Open PowerShell here.
pub fn open_in_powershell(dir: &Path) {
    let target_dir = if dir.is_dir() {
        dir
    } else {
        dir.parent().unwrap_or(dir)
    };

    if Command::new("pwsh.exe")
        .arg("-NoExit")
        .current_dir(target_dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .is_ok()
    {
        return;
    }

    if let Err(err) = Command::new("powershell.exe")
        .arg("-NoExit")
        .current_dir(target_dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
    {
        tracing::warn!(?err, path = %target_dir.display(), "failed to launch PowerShell");
    }
}

/// Context state describing available actions, user customization config, and viewport bounds for
/// [`render_context_menu_overlay`].
#[expect(
    clippy::struct_excessive_bools,
    reason = "Context menu capability flags control Windows 11-style menu visibility"
)]
#[derive(Clone, Copy)]
pub struct ContextMenuProps<'a> {
    pub has_selection: bool,
    pub has_clipboard: bool,
    pub search_active: bool,
    pub is_folder_target: bool,
    pub is_fs_location: bool,
    pub can_run_as_admin: bool,
    pub can_undo: bool,
    pub can_split_pane: bool,
    pub is_archive_target: bool,
    pub is_archive_view: bool,
    pub is_recycle_bin: bool,
    pub pin_state: Option<bool>,
    pub config: &'a ContextMenuConfig,
    pub caches: &'a FileListRenderCaches,
    pub interner: &'a ExtInterner,
    pub viewport: Size<Pixels>,
}

fn tool_icon(tool: &DiscoveredShellTool, theme: FluentTheme) -> (AppIcon, u32) {
    match tool.icon_hint {
        "code" => (AppIcon::Code, palette::THIS_PC),
        "terminal" => (AppIcon::Terminal, palette::LINUX),
        "archive" => (AppIcon::Archive, palette::ARCHIVE),
        "shield" => (AppIcon::ShieldAlert, theme.accent),
        _ => (AppIcon::ExternalLink, theme.text_secondary),
    }
}

/// Renders the Windows 11-style floating GPUI context menu overlay with automatic viewport clamping,
/// dynamic Registry Shell tools, `Shift + Right-Click` extras, and `New >` cascading submenu.
#[expect(
    clippy::too_many_lines,
    reason = "Windows 11-style context menu builds quick-action bar, dynamic Shell items, Shift extras, New submenu, and viewport clamping"
)]
pub fn render_context_menu_overlay(
    menu: &ContextMenuState,
    props: ContextMenuProps<'_>,
    theme: FluentTheme,
    locale: Locale,
    on_action: impl Fn(ContextMenuAction, &mut Window, &mut App) + 'static,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_action = Rc::new(on_action);
    let on_dismiss = Rc::new(on_dismiss);
    let on_dismiss_bg = Rc::clone(&on_dismiss);
    let cfg = props.config;
    let shift = menu.shift_held;
    let has_target = menu.target_index.is_some();

    let allow =
        |id: &str, default_shift: bool| -> bool { cfg.should_show_item(id, default_shift, shift) };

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
                    on_act(action.clone(), window, cx);
                });
        }
        btn
    };

    let row_item = |id: gpui_kit::ElementId,
                    icon: AppIcon,
                    icon_color: u32,
                    native_icon: Option<Arc<RenderImage>>,
                    label: String,
                    action: ContextMenuAction,
                    enabled: bool,
                    danger: bool,
                    trailing_chevron: bool| {
        let on_act = Rc::clone(&on_action);
        let fg = if !enabled {
            theme.text_muted
        } else if danger {
            theme.danger
        } else {
            theme.text_primary
        };
        let ic = if enabled { icon_color } else { theme.border };
        let icon_el = if let Some(render_img) = native_icon {
            img(ImageSource::Render(render_img))
                .w(px(16.0))
                .h(px(16.0))
                .object_fit(ObjectFit::Contain)
                .flex_shrink_0()
                .into_any_element()
        } else {
            render_icon(icon, 14.0, ic).into_any_element()
        };
        let mut row = div()
            .id(id)
            .w_full()
            .px(px(10.0))
            .py(px(5.5))
            .rounded(px(6.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .text_xs()
            .text_color(rgb(fg))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(9.0))
                    .child(icon_el)
                    .child(div().flex_1().truncate().child(label)),
            );
        if trailing_chevron {
            row = row.child(render_icon(AppIcon::ChevronRight, 12.0, theme.text_muted));
        }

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
                    on_act(action.clone(), window, cx);
                });
        }
        row
    };

    let divider = || {
        div()
            .h(px(1.0))
            .w_full()
            .my(px(2.5))
            .bg(rgb(theme.border_subtle))
    };

    let mut row_count: usize = 0;
    let mut divider_count: usize = 0;
    let mut rows: Vec<AnyElement> = Vec::new();
    let mut new_row_index: usize = 0;

    if props.is_recycle_bin {
        if props.has_selection {
            rows.push(
                row_item(
                    "ctx-restore".into(),
                    AppIcon::Refresh,
                    theme.accent,
                    None,
                    tr(locale, TextKey::RestoreItem).to_owned(),
                    ContextMenuAction::RestoreItem,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
            rows.push(
                row_item(
                    "ctx-del-perm".into(),
                    AppIcon::Trash,
                    theme.danger,
                    None,
                    tr(locale, TextKey::RecycleBinDeletePermanent).to_owned(),
                    ContextMenuAction::DeletePermanent,
                    true,
                    true,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        rows.push(
            row_item(
                "ctx-empty-recycle".into(),
                AppIcon::Trash,
                theme.danger,
                None,
                tr(locale, TextKey::EmptyRecycleBin).to_owned(),
                ContextMenuAction::EmptyRecycleBin,
                true,
                true,
                false,
            )
            .into_any_element(),
        );
        row_count += 1;
        if props.has_selection {
            rows.push(divider().into_any_element());
            divider_count += 1;
            rows.push(
                row_item(
                    "ctx-props".into(),
                    AppIcon::Info,
                    theme.text_secondary,
                    None,
                    tr(locale, TextKey::Properties).to_owned(),
                    ContextMenuAction::Properties,
                    true,
                    false,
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

        if props.has_selection && allow("builtin:open", false) {
            rows.push(
                row_item(
                    "ctx-open".into(),
                    AppIcon::FolderOpen,
                    palette::FOLDER,
                    None,
                    tr(locale, TextKey::Open).to_owned(),
                    ContextMenuAction::Open,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.can_run_as_admin && allow("builtin:run_as_admin", false) {
            rows.push(
                row_item(
                    "ctx-run-admin".into(),
                    AppIcon::ShieldAlert,
                    theme.warning,
                    None,
                    tr(locale, TextKey::RunAsAdmin).to_owned(),
                    ContextMenuAction::RunAsAdmin,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.can_run_as_admin && allow("builtin:run_as_diff_user", true) {
            rows.push(
                row_item(
                    "ctx-run-diff-user".into(),
                    AppIcon::ShieldAlert,
                    theme.accent,
                    None,
                    tr(locale, TextKey::RunAsDifferentUser).to_owned(),
                    ContextMenuAction::RunAsDifferentUser,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.is_folder_target && has_target && allow("builtin:open_new_tab", false) {
            rows.push(
                row_item(
                    "ctx-open-tab".into(),
                    AppIcon::Plus,
                    theme.accent,
                    None,
                    tr(locale, TextKey::OpenInNewTab).to_owned(),
                    ContextMenuAction::OpenInNewTab,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.is_folder_target
            && has_target
            && props.can_split_pane
            && allow("builtin:open_split_pane", false)
        {
            rows.push(
                row_item(
                    "ctx-open-split".into(),
                    AppIcon::Columns,
                    theme.accent,
                    None,
                    tr(locale, TextKey::OpenInSplitPane).to_owned(),
                    ContextMenuAction::OpenInSplitPane,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.search_active && has_target {
            rows.push(
                row_item(
                    "ctx-open-location".into(),
                    AppIcon::ExternalLink,
                    theme.accent,
                    None,
                    tr(locale, TextKey::OpenFileLocation).to_owned(),
                    ContextMenuAction::OpenFileLocation,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.is_archive_target && allow("builtin:extract_here", false) {
            rows.push(
                row_item(
                    "ctx-extract-here".into(),
                    AppIcon::Archive,
                    palette::ARCHIVE,
                    None,
                    tr(locale, TextKey::ExtractHere).to_owned(),
                    ContextMenuAction::ExtractHere,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.has_selection && allow("builtin:copy_path", false) {
            rows.push(
                row_item(
                    "ctx-copy-path".into(),
                    AppIcon::Copy,
                    theme.text_secondary,
                    None,
                    tr(locale, TextKey::CopyPath).to_owned(),
                    ContextMenuAction::CopyPath,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.has_selection
            && props.is_fs_location
            && !props.is_archive_view
            && allow("builtin:create_shortcut", false)
        {
            rows.push(
                row_item(
                    "ctx-create-shortcut".into(),
                    AppIcon::ExternalLink,
                    theme.text_secondary,
                    None,
                    tr(locale, TextKey::CreateShortcut).to_owned(),
                    ContextMenuAction::CreateShortcut,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if let Some(is_pinned) = props.pin_state
            && allow("builtin:pin_toggle", false)
        {
            let (key, color) = if is_pinned {
                (TextKey::UnpinFromQuickAccess, theme.accent)
            } else {
                (TextKey::PinToQuickAccess, palette::FOLDER)
            };
            rows.push(
                row_item(
                    "ctx-pin-toggle".into(),
                    AppIcon::Pin,
                    color,
                    None,
                    tr(locale, key).to_owned(),
                    ContextMenuAction::PinToggle,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if !has_target && props.can_undo && allow("builtin:undo", false) {
            rows.push(
                row_item(
                    "ctx-undo".into(),
                    AppIcon::Refresh,
                    theme.accent,
                    None,
                    format!("{} (Ctrl+Z)", tr(locale, TextKey::UndoAction)),
                    ContextMenuAction::Undo,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }

        // Dynamic installed Windows Shell tools + User Custom Commands (with real native logos!)
        let mut ext_rows: Vec<AnyElement> = Vec::new();
        if props.is_fs_location {
            for (idx, tool) in discover_shell_tools().iter().enumerate() {
                if !tool.scope.matches(has_target, props.is_folder_target) {
                    continue;
                }
                if !allow(&tool.id, tool.shift_only) {
                    continue;
                }
                let (ic, color) = tool_icon(tool, theme);
                let native = tool
                    .icon_spec
                    .as_deref()
                    .and_then(|spec| props.caches.cached_menu_icon(spec));
                ext_rows.push(
                    row_item(
                        ("ctx-shell-tool", idx).into(),
                        ic,
                        color,
                        native,
                        tool.label.clone(),
                        ContextMenuAction::RunDiscoveredTool(tool.id.clone()),
                        true,
                        false,
                        false,
                    )
                    .into_any_element(),
                );
            }
            for (idx, custom) in cfg.custom_entries.iter().enumerate() {
                if !custom.enabled {
                    continue;
                }
                if custom.shift_only && !shift {
                    continue;
                }
                let native = extract_exe_path_from_command(&custom.command)
                    .and_then(|spec| props.caches.cached_menu_icon(&spec));
                ext_rows.push(
                    row_item(
                        ("ctx-custom-cmd", idx).into(),
                        AppIcon::Terminal,
                        theme.accent,
                        native,
                        custom.label.clone(),
                        ContextMenuAction::RunCustomCommand {
                            command: custom.command.clone(),
                            args: custom.args.clone(),
                        },
                        true,
                        false,
                        false,
                    )
                    .into_any_element(),
                );
            }
        }

        if !ext_rows.is_empty() {
            rows.push(divider().into_any_element());
            divider_count += 1;
            row_count += ext_rows.len();
            rows.extend(ext_rows);
        }

        rows.push(divider().into_any_element());
        divider_count += 1;

        if allow("builtin:open_terminal", false) {
            let native =
                resolve_terminal_icon_spec().and_then(|spec| props.caches.cached_menu_icon(spec));
            rows.push(
                row_item(
                    "ctx-term".into(),
                    AppIcon::Terminal,
                    theme.text_secondary,
                    native,
                    tr(locale, TextKey::OpenInTerminal).to_owned(),
                    ContextMenuAction::OpenInTerminal,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if allow("builtin:open_powershell", true) {
            let native =
                resolve_powershell_icon_spec().and_then(|spec| props.caches.cached_menu_icon(spec));
            rows.push(
                row_item(
                    "ctx-powershell".into(),
                    AppIcon::Terminal,
                    palette::THIS_PC,
                    native,
                    tr(locale, TextKey::OpenPowerShellHere).to_owned(),
                    ContextMenuAction::OpenInPowerShell,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if props.is_fs_location && !props.is_archive_view && allow("builtin:new_submenu", false) {
            new_row_index = row_count;
            rows.push(
                row_item(
                    "ctx-new-submenu".into(),
                    AppIcon::FolderPlus,
                    palette::FOLDER,
                    None,
                    tr(locale, TextKey::ContextMenuNew).to_owned(),
                    ContextMenuAction::ToggleNewSubmenu,
                    true,
                    false,
                    true,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if allow("builtin:ai_organize", false) {
            rows.push(
                row_item(
                    "ctx-ai".into(),
                    AppIcon::Sparkles,
                    palette::AI,
                    None,
                    tr(locale, TextKey::AiOrganizeWithAi).to_owned(),
                    ContextMenuAction::AiOrganize,
                    true,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }

        rows.push(divider().into_any_element());
        divider_count += 1;

        if allow("builtin:properties", false) {
            rows.push(
                row_item(
                    "ctx-props".into(),
                    AppIcon::Info,
                    theme.text_secondary,
                    None,
                    tr(locale, TextKey::Properties).to_owned(),
                    ContextMenuAction::Properties,
                    props.has_selection || props.is_fs_location,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
        if allow("builtin:windows_shell_menu", false) {
            rows.push(
                row_item(
                    "ctx-win-menu".into(),
                    AppIcon::Layers,
                    theme.text_secondary,
                    None,
                    tr(locale, TextKey::WindowsShellMenu).to_owned(),
                    ContextMenuAction::WindowsShellMenu,
                    props.has_selection,
                    false,
                    false,
                )
                .into_any_element(),
            );
            row_count += 1;
        }
    }

    let menu_w: f32 = 286.0;
    let quick_bar_h: f32 = if props.is_recycle_bin { 0.0 } else { 50.0 };
    let vp_w = f32::from(props.viewport.width).max(320.0);
    let vp_h = f32::from(props.viewport.height).max(240.0);
    let max_menu_h = (vp_h - 16.0).max(160.0);
    #[allow(clippy::cast_precision_loss)]
    let est_menu_h: f32 =
        (quick_bar_h + (row_count as f32) * 29.0 + (divider_count as f32) * 7.0 + 18.0)
            .min(max_menu_h);

    let clamped_x = f32::from(menu.position.x)
        .min((vp_w - menu_w - 8.0).max(8.0))
        .max(8.0);
    let raw_y = f32::from(menu.position.y);
    let clamped_y = if raw_y + est_menu_h + 8.0 > vp_h {
        (raw_y - est_menu_h)
            .max(8.0)
            .min((vp_h - est_menu_h - 8.0).max(8.0))
    } else {
        raw_y.max(8.0)
    };

    let mut panel = div()
        .id("context-menu-panel")
        .absolute()
        .left(px(clamped_x))
        .top(px(clamped_y))
        .w(px(menu_w))
        .max_h(px(max_menu_h))
        .overflow_y_scroll()
        .p(px(6.0))
        .flex()
        .flex_col()
        .gap(px(2.0))
        .rounded(px(10.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .shadow_lg()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());
    for el in rows {
        panel = panel.child(el);
    }

    let mut backdrop = div()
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
        .child(panel);

    // Optional `New >` cascading submenu rendered beside the main context menu panel.
    if menu.new_submenu_open && props.is_fs_location && !props.is_archive_view {
        let sub_w: f32 = 248.0;
        let sub_x = if clamped_x + menu_w + sub_w + 10.0 <= vp_w {
            clamped_x + menu_w + 4.0
        } else {
            (clamped_x - sub_w - 4.0).max(8.0)
        };
        #[allow(clippy::cast_precision_loss)]
        let raw_sub_y = clamped_y + quick_bar_h + (new_row_index as f32) * 26.0;
        let sub_max_h = (vp_h - 16.0).min(420.0);
        let sub_y = raw_sub_y.min((vp_h - sub_max_h - 8.0).max(8.0)).max(8.0);

        let mut sub_panel = div()
            .id("context-new-submenu-panel")
            .absolute()
            .left(px(sub_x))
            .top(px(sub_y))
            .w(px(sub_w))
            .max_h(px(sub_max_h))
            .overflow_y_scroll()
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .rounded(px(10.0))
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation());

        for (idx, tpl) in discover_new_item_templates().iter().enumerate() {
            if !cfg.is_new_template_enabled(&tpl.id) {
                continue;
            }
            let (ic, col, native) = if tpl.id == "new:folder" {
                (
                    AppIcon::Folder,
                    palette::FOLDER,
                    props.caches.cached_ext_icon(ExtId::NONE, true),
                )
            } else if tpl.id == "new:shortcut" {
                let ext_id = props.interner.intern("lnk");
                (
                    AppIcon::ExternalLink,
                    theme.accent,
                    props.caches.cached_ext_icon(ext_id, false),
                )
            } else {
                let clean = tpl.extension.trim_start_matches('.');
                let native = if clean.is_empty() {
                    None
                } else {
                    let ext_id = props.interner.intern(clean);
                    props.caches.cached_ext_icon(ext_id, false)
                };
                if tpl.extension == ".zip" {
                    (AppIcon::Archive, palette::ARCHIVE, native)
                } else {
                    (AppIcon::FileText, theme.text_secondary, native)
                }
            };
            let display_label = if tpl.id == "new:folder" {
                tr(locale, TextKey::NewFolder).to_owned()
            } else if tpl.extension.is_empty() {
                tpl.label.clone()
            } else {
                format!("{} ({})", tpl.label, tpl.extension)
            };
            sub_panel = sub_panel.child(row_item(
                ("ctx-new-tpl", idx).into(),
                ic,
                col,
                native,
                display_label,
                ContextMenuAction::CreateNewTemplate(tpl.id.clone()),
                true,
                false,
                false,
            ));
        }

        for (idx, custom_new) in cfg.custom_new_entries.iter().enumerate() {
            if !custom_new.enabled {
                continue;
            }
            let clean = custom_new.extension.trim_start_matches('.');
            let native = if clean.is_empty() {
                None
            } else {
                let ext_id = props.interner.intern(clean);
                props.caches.cached_ext_icon(ext_id, false)
            };
            let label = format!("{} ({})", custom_new.label, custom_new.extension);
            sub_panel = sub_panel.child(row_item(
                ("ctx-new-custom", idx).into(),
                AppIcon::FileText,
                theme.accent,
                native,
                label,
                ContextMenuAction::CreateNewCustom {
                    label: custom_new.label.clone(),
                    extension: custom_new.extension.clone(),
                },
                true,
                false,
                false,
            ));
        }

        backdrop = backdrop.child(sub_panel);
    }

    deferred(backdrop).with_priority(2).into_any_element()
}
