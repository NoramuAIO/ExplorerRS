//! Left navigation sidebar: Quick Access with Fluent 2 colored icon badges, This PC drives with
//! capacity bars, Pinned UNC shares, and Recycle Bin shortcut.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use compact_str::CompactString;
use explorer_core::{Locale, TextKey, format_bytes, tr};
use explorer_fs::{
    DriveInfo, DriveKind, Location, NetworkLocation, QuickAccessKind, known_quick_access_dirs,
    list_drives, list_network_locations, list_windows_pinned_folders,
};
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, App, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px, relative, rgb,
};

use crate::icons::{
    AppIcon, palette, quick_access_icon_and_color, render_icon, render_tinted_badge,
};
use crate::theme::FluentTheme;

type NavHandler = Rc<dyn Fn(Location, &mut Window, &mut App)>;
type UnpinHandler = Rc<dyn Fn(PathBuf, &mut Window, &mut App)>;

/// Background-collected Win32 sidebar metadata snapshot applied without blocking the UI thread.
#[derive(Debug, Clone, Default)]
pub struct SidebarRefreshSnapshot {
    pub quick_access: Vec<(QuickAccessKind, PathBuf)>,
    pub windows_pinned_folders: Vec<PathBuf>,
    pub local_drives: Vec<DriveInfo>,
    pub mapped_network_drives: Vec<DriveInfo>,
    pub discovered_network_locations: Vec<NetworkLocation>,
}

/// Collects Windows known folders, Windows Quick Access pinned folders, logical drives, and
/// Windows Network Locations (safe to call on a background worker thread).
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
    SidebarRefreshSnapshot {
        quick_access,
        windows_pinned_folders,
        local_drives,
        mapped_network_drives,
        discovered_network_locations,
    }
}

/// Cached sidebar directory, drive, pinned folder, and Windows Network Location metadata.
#[derive(Debug, Clone, Default)]
pub struct SidebarState {
    /// Known Windows user folders (`Desktop`, `Downloads`, `Documents`, etc.).
    pub quick_access: Vec<(QuickAccessKind, PathBuf)>,
    /// User-pinned local folders persisted in `ExplorerRS` settings.
    pub user_pinned_folders: Vec<PathBuf>,
    /// Cached Windows Quick Access pinned folders discovered via Shell.
    windows_pinned_folders: Vec<PathBuf>,
    /// Effective pinned folders shown under Quick Access (`user_pinned_folders` merged with
    /// Windows Quick Access pinned folders, excluding duplicates of standard known folders).
    pub pinned_folders: Vec<PathBuf>,
    /// Mounted local/removable/optical drives with volume labels and capacity stats.
    pub drives: Vec<DriveInfo>,
    /// Cached mapped network drives (`DRIVE_REMOTE`).
    mapped_network_drives: Vec<DriveInfo>,
    /// Cached Windows Network Locations discovered via Shell (`ComputerFolder` + `NetHood`).
    discovered_network_locations: Vec<NetworkLocation>,
    /// User-pinned UNC network shares (`\\server\share`).
    pub pinned_unc_shares: Vec<PathBuf>,
    /// Discovered Windows Network Locations (mapped network drives, `NetHood` shortcuts,
    /// media/network servers under `This PC`) merged with user-pinned UNC shares.
    pub network_locations: Vec<NetworkLocation>,
}

