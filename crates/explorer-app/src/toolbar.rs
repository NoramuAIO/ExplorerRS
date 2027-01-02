//! Navigation toolbar, breadcrumb bar, editable address bar, and command bar.

use std::path::{Component, PathBuf, Prefix};

use compact_str::CompactString;
use explorer_core::{Locale, RightDrawer, TextKey, ViewMode, tr};
use explorer_fs::Location;
use gpui_kit::base::StyledExt;
use gpui_kit::component::Sizable;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{
    AnyElement, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, div, px, rgb,
};

use crate::icons::{AppIcon, location_icon_and_color, palette, render_icon};
use crate::theme::FluentTheme;

/// Single clickable segment inside the breadcrumb address bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreadcrumbSegment {
    /// Human-readable segment label.
    pub label: String,
    /// Target [`Location`] navigated to when this segment is clicked.
    pub location: Location,
}

/// Splits a [`Location`] into clickable [`BreadcrumbSegment`]s from `This PC` down to the leaf.
#[expect(
    clippy::too_many_lines,
    reason = "Handles ThisPc, Linux, NetworkLocations, Fs, Shell (including Windows Home), ZipArchive, and Remote breadcrumbs"
)]
#[must_use]
pub fn breadcrumb_segments(loc: &Location, locale: Locale) -> Vec<BreadcrumbSegment> {
    let mut segments = vec![BreadcrumbSegment {
        label: tr(locale, TextKey::ThisPc).to_owned(),
        location: Location::ThisPc,
    }];

    match loc {
        Location::ThisPc => segments,
        Location::Linux => {
            segments.push(BreadcrumbSegment {
                label: tr(locale, TextKey::Linux).to_owned(),
                location: Location::Linux,
            });
            segments
        }
        Location::NetworkLocations => {
            segments.push(BreadcrumbSegment {
                label: tr(locale, TextKey::NetworkLocations).to_owned(),
                location: Location::NetworkLocations,
            });
            segments
        }
        Location::Fs(path) => {
            push_fs_segments(path, &mut segments);
            segments
        }
        Location::Shell {
            parsing_name,
            display_name,
        } => {
            let lower = parsing_name.to_ascii_lowercase();
            let label = if lower.contains("f874310e-b6b7-47dc-bc84-b9e6b38f5903")
                || lower.contains("679f85cb-0220-4080-b29b-5540cc05aab6")
            {
                tr(locale, TextKey::WindowsHome).to_owned()
            } else {
                display_name.to_string()
            };
            segments.push(BreadcrumbSegment {
                label,
                location: loc.clone(),
            });
            segments
        }
        Location::Remote {
            scheme,
            host,
            port,
            username,
            path,
        } => {
            let root_label = if *port == scheme.default_port() {
                format!("{}://{host}", scheme.as_str())
            } else {
                format!("{}://{host}:{port}", scheme.as_str())
            };
            segments.push(BreadcrumbSegment {
                label: root_label,
                location: Location::Remote {
                    scheme: *scheme,
                    host: host.clone(),
                    port: *port,
                    username: username.clone(),
                    path: CompactString::const_new("/"),
                },
            });
            let mut acc = String::new();
            for part in path.split('/').filter(|p| !p.is_empty()) {
                acc.push('/');
                acc.push_str(part);
                segments.push(BreadcrumbSegment {
                    label: part.to_owned(),
                    location: Location::Remote {
                        scheme: *scheme,
                        host: host.clone(),
                        port: *port,
                        username: username.clone(),
                        path: CompactString::new(&acc),
                    },
                });
            }
            segments
        }
        Location::ZipArchive {
            archive_path,
            inner_dir,
        } => {
            push_fs_segments(archive_path, &mut segments);
            if let Some(last) = segments.last_mut() {
                last.location = Location::ZipArchive {
                    archive_path: archive_path.clone(),
                    inner_dir: CompactString::default(),
                };
            }
            let mut acc_inner = CompactString::default();
            for part in inner_dir.split(['/', '\\']).filter(|p| !p.is_empty()) {
                if !acc_inner.is_empty() {
                    acc_inner.push('/');
                }
                acc_inner.push_str(part);
                segments.push(BreadcrumbSegment {
                    label: part.to_owned(),
                    location: Location::ZipArchive {
                        archive_path: archive_path.clone(),
                        inner_dir: acc_inner.clone(),
                    },
                });
            }
            segments
        }
    }
}

