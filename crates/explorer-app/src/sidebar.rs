//! Left navigation sidebar: Quick Access, This PC drives with capacity bars, Pinned UNC shares,
//! and Recycle Bin shortcut.

use std::path::PathBuf;
use std::rc::Rc;

use explorer_core::{Locale, TextKey, format_bytes, tr};
use explorer_fs::{
    DriveInfo, Location, QuickAccessKind, known_quick_access_dirs, list_drives,
    open_system_recycle_bin,
};
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, Window, div, px, relative, rgb,
};

use crate::theme::FluentTheme;

type NavHandler = Rc<dyn Fn(Location, &mut Window, &mut App)>;

/// Cached sidebar directory and drive metadata.
#[derive(Debug, Clone, Default)]
pub struct SidebarState {
    /// Known Windows user folders (`Desktop`, `Downloads`, `Documents`, etc.).
    pub quick_access: Vec<(QuickAccessKind, PathBuf)>,
    /// Mounted logical drives with volume labels and capacity stats.
    pub drives: Vec<DriveInfo>,
    /// User-pinned UNC network shares (`\\server\share`).
    pub pinned_unc_shares: Vec<PathBuf>,
}

impl SidebarState {
    /// Queries Windows known folders and logical drives from `explorer-fs`.
    #[must_use]
    pub fn load(pinned_unc_shares: Vec<PathBuf>) -> Self {
        let mut state = Self {
            quick_access: Vec::new(),
            drives: Vec::new(),
            pinned_unc_shares,
        };
        state.refresh();
        state
    }

    /// Refreshes Quick Access folders and logical drive capacity information.
    pub fn refresh(&mut self) {
        self.quick_access = known_quick_access_dirs();
        self.drives = list_drives().unwrap_or_default();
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
) -> AnyElement {
    let on_nav: NavHandler = Rc::new(on_navigate);

    let mut top_sections = div().w_full().p(px(8.0)).flex().flex_col().gap(px(4.0));

    top_sections = render_quick_access_section(
        top_sections,
        &state.quick_access,
        current_location,
        theme,
        locale,
        &on_nav,
    );
    top_sections = render_drives_section(
        top_sections,
        &state.drives,
        current_location,
        theme,
        locale,
        &on_nav,
    );
    if !state.pinned_unc_shares.is_empty() {
        top_sections = render_unc_section(
            top_sections,
            &state.pinned_unc_shares,
            current_location,
            theme,
            locale,
            &on_nav,
        );
    }

    div()
        .w(px(220.0))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .justify_between()
        .bg(theme.bg_chrome())
        .border_r_1()
        .border_color(rgb(theme.border))
        .child(
            div()
                .id("sidebar-scroll")
                .flex_1()
                .w_full()
                .overflow_y_scroll()
                .child(top_sections),
        )
        .child(render_recycle_bin_footer(theme, locale))
        .into_any_element()
}

fn render_quick_access_section(
    mut container: gpui_kit::Div,
    quick_access: &[(QuickAccessKind, PathBuf)],
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: &NavHandler,
) -> gpui_kit::Div {
    container = container.child(section_header(tr(locale, TextKey::QuickAccess), theme));
    for (idx, (kind, path)) in quick_access.iter().enumerate() {
        let target = Location::Fs(path.clone());
        let is_active = *current_location == target;
        let nav_cb = Rc::clone(on_nav);
        let label = quick_access_label(*kind, locale);

        container = container.child(
            sidebar_item(("qa-item", idx), label, is_active, theme).on_click(
                move |_, window, cx| {
                    nav_cb(target.clone(), window, cx);
                },
            ),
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
    container = container.child(
        div()
            .id("sidebar-this-pc-header")
            .mt(px(8.0))
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(4.0))
            .cursor_pointer()
            .text_xs()
            .font_semibold()
            .text_color(rgb(if this_pc_active {
                theme.accent
            } else {
                theme.text_muted
            }))
            .bg(rgb(if this_pc_active {
                theme.surface
            } else {
                theme.background
            }))
            .hover(|s| s.bg(rgb(theme.surface)))
            .on_click(move |_, window, cx| {
                nav_this_pc(Location::ThisPc, window, cx);
            })
            .child(tr(locale, TextKey::ThisPc)),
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
    let bar_color = if used_ratio > 0.90 {
        0x00E8_1123
    } else {
        theme.accent
    };

    let free_text = format_bytes(drive.free_bytes, locale);
    let total_text = format_bytes(drive.total_bytes, locale);
    let subtitle = format!(
        "{free_text} {} / {total_text}",
        tr(locale, TextKey::DriveFree)
    );

    let mut card = div()
        .id(("drive-item", idx))
        .w_full()
        .px(px(8.0))
        .py(px(6.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .hover(|s| s.bg(rgb(theme.surface)))
        .on_click(move |_, window, cx| {
            on_nav(target.clone(), window, cx);
        })
        .child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_primary))
                .truncate()
                .child(display_name),
        )
        .child(
            div()
                .w_full()
                .h(px(4.0))
                .rounded(px(2.0))
                .bg(rgb(theme.border))
                .overflow_hidden()
                .child(div().h_full().w(relative(used_ratio)).bg(rgb(bar_color))),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_muted))
                .truncate()
                .child(subtitle),
        );

    if is_active {
        card = card
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border));
    }
    card
}

fn render_unc_section(
    mut container: gpui_kit::Div,
    pinned_unc_shares: &[PathBuf],
    current_location: &Location,
    theme: FluentTheme,
    locale: Locale,
    on_nav: &NavHandler,
) -> gpui_kit::Div {
    container = container.child(
        div()
            .mt(px(8.0))
            .child(section_header(tr(locale, TextKey::NetworkShares), theme)),
    );
    for (idx, share) in pinned_unc_shares.iter().enumerate() {
        let target = Location::Fs(share.clone());
        let is_active = *current_location == target;
        let nav_cb = Rc::clone(on_nav);
        let label = share.to_string_lossy().into_owned();

        container = container.child(
            sidebar_item(("unc-item", idx), label, is_active, theme).on_click(
                move |_, window, cx| {
                    nav_cb(target.clone(), window, cx);
                },
            ),
        );
    }
    container
}

fn render_recycle_bin_footer(theme: FluentTheme, locale: Locale) -> gpui_kit::Div {
    let recycle_label = format!("{} ↗", tr(locale, TextKey::RecycleBin));
    div()
        .w_full()
        .p(px(8.0))
        .border_t_1()
        .border_color(rgb(theme.border))
        .child(
            div()
                .id("sidebar-recycle-bin")
                .w_full()
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(4.0))
                .cursor_pointer()
                .text_xs()
                .text_color(rgb(theme.text_primary))
                .hover(|s| s.bg(rgb(theme.surface)))
                .on_click(|_, _, _| {
                    if let Err(err) = open_system_recycle_bin() {
                        tracing::warn!(?err, "failed to open system Recycle Bin");
                    }
                })
                .child(recycle_label),
        )
}

fn section_header(title: &'static str, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .px(px(8.0))
        .py(px(4.0))
        .text_xs()
        .font_semibold()
        .text_color(rgb(theme.text_muted))
        .child(title)
}

fn sidebar_item(
    id: (&'static str, usize),
    label: impl Into<gpui_kit::SharedString>,
    is_active: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let mut el = div()
        .id(id)
        .w_full()
        .px(px(8.0))
        .py(px(5.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .text_xs()
        .text_color(rgb(theme.text_primary))
        .truncate()
        .hover(|s| s.bg(rgb(theme.surface)))
        .child(label.into());

    if is_active {
        el = el
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.border));
    }
    el
}
