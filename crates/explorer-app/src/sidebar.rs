//! Left navigation sidebar: Quick Access with Fluent 2 colored icon badges & drag-to-drop targets,
//! Active Workspace Bookmarks, This PC drives with capacity bars, dedicated Linux (WSL) category,
//! separated Network & Network Locations tabs, and Recycle Bin shortcut.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use compact_str::CompactString;
use explorer_core::{Locale, TextKey, Workspace, format_bytes, tr};
use explorer_fs::{
    DriveInfo, DriveKind, Location, NetworkLocation, QuickAccessKind, WslDistro,
    known_quick_access_dirs, list_drives, list_network_locations, list_windows_pinned_folders,
    list_wsl_distros,
};
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, App, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px, relative, rgb, rgba,
};

use crate::file_list::DraggedEntries;
use crate::icons::{
    AppIcon, palette, quick_access_icon_and_color, render_icon, render_tinted_badge,
};
use crate::theme::FluentTheme;
use crate::workspaces_modal::workspace_app_icon;

type NavHandler = Rc<dyn Fn(Location, &mut Window, &mut App)>;
type UnpinHandler = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
type DropFilesHandler = Rc<dyn Fn(PathBuf, Vec<PathBuf>, bool, &mut Window, &mut App)>;
type PinFolderHandler = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;
type WorkspaceActionHandler = Rc<dyn Fn(&mut Window, &mut App)>;
type UnpinWsBookmarkHandler = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;

/// Background-collected Win32 sidebar metadata snapshot applied without blocking the UI thread.
#[derive(Debug, Clone, Default)]
pub struct SidebarRefreshSnapshot {
    pub quick_access: Vec<(QuickAccessKind, PathBuf)>,
    pub windows_pinned_folders: Vec<PathBuf>,
    pub local_drives: Vec<DriveInfo>,
    pub mapped_network_drives: Vec<DriveInfo>,
    pub discovered_network_locations: Vec<NetworkLocation>,
    pub wsl_distros: Vec<WslDistro>,
}

/// Collects Windows known folders, Windows Quick Access pinned folders, logical drives,
/// Windows Network Locations, and installed WSL Linux distributions (safe to call off-thread).
#[must_use]
pub fn collect_sidebar_snapshot() -> SidebarRefreshSnapshot {
    let quick_access = known_quick_access_dirs();
    let windows_pinned_folders = list_windows_pinned_folders();
    let all_drives = list_drives().unwrap_or_default();
    let mut local_drives = Vec::with_capacity(all_drives.len());
    let mut mapped_network_drives = Vec::new();
    for drive in all_drives {
        if drive.kind == DriveKind::Network {
            mapped_network_drives.push(drive);
        } else {
            local_drives.push(drive);
        }
    }
    let discovered_network_locations = list_network_locations();
    let wsl_distros = list_wsl_distros();
    SidebarRefreshSnapshot {
        quick_access,
        windows_pinned_folders,
        local_drives,
        mapped_network_drives,
        discovered_network_locations,
        wsl_distros,
    }
}

/// Cached sidebar directory, drive, pinned folder, Linux WSL, and Network Location metadata.
#[derive(Debug, Clone, Default)]
pub struct SidebarState {
    /// Known Windows user folders (`Desktop`, `Downloads`, `Documents`, etc.).
    pub quick_access: Vec<(QuickAccessKind, PathBuf)>,
    /// User-pinned local folders persisted in `ExplorerRS` settings.
    pub user_pinned_folders: Vec<PathBuf>,
    /// Windows Quick Access folders explicitly unpinned inside `ExplorerRS`.
    pub unpinned_windows_folders: Vec<PathBuf>,
    /// Cached Windows Quick Access pinned folders discovered via Shell.
    windows_pinned_folders: Vec<PathBuf>,
    /// Effective pinned folders shown under Quick Access (`user_pinned_folders` merged with
    /// Windows Quick Access pinned folders, excluding duplicates and explicitly unpinned items).
    pub pinned_folders: Vec<PathBuf>,
    /// Mounted local/removable/optical drives with volume labels and capacity stats.
    pub drives: Vec<DriveInfo>,
    /// Cached mapped network drives (`DRIVE_REMOTE`).
    mapped_network_drives: Vec<DriveInfo>,
    /// Cached Windows Network Locations discovered via Shell (`ComputerFolder` + `NetHood`).
    discovered_network_locations: Vec<NetworkLocation>,
    /// User-pinned UNC network shares (`\\server\share`).
    pub pinned_unc_shares: Vec<PathBuf>,
    /// Discovered Windows Network Locations merged with user-pinned UNC shares.
    pub network_locations: Vec<NetworkLocation>,
    /// Installed WSL Linux distributions discovered from Registry (`HKCU\...\Lxss`).
    pub wsl_distros: Vec<WslDistro>,
}