fn push_fs_segments(path: &std::path::Path, segments: &mut Vec<BreadcrumbSegment>) {
    let mut acc = PathBuf::new();
    let mut comps = path.components().peekable();

    while let Some(comp) = comps.next() {
        match comp {
            Component::Prefix(prefix) => {
                acc.push(prefix.as_os_str());
                let is_unc = matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..));
                if matches!(comps.peek(), Some(Component::RootDir)) {
                    comps.next();
                    acc.push(std::path::MAIN_SEPARATOR_STR);
                } else if !is_unc {
                    acc.push(std::path::MAIN_SEPARATOR_STR);
                }
                let label = if is_unc {
                    prefix.as_os_str().to_string_lossy().into_owned()
                } else {
                    acc.to_string_lossy().into_owned()
                };
                segments.push(BreadcrumbSegment {
                    label,
                    location: Location::Fs(acc.clone()),
                });
            }
            Component::RootDir => {
                acc.push(comp.as_os_str());
                segments.push(BreadcrumbSegment {
                    label: acc.to_string_lossy().into_owned(),
                    location: Location::Fs(acc.clone()),
                });
            }
            Component::Normal(name) => {
                acc.push(name);
                segments.push(BreadcrumbSegment {
                    label: name.to_string_lossy().into_owned(),
                    location: Location::Fs(acc.clone()),
                });
            }
            Component::CurDir | Component::ParentDir => {}
        }
    }
}

/// Parses raw user text entered into the address bar into a [`Location`].
///
/// Supports `"This PC"` / `"Bu Bilgisayar"`, local Win32 paths (`C:\...`, `C:`), UNC network
/// shares (`\\server\share`), and `.zip` archive paths (`D:\bundle.zip\inner\dir`).
#[must_use]
pub fn parse_address_input(raw: &str) -> Location {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("this pc")
        || trimmed.eq_ignore_ascii_case("bu bilgisayar")
    {
        return Location::ThisPc;
    }
    if trimmed.eq_ignore_ascii_case("linux") || trimmed.eq_ignore_ascii_case("wsl") {
        return Location::Linux;
    }
    if trimmed.eq_ignore_ascii_case("network locations")
        || trimmed.eq_ignore_ascii_case("ağ konumları")
    {
        return Location::NetworkLocations;
    }
    if trimmed.eq_ignore_ascii_case("network")
        || trimmed.eq_ignore_ascii_case("ağ")
        || trimmed.eq_ignore_ascii_case("shell:networkplacesfolder")
    {
        return Location::Shell {
            parsing_name: "shell:NetworkPlacesFolder".to_owned(),
            display_name: CompactString::new(trimmed),
        };
    }
    if trimmed.eq_ignore_ascii_case("recycle bin")
        || trimmed.eq_ignore_ascii_case("geri dönüşüm kutusu")
        || trimmed.eq_ignore_ascii_case("shell:recyclebinfolder")
    {
        return Location::Shell {
            parsing_name: "shell:RecycleBinFolder".to_owned(),
            display_name: CompactString::new(trimmed),
        };
    }
    if let Some(parsed) = explorer_fs::parse_remote_url(trimmed) {
        if let Some(pass) = parsed.inline_password
            && let Location::Remote {
                scheme,
                ref host,
                port,
                ref username,
                ..
            } = parsed.location
        {
            let _ = explorer_fs::save_remote_password(
                scheme,
                host,
                port,
                username.as_deref().unwrap_or(""),
                &pass,
            );
        }
        return parsed.location;
    }
    if trimmed.starts_with("::") || trimmed.starts_with("shell:") {
        return Location::Shell {
            parsing_name: trimmed.to_owned(),
            display_name: CompactString::new(trimmed),
        };
    }

    let lower = trimmed.to_ascii_lowercase();
    for ext in [".zip", ".rar", ".7z", ".tar", ".tgz"] {
        for (idx, _) in lower.match_indices(ext) {
            let end = idx + ext.len();
            let at_boundary =
                end == trimmed.len() || matches!(trimmed.as_bytes().get(end), Some(b'\\' | b'/'));
            if at_boundary {
                let archive_part = &trimmed[..end];
                let rest = trimmed[end..]
                    .trim_start_matches(['\\', '/'])
                    .trim_end_matches(['\\', '/']);
                let inner_dir = if rest.is_empty() {
                    CompactString::default()
                } else {
                    CompactString::new(rest.replace('\\', "/"))
                };
                return Location::ZipArchive {
                    archive_path: normalize_fs_path(archive_part),
                    inner_dir,
                };
            }
        }
    }

    Location::Fs(normalize_fs_path(trimmed))
}