impl SidebarState {
    /// Initializes immediate local sidebar state (known folders, local drives, and persisted user
    /// pins) without blocking on slow Windows Shell network discovery; call [`Self::apply_snapshot`]
    /// from a background task to populate Windows Shell pins and Network Locations.
    #[must_use]
    pub fn load_fast(pinned_folders: Vec<PathBuf>, pinned_unc_shares: Vec<PathBuf>) -> Self {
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
        let mut state = Self {
            quick_access,
            user_pinned_folders: pinned_folders,
            windows_pinned_folders: Vec::new(),
            pinned_folders: Vec::new(),
            drives: local_drives,
            mapped_network_drives,
            discovered_network_locations: Vec::new(),
            pinned_unc_shares,
            network_locations: Vec::new(),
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
        self.rebuild_effective_lists();
    }

    /// Updates user-pinned local folders and UNC shares and immediately rebuilds sidebar lists in
    /// memory without performing any blocking Win32/Shell I/O on the UI thread.
    pub fn set_pinned(&mut self, pinned_folders: Vec<PathBuf>, pinned_unc_shares: Vec<PathBuf>) {
        self.user_pinned_folders = pinned_folders;
        self.pinned_unc_shares = pinned_unc_shares;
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

        let mut merged_pins = Vec::new();
        for path in self
            .user_pinned_folders
            .iter()
            .cloned()
            .chain(self.windows_pinned_folders.iter().cloned())
        {
            if seen_qa.insert(normalize_pin_key(&path)) {
                merged_pins.push(path);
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

/// Renders the fixed-width left navigation sidebar.
pub fn render_sidebar(
    state: &SidebarState,
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_navigate: impl Fn(Location, &mut Window, &mut App) + 'static,
    on_unpin: impl Fn(PathBuf, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_nav: NavHandler = Rc::new(on_navigate);
    let on_unpin_cb: UnpinHandler = Rc::new(on_unpin);

    let mut top_sections = div()
        .w_full()
        .px(px(10.0))
        .py(px(10.0))
        .flex()
        .flex_col()
        .gap(px(2.0));

    top_sections = render_quick_access_section(
        top_sections,
        &state.quick_access,
        &state.pinned_folders,
        current_location,
        theme,
        locale,
        &on_nav,
        &on_unpin_cb,
    );
    top_sections = render_drives_section(
        top_sections,
        &state.drives,
        current_location,
        theme,
        locale,
        &on_nav,
    );
    top_sections = render_network_locations_section(
        top_sections,
        &state.network_locations,
        &state.pinned_unc_shares,
        current_location,
        theme,
        locale,
        &on_nav,
        &on_unpin_cb,
    );

    div()
        .w(px(244.0))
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
    reason = "Quick Access section renders standard known folders plus user/Windows pinned folders"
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
) -> gpui_kit::Div {
    container = container.child(section_header(tr(locale, TextKey::QuickAccess), theme));
    for (idx, (kind, path)) in quick_access.iter().enumerate() {
        let target = Location::Fs(path.clone());
        let is_active = *current_location == target;
        let nav_cb = Rc::clone(on_nav);
        let label = quick_access_label(*kind, locale);
        let (icon, color) = quick_access_icon_and_color(*kind);

        container = container.child(
            sidebar_nav_item(("qa-item", idx), icon, color, label, is_active, theme).on_click(
                move |_, window, cx| {
                    nav_cb(target.clone(), window, cx);
                },
            ),
        );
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

        container = container.child(
            sidebar_nav_item(
                ("qa-pin-item", idx),
                AppIcon::Folder,
                palette::FOLDER,
                label,
                is_active,
                theme,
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
            }),
        );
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
) -> gpui_kit::Div {
    let this_pc_active = *current_location == Location::ThisPc;
    let nav_this_pc = Rc::clone(on_nav);
    container = container
        .child(
            div()
                .w_full()
                .h(px(1.0))
                .my(px(8.0))
                .bg(rgb(theme.border_subtle)),
        )
        .child(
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
        ));
    }
    container
}

#[expect(
    clippy::too_many_lines,
    reason = "Sidebar drive card renders icon badge, percentage, usage bar, and free space subtitle"
)]
fn render_drive_card(
    idx: usize,
    drive: &DriveInfo,
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: NavHandler,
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

    let mut card = div()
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
        });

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

#[expect(
    clippy::too_many_arguments,
    reason = "Network locations section renders discovered locations and unpin controls for pinned shares"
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
) -> gpui_kit::Div {
    let pinned_set: HashSet<String> = pinned_unc_shares
        .iter()
        .map(|p| normalize_pin_key(p))
        .collect();
    container = container
        .child(
            div()
                .w_full()
                .h(px(1.0))
                .my(px(8.0))
                .bg(rgb(theme.border_subtle)),
        )
        .child(section_header(tr(locale, TextKey::NetworkLocations), theme));

    let network_root_loc = Location::Shell {
        parsing_name: "shell:NetworkPlacesFolder".to_owned(),
        display_name: CompactString::from(tr(locale, TextKey::Network)),
    };
    let network_root_active = *current_location == network_root_loc;
    let nav_net_root = Rc::clone(on_nav);
    container = container.child(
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

    for (idx, loc) in locations.iter().enumerate() {
        if loc.is_fs_path {
            let fs_path = PathBuf::from(&loc.target);
            let is_user_pinned = pinned_set.contains(&normalize_pin_key(&fs_path));
            let target = Location::Fs(fs_path.clone());
            let is_active = *current_location == target;
            let nav_cb = Rc::clone(on_nav);

            let mut item = sidebar_nav_item(
                ("net-loc-item", idx),
                AppIcon::Network,
                palette::NETWORK,
                loc.name.to_string(),
                is_active,
                theme,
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

fn section_header(title: &'static str, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .px(px(10.0))
        .pt(px(2.0))
        .pb(px(6.0))
        .text_xs()
        .font_semibold()
        .text_color(rgb(theme.text_muted))
        .child(title)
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
    .child(div().flex_1().truncate().child(label.into()))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{SidebarState, normalize_pin_key};

    #[test]
    fn normalize_pin_key_folds_case_and_trailing_separators() {
        assert_eq!(
            normalize_pin_key(Path::new(r"F:\Yedek\")),
            normalize_pin_key(Path::new(r"f:\yedek"))
        );
        assert_eq!(
            normalize_pin_key(Path::new(r"C:\")),
            normalize_pin_key(Path::new("c:"))
        );
    }

    #[test]
    fn sidebar_tracks_user_pinned_folders_case_insensitively() {
        let mut state = SidebarState::default();
        state.set_pinned(vec![PathBuf::from(r"F:\Yedek")], Vec::new());
        assert!(state.is_pinned_folder(Path::new(r"f:\yedek\")));
        assert!(!state.is_pinned_folder(Path::new(r"F:\Other")));

        state.set_pinned(Vec::new(), Vec::new());
        assert!(!state.is_pinned_folder(Path::new(r"F:\Yedek")));
    }
}