impl SidebarState {
    /// Initializes immediate local sidebar state (known folders, local drives, WSL distros, and
    /// persisted user pins) without blocking on slow Windows Shell network discovery.
    #[must_use]
    pub fn load_fast(
        pinned_folders: Vec<PathBuf>,
        pinned_unc_shares: Vec<PathBuf>,
        unpinned_windows_folders: Vec<PathBuf>,
    ) -> Self {
        let quick_access = known_quick_access_dirs();
        let all_drives = list_drives().unwrap_or_default();
        let mut local_drives = Vec::with_capacity(all_drives.len());
        let mut mapped_network_drives = Vec::new();
        for drive in all_drives {
            if drive.kind == DriveKind::Network {
                mapped_network_drives.push(drive);
            } else {
                local_drives.push(drive);
            }
        }
        let wsl_distros = list_wsl_distros();
        let mut state = Self {
            quick_access,
            user_pinned_folders: pinned_folders,
            unpinned_windows_folders,
            windows_pinned_folders: Vec::new(),
            pinned_folders: Vec::new(),
            drives: local_drives,
            mapped_network_drives,
            discovered_network_locations: Vec::new(),
            pinned_unc_shares,
            network_locations: Vec::new(),
            wsl_distros,
        };
        state.rebuild_effective_lists();
        state
    }

    /// Applies a freshly collected [`SidebarRefreshSnapshot`] and rebuilds derived sidebar lists.
    pub fn apply_snapshot(&mut self, snap: SidebarRefreshSnapshot) {
        self.quick_access = snap.quick_access;
        self.windows_pinned_folders = snap.windows_pinned_folders;
        self.drives = snap.local_drives;
        self.mapped_network_drives = snap.mapped_network_drives;
        self.discovered_network_locations = snap.discovered_network_locations;
        self.wsl_distros = snap.wsl_distros;
        self.rebuild_effective_lists();
    }

    /// Updates user-pinned local folders, UNC shares, and unpinned Windows pins in memory.
    pub fn set_pinned(
        &mut self,
        pinned_folders: Vec<PathBuf>,
        pinned_unc_shares: Vec<PathBuf>,
        unpinned_windows_folders: Vec<PathBuf>,
    ) {
        self.user_pinned_folders = pinned_folders;
        self.pinned_unc_shares = pinned_unc_shares;
        self.unpinned_windows_folders = unpinned_windows_folders;
        self.rebuild_effective_lists();
    }

    /// Removes `path` from the cached Windows Quick Access pinned list immediately on unpin.
    pub fn remove_windows_pinned(&mut self, path: &Path) {
        let key = normalize_pin_key(path);
        self.windows_pinned_folders
            .retain(|p| normalize_pin_key(p) != key);
        self.rebuild_effective_lists();
    }

    /// Returns `true` when `path` is currently pinned in Quick Access or pinned UNC shares.
    #[must_use]
    pub fn is_pinned_folder(&self, path: &Path) -> bool {
        let needle = normalize_pin_key(path);
        self.pinned_folders
            .iter()
            .chain(self.pinned_unc_shares.iter())
            .any(|p| normalize_pin_key(p) == needle)
    }