fn normalize_fs_path(raw: &str) -> PathBuf {
    let bytes = raw.as_bytes();
    if bytes.len() == 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        PathBuf::from(format!("{raw}\\"))
    } else {
        PathBuf::from(raw)
    }
}

/// Formats a [`Location`] for display inside the editable address bar input.
#[must_use]
pub fn location_display_string(loc: &Location, locale: Locale) -> String {
    match loc {
        Location::ThisPc => tr(locale, TextKey::ThisPc).to_owned(),
        Location::Linux => tr(locale, TextKey::Linux).to_owned(),
        Location::NetworkLocations => tr(locale, TextKey::NetworkLocations).to_owned(),
        Location::Fs(path) => path.to_string_lossy().into_owned(),
        Location::Shell {
            parsing_name,
            display_name,
        } => {
            let lower = parsing_name.to_ascii_lowercase();
            if lower.contains("f874310e-b6b7-47dc-bc84-b9e6b38f5903")
                || lower.contains("679f85cb-0220-4080-b29b-5540cc05aab6")
            {
                tr(locale, TextKey::WindowsHome).to_owned()
            } else {
                display_name.to_string()
            }
        }
        Location::Remote {
            scheme,
            host,
            port,
            username,
            path,
        } => explorer_fs::format_remote_uri(
            *scheme,
            host,
            *port,
            username.as_deref().unwrap_or(""),
            path,
        ),
        Location::ZipArchive {
            archive_path,
            inner_dir,
        } => {
            if inner_dir.is_empty() {
                archive_path.to_string_lossy().into_owned()
            } else {
                format!(
                    "{}\\{}",
                    archive_path.to_string_lossy(),
                    inner_dir.replace('/', "\\")
                )
            }
        }
    }
}

/// Scope selector for instant hybrid search.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum SearchScope {
    /// Search only within the currently active folder.
    #[default]
    ActiveFolder,
    /// Search across Quick Access and pinned folders.
    PinnedFolders,
}

impl SearchScope {
    /// Toggles between [`Self::ActiveFolder`] and [`Self::PinnedFolders`].
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::ActiveFolder => Self::PinnedFolders,
            Self::PinnedFolders => Self::ActiveFolder,
        }
    }
}

/// Callback invoked by parameterless toolbar buttons.
pub type ActionCallback = Box<dyn Fn(&mut gpui_kit::Window, &mut gpui_kit::App)>;
/// Callback invoked when a breadcrumb segment is clicked.
pub type NavigateCallback = Box<dyn Fn(Location, &mut gpui_kit::Window, &mut gpui_kit::App)>;
/// Callback invoked when a right-side drawer toggle is clicked.
pub type DrawerCallback = Box<dyn Fn(RightDrawer, &mut gpui_kit::Window, &mut gpui_kit::App)>;

/// Snapshot of toolbar state passed into [`render_toolbar`].
#[allow(clippy::struct_excessive_bools)]
pub struct ToolbarProps<'a> {
    pub theme: FluentTheme,
    pub locale: Locale,
    pub location: &'a Location,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub can_go_up: bool,
    pub address_editing: bool,
    pub address_input: &'a Entity<InputState>,
    pub search_input: &'a Entity<InputState>,
    #[expect(dead_code, reason = "Retained for hybrid search scope filtering")]
    pub search_scope: SearchScope,
    pub can_pin_location: bool,
    pub location_is_pinned: bool,
    pub has_selection: bool,
    pub has_clipboard: bool,
    pub view_mode: ViewMode,
    pub sort_dropdown_open: bool,
    pub pane_count: usize,
    pub max_panes: usize,
    pub preview_open: bool,
    pub ai_organizer_open: bool,
}

/// Callbacks triggered by toolbar controls.
pub struct ToolbarCallbacks {
    pub back: ActionCallback,
    pub forward: ActionCallback,
    pub up: ActionCallback,
    pub refresh: ActionCallback,
    pub navigate: NavigateCallback,
    pub begin_address_edit: ActionCallback,
    pub toggle_pin_location: ActionCallback,
    pub toggle_search_scope: ActionCallback,
    pub new_folder: ActionCallback,
    pub cut: ActionCallback,
    pub copy: ActionCallback,
    pub paste: ActionCallback,
    pub rename: ActionCallback,
    pub delete: ActionCallback,
    pub cycle_sort: ActionCallback,
    pub cycle_view: ActionCallback,
    pub add_split_pane: ActionCallback,
    pub toggle_drawer: DrawerCallback,
    pub open_settings: ActionCallback,
}