    /// Returns `true` when `path` matches one of the 6 built-in Quick Access known folders.
    #[must_use]
    pub fn is_standard_quick_access(&self, path: &Path) -> bool {
        let needle = normalize_pin_key(path);
        self.quick_access
            .iter()
            .any(|(_, p)| normalize_pin_key(p) == needle)
    }

    fn rebuild_effective_lists(&mut self) {
        let mut seen_qa: HashSet<String> = self
            .quick_access
            .iter()
            .map(|(_, p)| normalize_pin_key(p))
            .collect();
        let unpinned_set: HashSet<String> = self
            .unpinned_windows_folders
            .iter()
            .map(|p| normalize_pin_key(p))
            .collect();

        let mut merged_pins = Vec::new();
        for path in &self.user_pinned_folders {
            if seen_qa.insert(normalize_pin_key(path)) {
                merged_pins.push(path.clone());
            }
        }
        for path in &self.windows_pinned_folders {
            let key = normalize_pin_key(path);
            if !unpinned_set.contains(&key) && seen_qa.insert(key) {
                merged_pins.push(path.clone());
            }
        }
        self.pinned_folders = merged_pins;

        let mut network = self.discovered_network_locations.clone();
        let mut seen: HashSet<String> = network
            .iter()
            .map(|loc| loc.target.to_ascii_lowercase())
            .collect();

        for drive in &self.mapped_network_drives {
            let target = drive.root.to_string_lossy().into_owned();
            if seen.insert(target.to_ascii_lowercase()) {
                let short_root = target.trim_end_matches('\\');
                let name = if drive.label.is_empty() {
                    CompactString::from(short_root)
                } else {
                    CompactString::from(format!("{} ({short_root})", drive.label))
                };
                network.push(NetworkLocation {
                    name,
                    target,
                    is_fs_path: true,
                });
            }
        }

        for share in &self.pinned_unc_shares {
            let target = share.to_string_lossy().into_owned();
            if seen.insert(target.to_ascii_lowercase()) {
                network.push(NetworkLocation {
                    name: CompactString::from(target.as_str()),
                    target,
                    is_fs_path: true,
                });
            }
        }

        self.network_locations = network;
    }
}

/// Normalizes a filesystem path into a case-insensitive deduplication key for Quick Access pins.
#[must_use]
pub fn normalize_pin_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{}\\", trimmed.to_ascii_lowercase())
    } else {
        trimmed.to_ascii_lowercase()
    }
}

/// Maps a [`QuickAccessKind`] to its localized display label.
#[must_use]
pub const fn quick_access_label(kind: QuickAccessKind, locale: Locale) -> &'static str {
    let key = match kind {
        QuickAccessKind::Desktop => TextKey::Desktop,
        QuickAccessKind::Downloads => TextKey::Downloads,
        QuickAccessKind::Documents => TextKey::Documents,
        QuickAccessKind::Pictures => TextKey::Pictures,
        QuickAccessKind::Music => TextKey::Music,
        QuickAccessKind::Videos => TextKey::Videos,
    };
    tr(locale, key)
}

/// Sidebar navigation callback.
pub type SidebarNavCallback = Box<dyn Fn(Location, &mut Window, &mut App)>;
/// Sidebar folder-path callback (unpin, drag-pin, or workspace bookmark removal).
pub type SidebarPathCallback = Box<dyn Fn(PathBuf, &mut Window, &mut App)>;
/// Sidebar drag-and-drop transfer callback (`dst_dir`, `srcs`, `is_copy`).
pub type SidebarDropCallback = Box<dyn Fn(PathBuf, Vec<PathBuf>, bool, &mut Window, &mut App)>;
/// Parameterless sidebar action callback.
pub type SidebarActionCallback = Box<dyn Fn(&mut Window, &mut App)>;

/// Callbacks wired from [`render_sidebar`] to `ExplorerWindow`.
#[expect(
    clippy::struct_field_names,
    reason = "Callback fields consistently use on_* event naming"
)]
pub struct SidebarCallbacks {
    pub on_navigate: SidebarNavCallback,
    pub on_unpin: SidebarPathCallback,
    pub on_drop_to_folder: SidebarDropCallback,
    pub on_pin_dropped_folder: SidebarPathCallback,
    pub on_open_workspaces: SidebarActionCallback,
    pub on_unpin_workspace_bookmark: SidebarPathCallback,
}

/// Renders the fixed-width left navigation sidebar.
pub fn render_sidebar(
    state: &SidebarState,
    active_workspace: Option<&Workspace>,
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    cb: SidebarCallbacks,
) -> AnyElement {
    let on_nav: NavHandler = Rc::new(cb.on_navigate);
    let on_unpin_cb: UnpinHandler = Rc::new(cb.on_unpin);
    let on_drop_cb: DropFilesHandler = Rc::new(cb.on_drop_to_folder);
    let on_pin_drop_cb: PinFolderHandler = Rc::new(cb.on_pin_dropped_folder);
    let on_open_ws: WorkspaceActionHandler = Rc::new(cb.on_open_workspaces);
    let on_unpin_ws: UnpinWsBookmarkHandler = Rc::new(cb.on_unpin_workspace_bookmark);

    let mut top_sections = div()
        .w_full()
        .px(px(10.0))
        .py(px(10.0))
        .flex()
        .flex_col()
        .gap(px(2.0));

    if let Some(ws) = active_workspace {
        top_sections = render_workspace_bookmarks_section(
            top_sections,
            ws,
            current_location,
            theme,
            locale,
            &on_nav,
            &on_drop_cb,
            &on_open_ws,
            &on_unpin_ws,
        );
    }

    top_sections = render_quick_access_section(
        top_sections,
        &state.quick_access,
        &state.pinned_folders,
        current_location,
        theme,
        locale,
        &on_nav,
        &on_unpin_cb,
        &on_drop_cb,
        &on_pin_drop_cb,
    );
    top_sections = render_drives_section(
        top_sections,
        &state.drives,
        current_location,
        theme,
        locale,
        &on_nav,
        &on_drop_cb,
    );
    top_sections = render_linux_section(
        top_sections,
        &state.wsl_distros,
        current_location,
        theme,
        locale,
        &on_nav,
        &on_drop_cb,
    );
    top_sections = render_network_section(top_sections, current_location, theme, locale, &on_nav);
    top_sections = render_network_locations_section(
        top_sections,
        &state.network_locations,
        &state.pinned_unc_shares,
        current_location,
        theme,
        locale,
        &on_nav,
        &on_unpin_cb,
        &on_drop_cb,
    );

    div()
        .w(px(248.0))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .justify_between()
        .bg(theme.bg_chrome())
        .child(
            div()
                .id("sidebar-scroll")
                .flex_1()
                .w_full()
                .overflow_y_scroll()
                .child(top_sections),
        )
        .child(render_recycle_bin_footer(
            current_location,
            theme,
            locale,
            &on_nav,
        ))
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Workspace bookmarks section renders active workspace header and bookmarked folders with drop targets"
)]
fn render_workspace_bookmarks_section(
    mut container: gpui_kit::Div,
    ws: &Workspace,
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: &NavHandler,
    on_drop: &DropFilesHandler,
    on_open_ws: &WorkspaceActionHandler,
    on_unpin_ws: &UnpinWsBookmarkHandler,
) -> gpui_kit::Div {
    let open_cb = Rc::clone(on_open_ws);
    container = container.child(
        div()
            .id("sidebar-ws-header")
            .w_full()
            .px(px(10.0))
            .py(px(5.0))
            .mb(px(2.0))
            .rounded(px(7.0))
            .bg(rgba((ws.color << 8) | 0x22))
            .border_1()
            .border_color(rgba((ws.color << 8) | 0x48))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .on_click(move |_, w, cx| open_cb(w, cx))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(render_icon(workspace_app_icon(ws.icon), 13.0, ws.color))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .font_semibold()
                            .text_color(rgb(theme.text_primary))
                            .child(ws.name.clone()),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(ws.color))
                    .child(tr(locale, TextKey::WorkspaceActive)),
            ),
    );

    for (idx, path) in ws.pinned_folders.iter().enumerate() {
        let target = Location::Fs(path.clone());
        let is_active = *current_location == target;
        let nav_cb = Rc::clone(on_nav);
        let unpin_cb = Rc::clone(on_unpin_ws);
        let unpin_path = path.clone();
        let label = path.file_name().map_or_else(
            || path.to_string_lossy().into_owned(),
            |n| n.to_string_lossy().into_owned(),
        );

        let item = attach_folder_drop_target(
            sidebar_nav_item(
                ("ws-bm-item", idx),
                AppIcon::Folder,
                ws.color,
                label,
                is_active,
                theme,
            ),
            path.clone(),
            theme,
            on_drop,
        )
        .child(
            div()
                .id(("ws-bm-unpin", idx))
                .w(px(20.0))
                .h(px(20.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(theme.bg_card_hover()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, w, cx| {
                    cx.stop_propagation();
                    unpin_cb(unpin_path.clone(), w, cx);
                })
                .child(render_icon(AppIcon::Close, 10.0, theme.text_muted)),
        )
        .on_click(move |_, w, cx| nav_cb(target.clone(), w, cx));

        container = container.child(item);
    }

    container.child(sidebar_divider(theme))
}

#[expect(
    clippy::too_many_arguments,
    reason = "Quick Access section renders standard known folders plus pinned folders with drag-drop support"
)]
fn render_quick_access_section(
    mut container: gpui_kit::Div,
    quick_access: &[(QuickAccessKind, PathBuf)],
    pinned_folders: &[PathBuf],
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: &NavHandler,
    on_unpin: &UnpinHandler,
    on_drop: &DropFilesHandler,
    on_pin_drop: &PinFolderHandler,
) -> gpui_kit::Div {
    let pin_drop = Rc::clone(on_pin_drop);
    container = container.child(
        div()
            .id("qa-section-header")
            .px(px(10.0))
            .pt(px(2.0))
            .pb(px(6.0))
            .rounded(px(6.0))
            .text_xs()
            .font_semibold()
            .text_color(rgb(theme.text_muted))
            .drag_over::<DraggedEntries>(move |style, _, _, _| {
                style
                    .bg(theme.selection_bg())
                    .border_1()
                    .border_color(rgb(theme.accent))
            })
            .on_drop::<DraggedEntries>(move |dragged, window, cx| {
                for p in &dragged.paths {
                    if p.is_dir() {
                        pin_drop(p.clone(), window, cx);
                    }
                }
            })
            .child(tr(locale, TextKey::QuickAccess)),
    );

    for (idx, (kind, path)) in quick_access.iter().enumerate() {
        let target = Location::Fs(path.clone());
        let is_active = *current_location == target;
        let nav_cb = Rc::clone(on_nav);
        let label = quick_access_label(*kind, locale);
        let (icon, color) = quick_access_icon_and_color(*kind);

        let item = attach_folder_drop_target(
            sidebar_nav_item(("qa-item", idx), icon, color, label, is_active, theme),
            path.clone(),
            theme,
            on_drop,
        )
        .on_click(move |_, window, cx| {
            nav_cb(target.clone(), window, cx);
        });
        container = container.child(item);
    }

    for (idx, path) in pinned_folders.iter().enumerate() {
        let target = Location::Fs(path.clone());
        let is_active = *current_location == target;
        let nav_cb = Rc::clone(on_nav);
        let unpin_cb = Rc::clone(on_unpin);
        let unpin_path = path.clone();
        let label = path.file_name().map_or_else(
            || path.to_string_lossy().into_owned(),
            |n| n.to_string_lossy().into_owned(),
        );

        let item = attach_folder_drop_target(
            sidebar_nav_item(
                ("qa-pin-item", idx),
                AppIcon::Folder,
                palette::FOLDER,
                label,
                is_active,
                theme,
            ),
            path.clone(),
            theme,
            on_drop,
        )
        .child(
            div()
                .id(("qa-unpin-btn", idx))
                .w(px(20.0))
                .h(px(20.0))
                .rounded(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(theme.bg_card_hover()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    unpin_cb(unpin_path.clone(), window, cx);
                })
                .child(render_icon(AppIcon::Pin, 12.0, theme.accent)),
        )
        .on_click(move |_, window, cx| {
            nav_cb(target.clone(), window, cx);
        });
        container = container.child(item);
    }
    container
}