/// Renders the two-row navigation, breadcrumb/address, search, and command toolbar.
pub fn render_toolbar(props: &ToolbarProps<'_>, cb: ToolbarCallbacks) -> AnyElement {
    div()
        .w_full()
        .flex()
        .flex_col()
        .child(render_nav_row(
            props,
            cb.back,
            cb.forward,
            cb.up,
            cb.refresh,
            cb.navigate,
            cb.begin_address_edit,
            cb.toggle_pin_location,
            &cb.toggle_search_scope,
        ))
        .child(render_command_row(
            props,
            cb.new_folder,
            cb.cut,
            cb.copy,
            cb.paste,
            cb.rename,
            cb.delete,
            cb.cycle_sort,
            cb.cycle_view,
            cb.add_split_pane,
            cb.toggle_drawer,
            cb.open_settings,
        ))
        .into_any_element()
}

#[expect(
    clippy::too_many_arguments,
    reason = "Toolbar nav row callback parameters"
)]
fn render_nav_row(
    props: &ToolbarProps<'_>,
    back: ActionCallback,
    forward: ActionCallback,
    up: ActionCallback,
    refresh: ActionCallback,
    navigate: NavigateCallback,
    begin_address_edit: ActionCallback,
    toggle_pin_location: ActionCallback,
    toggle_search_scope: &ActionCallback,
) -> gpui_kit::Div {
    let theme = props.theme;
    let locale = props.locale;
    let _ = toggle_search_scope;
    let segments = breadcrumb_segments(props.location, locale);
    let search_placeholder = tr(locale, TextKey::SearchPlaceholder);
    let on_navigate = std::rc::Rc::new(navigate);
    let on_begin_edit = std::rc::Rc::new(begin_address_edit);
    let on_toggle_pin = std::rc::Rc::new(toggle_pin_location);

    let (loc_icon, loc_color) = location_icon_and_color(props.location);

    div()
        .h(px(46.0))
        .w_full()
        .px(px(12.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .bg(theme.bg_toolbar())
        .border_b_1()
        .border_color(rgb(theme.border_subtle))
        .child(nav_icon_btn(
            "nav-back",
            AppIcon::ArrowLeft,
            tr(locale, TextKey::Back),
            props.can_go_back,
            theme,
            move |w, cx| back(w, cx),
        ))
        .child(nav_icon_btn(
            "nav-forward",
            AppIcon::ArrowRight,
            tr(locale, TextKey::Forward),
            props.can_go_forward,
            theme,
            move |w, cx| forward(w, cx),
        ))
        .child(nav_icon_btn(
            "nav-up",
            AppIcon::ArrowUp,
            tr(locale, TextKey::Up),
            props.can_go_up,
            theme,
            move |w, cx| up(w, cx),
        ))
        .child(nav_icon_btn(
            "nav-refresh",
            AppIcon::Refresh,
            tr(locale, TextKey::Refresh),
            true,
            theme,
            move |w, cx| refresh(w, cx),
        ))
        .child(render_address_box(
            props.address_editing,
            props.address_input,
            segments,
            loc_icon,
            loc_color,
            false,
            props.location_is_pinned,
            theme,
            &on_navigate,
            on_begin_edit,
            std::rc::Rc::clone(&on_toggle_pin),
        ))
        .child(render_pin_folder_pill(
            props.can_pin_location,
            props.location_is_pinned,
            theme,
            locale,
            on_toggle_pin,
        ))
        .child(render_search_box(props.search_input, theme))
        .child(
            div()
                .id("search-hint-sr")
                .hidden()
                .child(search_placeholder),
        )
}

fn render_pin_folder_pill(
    can_pin: bool,
    is_pinned: bool,
    theme: FluentTheme,
    locale: Locale,
    on_toggle_pin: std::rc::Rc<ActionCallback>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let label = if is_pinned {
        tr(locale, TextKey::PinnedFolder)
    } else {
        tr(locale, TextKey::PinFolder)
    };
    let fg = if !can_pin {
        theme.text_muted
    } else if is_pinned {
        theme.accent
    } else {
        theme.text_secondary
    };
    let mut pill = div()
        .id("toolbar-pin-folder-pill")
        .h(px(32.0))
        .px(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .rounded(px(8.0))
        .border_1()
        .text_xs()
        .font_medium()
        .text_color(rgb(fg))
        .child(render_icon(AppIcon::Pin, 13.0, fg))
        .child(label);

    if can_pin {
        pill = pill.cursor_pointer().on_click(move |_, window, cx| {
            on_toggle_pin(window, cx);
        });
        if is_pinned {
            pill = pill
                .bg(theme.selection_bg())
                .border_color(theme.selection_border());
        } else {
            pill = pill
                .bg(theme.bg_input())
                .border_color(rgb(theme.border))
                .hover(|s| s.bg(theme.bg_card_hover()));
        }
    } else {
        pill = pill
            .bg(theme.bg_input())
            .border_color(rgb(theme.border_subtle))
            .opacity(0.55);
    }
    pill
}

fn render_search_box(search_input: &Entity<InputState>, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .w(px(230.0))
        .h(px(32.0))
        .px(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.0))
        .rounded(px(8.0))
        .bg(theme.bg_input())
        .border_1()
        .border_color(rgb(theme.border))
        .child(render_icon(AppIcon::Search, 14.0, theme.text_muted))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .flex()
                .items_center()
                .child(
                    Input::new(search_input)
                        .small()
                        .appearance(false)
                        .px(px(0.0))
                        .py(px(0.0))
                        .h_full()
                        .text_xs()
                        .text_color(rgb(theme.text_primary)),
                ),
        )
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Address bar renders location icon, editable input, breadcrumbs, and pin button"
)]
fn render_address_box(
    address_editing: bool,
    address_input: &Entity<InputState>,
    segments: Vec<BreadcrumbSegment>,
    loc_icon: AppIcon,
    loc_color: u32,
    can_pin_location: bool,
    location_is_pinned: bool,
    theme: FluentTheme,
    on_navigate: &std::rc::Rc<NavigateCallback>,
    on_begin_edit: std::rc::Rc<ActionCallback>,
    on_toggle_pin: std::rc::Rc<ActionCallback>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let address_box = div()
        .id("address-bar-container")
        .flex_1()
        .h(px(32.0))
        .px(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .rounded(px(8.0))
        .bg(theme.bg_input())
        .border_1()
        .border_color(rgb(if address_editing {
            theme.accent
        } else {
            theme.border
        }))
        .overflow_hidden()
        .child(
            div()
                .mr(px(4.0))
                .flex()
                .items_center()
                .child(render_icon(loc_icon, 15.0, loc_color)),
        );

    if address_editing {
        address_box.child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .flex()
                .items_center()
                .child(
                    Input::new(address_input)
                        .small()
                        .appearance(false)
                        .px(px(0.0))
                        .py(px(0.0))
                        .h_full()
                        .text_xs()
                        .text_color(rgb(theme.text_primary)),
                ),
        )
    } else {
        let seg_count = segments.len();
        let mut row = address_box.on_click(move |_, window, cx| {
            on_begin_edit(window, cx);
        });
        let mut crumb_row = div()
            .flex_1()
            .min_w(px(0.0))
            .overflow_hidden()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0));
        for (idx, seg) in segments.into_iter().enumerate() {
            if idx > 0 {
                crumb_row = crumb_row.child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .child(render_icon(AppIcon::ChevronRight, 13.0, theme.text_muted)),
                );
            }
            let is_leaf = idx + 1 == seg_count;
            let target = seg.location;
            let nav_cb = std::rc::Rc::clone(on_navigate);
            let mut seg_pill = div()
                .id(("breadcrumb-seg", idx))
                .flex_shrink_0()
                .px(px(7.0))
                .py(px(3.0))
                .rounded(px(5.0))
                .text_xs()
                .text_color(rgb(if is_leaf {
                    theme.text_primary
                } else {
                    theme.text_secondary
                }))
                .cursor_pointer()
                .hover(|s| s.bg(theme.bg_card_hover()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    nav_cb(target.clone(), window, cx);
                })
                .child(seg.label);
            if is_leaf {
                seg_pill = seg_pill.font_medium();
            }
            crumb_row = crumb_row.child(seg_pill);
        }
        row = row.child(crumb_row);
        if can_pin_location {
            let pin_color = if location_is_pinned {
                theme.accent
            } else {
                theme.text_muted
            };
            let mut pin_btn = div()
                .id("address-pin-btn")
                .w(px(24.0))
                .h(px(24.0))
                .flex_shrink_0()
                .rounded(px(5.0))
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
                    on_toggle_pin(window, cx);
                })
                .child(render_icon(AppIcon::Pin, 13.0, pin_color));
            if location_is_pinned {
                pin_btn = pin_btn
                    .bg(theme.selection_bg())
                    .border_1()
                    .border_color(theme.selection_border());
            }
            row = row.child(pin_btn);
        }
        row
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Command row wires each toolbar button callback"
)]
fn render_command_row(
    props: &ToolbarProps<'_>,
    new_folder: ActionCallback,
    cut: ActionCallback,
    copy: ActionCallback,
    paste: ActionCallback,
    rename: ActionCallback,
    delete: ActionCallback,
    cycle_sort: ActionCallback,
    cycle_view: ActionCallback,
    add_split_pane: ActionCallback,
    toggle_drawer: DrawerCallback,
    open_settings: ActionCallback,
) -> gpui_kit::Div {
    let theme = props.theme;
    let actions = render_command_actions(
        props,
        new_folder,
        cut,
        copy,
        paste,
        rename,
        delete,
        cycle_sort,
        cycle_view,
        add_split_pane,
    );
    div()
        .h(px(44.0))
        .w_full()
        .px(px(12.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .bg(theme.bg_toolbar())
        .border_b_1()
        .border_color(rgb(theme.border_subtle))
        .child(actions)
        .child(render_drawer_toggles(
            props.preview_open,
            props.ai_organizer_open,
            theme,
            props.locale,
            toggle_drawer,
            open_settings,
        ))
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Command bar action group wires each toolbar button callback"
)]
fn render_command_actions(
    props: &ToolbarProps<'_>,
    new_folder: ActionCallback,
    cut: ActionCallback,
    copy: ActionCallback,
    paste: ActionCallback,
    rename: ActionCallback,
    delete: ActionCallback,
    cycle_sort: ActionCallback,
    cycle_view: ActionCallback,
    add_split_pane: ActionCallback,
) -> gpui_kit::Div {
    let theme = props.theme;
    let locale = props.locale;
    let (view_icon, view_label) = match props.view_mode {
        ViewMode::Details => (AppIcon::LayoutList, tr(locale, TextKey::ViewDetails)),
        ViewMode::List => (AppIcon::List, tr(locale, TextKey::ViewList)),
        ViewMode::LargeIcons => (AppIcon::LayoutGrid, tr(locale, TextKey::ViewLargeIcons)),
    };

    let btn_new = div()
        .id("cmd-new")
        .h(px(30.0))
        .px(px(11.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .rounded(px(7.0))
        .bg(theme.bg_card())
        .border_1()
        .border_color(rgb(theme.border))
        .cursor_pointer()
        .text_xs()
        .font_medium()
        .text_color(rgb(theme.text_primary))
        .hover(|s| s.bg(theme.bg_card_hover()))
        .on_click(move |_, window, cx| new_folder(window, cx))
        .child(render_icon(AppIcon::FolderPlus, 15.0, palette::FOLDER))
        .child(tr(locale, TextKey::NewFolder));

    let mut btn_cut = cmd_icon_btn(
        "cmd-cut",
        AppIcon::Scissors,
        props.has_selection,
        false,
        theme,
    );
    if props.has_selection {
        btn_cut = btn_cut.on_click(move |_, window, cx| cut(window, cx));
    }

    let mut btn_copy = cmd_icon_btn("cmd-copy", AppIcon::Copy, props.has_selection, false, theme);
    if props.has_selection {
        btn_copy = btn_copy.on_click(move |_, window, cx| copy(window, cx));
    }

    let mut btn_paste = cmd_icon_btn(
        "cmd-paste",
        AppIcon::Clipboard,
        props.has_clipboard,
        false,
        theme,
    );
    if props.has_clipboard {
        btn_paste = btn_paste.on_click(move |_, window, cx| paste(window, cx));
    }

    let mut btn_rename = cmd_icon_btn(
        "cmd-rename",
        AppIcon::Pencil,
        props.has_selection,
        false,
        theme,
    );
    if props.has_selection {
        btn_rename = btn_rename.on_click(move |_, window, cx| rename(window, cx));
    }

    let mut btn_delete = cmd_icon_btn(
        "cmd-delete",
        AppIcon::Trash,
        props.has_selection,
        true,
        theme,
    );
    if props.has_selection {
        btn_delete = btn_delete.on_click(move |_, window, cx| delete(window, cx));
    }

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(btn_new)
        .child(cmd_divider(theme))
        .child(btn_cut)
        .child(btn_copy)
        .child(btn_paste)
        .child(btn_rename)
        .child(btn_delete)
        .child(cmd_divider(theme))
        .child(
            cmd_btn(
                "cmd-sort",
                AppIcon::ArrowUpDown,
                tr(locale, TextKey::Sort),
                true,
                props.sort_dropdown_open,
                theme,
            )
            .child(render_icon(
                AppIcon::ChevronDown,
                11.0,
                if props.sort_dropdown_open {
                    theme.accent
                } else {
                    theme.text_muted
                },
            ))
            .on_click(move |_, window, cx| {
                cycle_sort(window, cx);
            }),
        )
        .child(
            cmd_btn("cmd-view", view_icon, view_label, true, false, theme).on_click(
                move |_, window, cx| {
                    cycle_view(window, cx);
                },
            ),
        )
        .child(cmd_divider(theme))
        .child({
            let can_add = props.pane_count < props.max_panes;
            let split_active = props.pane_count > 1;
            let split_label = if split_active {
                format!(
                    "{} ({}/{})",
                    tr(locale, TextKey::SplitPane),
                    props.pane_count,
                    props.max_panes
                )
            } else {
                tr(locale, TextKey::SplitPane).to_owned()
            };
            let mut btn = cmd_btn(
                "cmd-split-pane",
                AppIcon::Columns,
                &split_label,
                can_add,
                split_active,
                theme,
            );
            if can_add {
                btn = btn.on_click(move |_, window, cx| {
                    add_split_pane(window, cx);
                });
            }
            btn
        })
}

fn cmd_divider(theme: FluentTheme) -> gpui_kit::Div {
    div()
        .w(px(1.0))
        .h(px(20.0))
        .mx(px(6.0))
        .bg(rgb(theme.border))
}

fn render_drawer_toggles(
    preview_open: bool,
    ai_organizer_open: bool,
    theme: FluentTheme,
    locale: Locale,
    toggle_drawer: DrawerCallback,
    open_settings: ActionCallback,
) -> gpui_kit::Div {
    let toggle_ai = std::rc::Rc::new(toggle_drawer);
    let toggle_preview = std::rc::Rc::clone(&toggle_ai);
    let ai_active = ai_organizer_open;
    let preview_active = preview_open;

    let ai_btn = div()
        .id("cmd-ai-organizer")
        .h(px(30.0))
        .px(px(12.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .rounded(px(7.0))
        .bg(theme.ai_pill_bg(ai_active))
        .border_1()
        .border_color(if ai_active {
            rgb(theme.accent)
        } else {
            theme.selection_border()
        })
        .cursor_pointer()
        .text_xs()
        .font_semibold()
        .text_color(rgb(if ai_active {
            theme.text_primary
        } else {
            palette::AI
        }))
        .hover(|s| s.bg(theme.ai_pill_bg(true)))
        .on_click(move |_, window, cx| {
            toggle_ai(RightDrawer::AiOrganizer, window, cx);
        })
        .child(render_icon(AppIcon::Sparkles, 14.0, palette::AI))
        .child(tr(locale, TextKey::AiOrganizer));

    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(ai_btn)
        .child(
            cmd_btn(
                "cmd-preview",
                AppIcon::PanelRight,
                tr(locale, TextKey::Preview),
                true,
                preview_active,
                theme,
            )
            .on_click(move |_, window, cx| {
                toggle_preview(RightDrawer::Preview, window, cx);
            }),
        )
        .child(
            div()
                .id("cmd-settings")
                .w(px(30.0))
                .h(px(30.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(7.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme.hover_bg()))
                .on_click(move |_, window, cx| {
                    open_settings(window, cx);
                })
                .child(render_icon(AppIcon::Settings, 15.0, theme.text_secondary)),
        )
}

fn nav_icon_btn(
    id: &'static str,
    icon: AppIcon,
    _label: &'static str,
    enabled: bool,
    theme: FluentTheme,
    on_click: impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let icon_color = if enabled {
        theme.text_primary
    } else {
        theme.border
    };
    let base = div()
        .id(id)
        .w(px(32.0))
        .h(px(32.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .child(render_icon(icon, 15.0, icon_color));

    if enabled {
        base.cursor_pointer()
            .hover(|s| s.bg(theme.hover_bg()))
            .on_click(move |_, window, cx| on_click(window, cx))
    } else {
        base
    }
}

fn cmd_icon_btn(
    id: &'static str,
    icon: AppIcon,
    enabled: bool,
    danger: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let icon_color = if !enabled {
        theme.border
    } else if danger {
        theme.danger
    } else {
        theme.text_secondary
    };
    let base = div()
        .id(id)
        .w(px(32.0))
        .h(px(30.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .child(render_icon(icon, 15.0, icon_color));

    if enabled {
        base.cursor_pointer().hover(move |s| {
            if danger {
                s.bg(theme.danger_hover_bg())
            } else {
                s.bg(theme.hover_bg())
            }
        })
    } else {
        base
    }
}

fn cmd_btn(
    id: &'static str,
    icon: AppIcon,
    label: &str,
    enabled: bool,
    active: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let label_owned = label.to_owned();
    let fg = if active {
        theme.accent
    } else if enabled {
        theme.text_primary
    } else {
        theme.text_muted
    };
    let mut el = div()
        .id(id)
        .h(px(30.0))
        .px(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .rounded(px(7.0))
        .text_xs()
        .font_medium()
        .text_color(rgb(fg))
        .child(render_icon(icon, 14.0, fg))
        .child(label_owned);

    if active {
        el = el
            .bg(theme.selection_bg())
            .border_1()
            .border_color(theme.selection_border());
    }
    if enabled {
        el = el.cursor_pointer().hover(|s| s.bg(theme.hover_bg()));
    }
    el
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use compact_str::CompactString;
    use explorer_core::Locale;
    use explorer_fs::Location;

    use super::{BreadcrumbSegment, breadcrumb_segments, parse_address_input};

    #[test]
    fn breadcrumb_segments_splits_nested_win32_and_zip_paths() {
        let fs_loc = Location::Fs(PathBuf::from(r"C:\Users\Mustafa\Projects"));
        let segments = breadcrumb_segments(&fs_loc, Locale::En);
        assert_eq!(
            segments,
            vec![
                BreadcrumbSegment {
                    label: "This PC".to_owned(),
                    location: Location::ThisPc,
                },
                BreadcrumbSegment {
                    label: r"C:\".to_owned(),
                    location: Location::Fs(PathBuf::from(r"C:\")),
                },
                BreadcrumbSegment {
                    label: "Users".to_owned(),
                    location: Location::Fs(PathBuf::from(r"C:\Users")),
                },
                BreadcrumbSegment {
                    label: "Mustafa".to_owned(),
                    location: Location::Fs(PathBuf::from(r"C:\Users\Mustafa")),
                },
                BreadcrumbSegment {
                    label: "Projects".to_owned(),
                    location: Location::Fs(PathBuf::from(r"C:\Users\Mustafa\Projects")),
                },
            ]
        );

        let archive_path = PathBuf::from(r"D:\Archives\backup.zip");
        let zip_loc = Location::ZipArchive {
            archive_path: archive_path.clone(),
            inner_dir: CompactString::new("src/utils"),
        };
        let zip_segments = breadcrumb_segments(&zip_loc, Locale::Tr);
        assert_eq!(
            zip_segments,
            vec![
                BreadcrumbSegment {
                    label: "Bu Bilgisayar".to_owned(),
                    location: Location::ThisPc,
                },
                BreadcrumbSegment {
                    label: r"D:\".to_owned(),
                    location: Location::Fs(PathBuf::from(r"D:\")),
                },
                BreadcrumbSegment {
                    label: "Archives".to_owned(),
                    location: Location::Fs(PathBuf::from(r"D:\Archives")),
                },
                BreadcrumbSegment {
                    label: "backup.zip".to_owned(),
                    location: Location::ZipArchive {
                        archive_path: archive_path.clone(),
                        inner_dir: CompactString::default(),
                    },
                },
                BreadcrumbSegment {
                    label: "src".to_owned(),
                    location: Location::ZipArchive {
                        archive_path: archive_path.clone(),
                        inner_dir: CompactString::new("src"),
                    },
                },
                BreadcrumbSegment {
                    label: "utils".to_owned(),
                    location: Location::ZipArchive {
                        archive_path,
                        inner_dir: CompactString::new("src/utils"),
                    },
                },
            ]
        );
    }

    #[test]
    fn parse_address_input_handles_unc_local_zip_and_localized_this_pc() {
        assert_eq!(parse_address_input("This PC"), Location::ThisPc);
        assert_eq!(parse_address_input("  bu bilgisayar  "), Location::ThisPc);
        assert_eq!(parse_address_input(""), Location::ThisPc);

        assert_eq!(
            parse_address_input(r"C:\Windows\System32"),
            Location::Fs(PathBuf::from(r"C:\Windows\System32"))
        );
        assert_eq!(
            parse_address_input("C:"),
            Location::Fs(PathBuf::from(r"C:\"))
        );
        assert_eq!(
            parse_address_input(r"\\nas-server\shared\docs"),
            Location::Fs(PathBuf::from(r"\\nas-server\shared\docs"))
        );

        assert_eq!(
            parse_address_input(r"D:\bundle.zip"),
            Location::ZipArchive {
                archive_path: PathBuf::from(r"D:\bundle.zip"),
                inner_dir: CompactString::default(),
            }
        );
        assert_eq!(
            parse_address_input(r"D:\bundle.zip\nested\folder"),
            Location::ZipArchive {
                archive_path: PathBuf::from(r"D:\bundle.zip"),
                inner_dir: CompactString::new("nested/folder"),
            }
        );
    }
}