fn render_drives_section(
    mut container: gpui_kit::Div,
    drives: &[DriveInfo],
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: &NavHandler,
    on_drop: &DropFilesHandler,
) -> gpui_kit::Div {
    let this_pc_active = *current_location == Location::ThisPc;
    let nav_this_pc = Rc::clone(on_nav);
    container = container.child(sidebar_divider(theme)).child(
        sidebar_nav_item(
            ("sidebar-this-pc", 0),
            AppIcon::Pc,
            palette::THIS_PC,
            tr(locale, TextKey::ThisPc),
            this_pc_active,
            theme,
        )
        .on_click(move |_, window, cx| {
            nav_this_pc(Location::ThisPc, window, cx);
        }),
    );

    for (idx, drive) in drives.iter().enumerate() {
        container = container.child(render_drive_card(
            idx,
            drive,
            current_location,
            theme,
            locale,
            Rc::clone(on_nav),
            on_drop,
        ));
    }
    container
}

#[expect(
    clippy::too_many_lines,
    reason = "Sidebar drive card renders icon badge, percentage, usage bar, drop target, and free space subtitle"
)]
fn render_drive_card(
    idx: usize,
    drive: &DriveInfo,
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: NavHandler,
    on_drop: &DropFilesHandler,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let target = Location::Fs(drive.root.clone());
    let is_active = *current_location == target;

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

    let mut card = attach_folder_drop_target(
        div()
            .id(("drive-item", idx))
            .relative()
            .w_full()
            .mt(px(4.0))
            .pl(px(10.0))
            .pr(px(10.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .hover(|s| s.bg(theme.hover_bg()))
            .on_click(move |_, window, cx| {
                on_nav(target.clone(), window, cx);
            }),
        drive.root.clone(),
        theme,
        on_drop,
    );

    if is_active {
        card = card
            .bg(theme.selection_bg())
            .border_1()
            .border_color(theme.selection_border())
            .child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .top(px(10.0))
                    .bottom(px(10.0))
                    .w(px(3.0))
                    .rounded(px(2.0))
                    .bg(rgb(theme.accent)),
            );
    }

    card.child(render_tinted_badge(
        AppIcon::HardDrive,
        28.0,
        15.0,
        bar_color,
        theme.dwm_dark,
    ))
    .child(
        div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .font_medium()
                            .text_color(rgb(theme.text_primary))
                            .truncate()
                            .child(display_name),
                    )
                    .child(
                        div()
                            .text_xs()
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
                    .h(px(4.0))
                    .rounded(px(2.0))
                    .bg(rgb(theme.border))
                    .overflow_hidden()
                    .child(
                        div()
                            .h_full()
                            .w(relative(used_ratio))
                            .rounded(px(2.0))
                            .bg(rgb(bar_color)),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .truncate()
                    .child(subtitle),
            ),
    )
}

fn render_linux_section(
    mut container: gpui_kit::Div,
    distros: &[WslDistro],
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: &NavHandler,
    on_drop: &DropFilesHandler,
) -> gpui_kit::Div {
    let linux_active = *current_location == Location::Linux;
    let nav_linux = Rc::clone(on_nav);

    container = container.child(sidebar_divider(theme)).child(
        sidebar_nav_item(
            ("sidebar-linux", 0),
            AppIcon::Linux,
            palette::LINUX,
            tr(locale, TextKey::Linux),
            linux_active,
            theme,
        )
        .on_click(move |_, window, cx| {
            nav_linux(Location::Linux, window, cx);
        }),
    );

    for (idx, distro) in distros.iter().enumerate() {
        let target = Location::Fs(distro.unc_root.clone());
        let is_active = *current_location == target;
        let nav_cb = Rc::clone(on_nav);
        let item = attach_folder_drop_target(
            sidebar_nav_item(
                ("linux-distro-item", idx),
                AppIcon::Terminal,
                palette::LINUX,
                distro.name.to_string(),
                is_active,
                theme,
            ),
            distro.unc_root.clone(),
            theme,
            on_drop,
        )
        .on_click(move |_, window, cx| {
            nav_cb(target.clone(), window, cx);
        });
        container = container.child(item);
    }

    container
}

fn render_network_section(
    mut container: gpui_kit::Div,
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: &NavHandler,
) -> gpui_kit::Div {
    let network_root_loc = Location::Shell {
        parsing_name: "shell:NetworkPlacesFolder".to_owned(),
        display_name: CompactString::from(tr(locale, TextKey::Network)),
    };
    let network_root_active = *current_location == network_root_loc;
    let nav_net_root = Rc::clone(on_nav);

    container = container.child(sidebar_divider(theme)).child(
        sidebar_nav_item(
            ("net-root-item", 0),
            AppIcon::Network,
            palette::NETWORK,
            tr(locale, TextKey::Network),
            network_root_active,
            theme,
        )
        .on_click(move |_, window, cx| {
            nav_net_root(network_root_loc.clone(), window, cx);
        }),
    );
    container
}

#[expect(
    clippy::too_many_arguments,
    reason = "Separate Network Locations section renders dedicated tab plus mapped drives and shortcuts"
)]
fn render_network_locations_section(
    mut container: gpui_kit::Div,
    locations: &[NetworkLocation],
    pinned_unc_shares: &[PathBuf],
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: &NavHandler,
    on_unpin: &UnpinHandler,
    on_drop: &DropFilesHandler,
) -> gpui_kit::Div {
    let pinned_set: HashSet<String> = pinned_unc_shares
        .iter()
        .map(|p| normalize_pin_key(p))
        .collect();
    let net_locs_active = *current_location == Location::NetworkLocations;
    let nav_net_locs = Rc::clone(on_nav);

    container = container.child(sidebar_divider(theme)).child(
        sidebar_nav_item(
            ("sidebar-net-locations-tab", 0),
            AppIcon::Layers,
            palette::NETWORK,
            tr(locale, TextKey::NetworkLocations),
            net_locs_active,
            theme,
        )
        .on_click(move |_, window, cx| {
            nav_net_locs(Location::NetworkLocations, window, cx);
        }),
    );

    for (idx, loc) in locations.iter().enumerate() {
        if loc.is_fs_path {
            let fs_path = PathBuf::from(&loc.target);
            let is_user_pinned = pinned_set.contains(&normalize_pin_key(&fs_path));
            let target = Location::Fs(fs_path.clone());
            let is_active = *current_location == target;
            let nav_cb = Rc::clone(on_nav);

            let mut item = attach_folder_drop_target(
                sidebar_nav_item(
                    ("net-loc-item", idx),
                    AppIcon::Network,
                    palette::NETWORK,
                    loc.name.to_string(),
                    is_active,
                    theme,
                ),
                fs_path.clone(),
                theme,
                on_drop,
            );
            if is_user_pinned {
                let unpin_cb = Rc::clone(on_unpin);
                item = item.child(
                    div()
                        .id(("net-unpin-btn", idx))
                        .w(px(20.0))
                        .h(px(20.0))
                        .rounded(px(4.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.bg_card_hover()))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            unpin_cb(fs_path.clone(), window, cx);
                        })
                        .child(render_icon(AppIcon::Pin, 12.0, theme.accent)),
                );
            }
            container = container.child(item.on_click(move |_, window, cx| {
                nav_cb(target.clone(), window, cx);
            }));
        } else {
            let shell_loc = Location::Shell {
                parsing_name: loc.target.clone(),
                display_name: loc.name.clone(),
            };
            let is_active = *current_location == shell_loc;
            let nav_cb = Rc::clone(on_nav);
            container = container.child(
                sidebar_nav_item(
                    ("net-loc-item", idx),
                    AppIcon::Network,
                    palette::NETWORK,
                    loc.name.to_string(),
                    is_active,
                    theme,
                )
                .on_click(move |_, window, cx| {
                    nav_cb(shell_loc.clone(), window, cx);
                }),
            );
        }
    }
    container
}

fn attach_folder_drop_target(
    el: gpui_kit::Stateful<gpui_kit::Div>,
    dst_dir: PathBuf,
    theme: FluentTheme,
    on_drop: &DropFilesHandler,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let drop_cb = Rc::clone(on_drop);
    let drop_tint = if theme.dwm_dark {
        rgba(0x94A3_B84A)
    } else {
        rgba(0x6474_8B3D)
    };
    el.drag_over::<DraggedEntries>(move |style, _, _, _| {
        style
            .bg(drop_tint)
            .border_1()
            .border_color(rgb(theme.accent))
    })
    .on_drop::<DraggedEntries>(move |dragged, window, cx| {
        let is_copy = window.modifiers().control;
        drop_cb(dst_dir.clone(), dragged.paths.clone(), is_copy, window, cx);
    })
}

fn render_recycle_bin_footer(
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: &NavHandler,
) -> gpui_kit::Div {
    let recycle_loc = Location::Shell {
        parsing_name: "shell:RecycleBinFolder".to_owned(),
        display_name: CompactString::from(tr(locale, TextKey::RecycleBin)),
    };
    let is_active = *current_location == recycle_loc;
    let nav_cb = Rc::clone(on_nav);

    div()
        .w_full()
        .px(px(10.0))
        .py(px(8.0))
        .border_t_1()
        .border_color(rgb(theme.border_subtle))
        .child(
            sidebar_nav_item(
                ("sidebar-recycle-bin", 0),
                AppIcon::Recycle,
                palette::RECYCLE,
                tr(locale, TextKey::RecycleBin),
                is_active,
                theme,
            )
            .on_click(move |_, window, cx| {
                nav_cb(recycle_loc.clone(), window, cx);
            }),
        )
}

fn sidebar_divider(theme: FluentTheme) -> gpui_kit::Div {
    div()
        .w_full()
        .h(px(1.0))
        .my(px(7.0))
        .bg(rgb(theme.border_subtle))
}

fn sidebar_nav_item(
    id: (&'static str, usize),
    icon: AppIcon,
    icon_color: u32,
    label: impl Into<gpui_kit::SharedString>,
    is_active: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let mut el = div()
        .id(id)
        .relative()
        .w_full()
        .pl(px(10.0))
        .pr(px(10.0))
        .py(px(6.0))
        .rounded(px(7.0))
        .cursor_pointer()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .text_xs()
        .text_color(rgb(if is_active {
            theme.text_primary
        } else {
            theme.text_secondary
        }))
        .hover(|s| s.bg(theme.hover_bg()));

    if is_active {
        el = el
            .font_semibold()
            .bg(theme.selection_bg())
            .border_1()
            .border_color(theme.selection_border())
            .child(
                div()
                    .absolute()
                    .left(px(0.0))
                    .top(px(8.0))
                    .bottom(px(8.0))
                    .w(px(3.0))
                    .rounded(px(2.0))
                    .bg(rgb(theme.accent)),
            );
    }

    el.child(render_tinted_badge(
        icon,
        24.0,
        13.0,
        icon_color,
        theme.dwm_dark,
    ))
    .child(div().flex_1().min_w(px(0.0)).truncate().child(label.into()))
}
