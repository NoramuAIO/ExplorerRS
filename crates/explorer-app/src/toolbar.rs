//! Navigation toolbar, breadcrumb bar, editable address bar, and command bar.

use std::path::{Component, PathBuf, Prefix};

use compact_str::CompactString;
use explorer_core::{Locale, RightDrawer, TextKey, ViewMode, tr};
use explorer_fs::Location;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{
    AnyElement, Entity, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, div, px, rgb,
};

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
#[must_use]
pub fn breadcrumb_segments(loc: &Location, locale: Locale) -> Vec<BreadcrumbSegment> {
    let mut segments = vec![BreadcrumbSegment {
        label: tr(locale, TextKey::ThisPc).to_owned(),
        location: Location::ThisPc,
    }];

    match loc {
        Location::ThisPc => segments,
        Location::Fs(path) => {
            push_fs_segments(path, &mut segments);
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

    let lower = trimmed.to_ascii_lowercase();
    for (idx, _) in lower.match_indices(".zip") {
        let end = idx + 4;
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
        Location::Fs(path) => path.to_string_lossy().into_owned(),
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
    pub search_scope: SearchScope,
    pub has_selection: bool,
    pub has_clipboard: bool,
    pub view_mode: ViewMode,
    pub right_drawer: RightDrawer,
}

/// Callbacks triggered by toolbar controls.
pub struct ToolbarCallbacks {
    pub back: ActionCallback,
    pub forward: ActionCallback,
    pub up: ActionCallback,
    pub refresh: ActionCallback,
    pub navigate: NavigateCallback,
    pub begin_address_edit: ActionCallback,
    pub toggle_search_scope: ActionCallback,
    pub new_folder: ActionCallback,
    pub cut: ActionCallback,
    pub copy: ActionCallback,
    pub paste: ActionCallback,
    pub rename: ActionCallback,
    pub delete: ActionCallback,
    pub cycle_sort: ActionCallback,
    pub cycle_view: ActionCallback,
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
            cb.toggle_search_scope,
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
    toggle_search_scope: ActionCallback,
) -> gpui_kit::Div {
    let theme = props.theme;
    let locale = props.locale;
    let segments = breadcrumb_segments(props.location, locale);
    let search_placeholder = tr(locale, TextKey::SearchPlaceholder);
    let scope_label = match props.search_scope {
        SearchScope::ActiveFolder => tr(locale, TextKey::SearchScopeActiveFolder),
        SearchScope::PinnedFolders => tr(locale, TextKey::SearchScopePinnedFolders),
    };
    let on_navigate = std::rc::Rc::new(navigate);
    let on_begin_edit = std::rc::Rc::new(begin_address_edit);
    let on_toggle_scope = std::rc::Rc::new(toggle_search_scope);

    div()
        .h(px(40.0))
        .w_full()
        .px(px(8.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .bg(theme.bg_chrome())
        .border_b_1()
        .border_color(rgb(theme.border))
        .child(nav_icon_btn(
            "nav-back",
            "←",
            tr(locale, TextKey::Back),
            props.can_go_back,
            theme,
            move |w, cx| back(w, cx),
        ))
        .child(nav_icon_btn(
            "nav-forward",
            "→",
            tr(locale, TextKey::Forward),
            props.can_go_forward,
            theme,
            move |w, cx| forward(w, cx),
        ))
        .child(nav_icon_btn(
            "nav-up",
            "↑",
            tr(locale, TextKey::Up),
            props.can_go_up,
            theme,
            move |w, cx| up(w, cx),
        ))
        .child(nav_icon_btn(
            "nav-refresh",
            "↻",
            tr(locale, TextKey::Refresh),
            true,
            theme,
            move |w, cx| refresh(w, cx),
        ))
        .child(render_address_box(
            props.address_editing,
            props.address_input,
            segments,
            theme,
            &on_navigate,
            on_begin_edit,
        ))
        .child(render_search_scope_pill(
            props.search_scope,
            theme,
            scope_label,
            on_toggle_scope,
        ))
        .child(
            div()
                .w(px(200.0))
                .h(px(28.0))
                .px(px(8.0))
                .flex()
                .items_center()
                .rounded(px(4.0))
                .bg(rgb(theme.surface))
                .border_1()
                .border_color(rgb(theme.border))
                .child(
                    div()
                        .w_full()
                        .child(Input::new(props.search_input).appearance(false)),
                ),
        )
        .child(
            div()
                .id("search-hint-sr")
                .hidden()
                .child(search_placeholder),
        )
}

fn render_search_scope_pill(
    scope: SearchScope,
    theme: FluentTheme,
    scope_label: &'static str,
    on_toggle_scope: std::rc::Rc<ActionCallback>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let is_pinned = scope == SearchScope::PinnedFolders;
    div()
        .id("search-scope-pill")
        .h(px(28.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .rounded(px(4.0))
        .bg(rgb(if is_pinned {
            theme.accent
        } else {
            theme.surface
        }))
        .border_1()
        .border_color(rgb(theme.border))
        .text_xs()
        .text_color(rgb(if is_pinned {
            0x00FF_FFFF
        } else {
            theme.text_primary
        }))
        .cursor_pointer()
        .hover(move |s| {
            if is_pinned {
                s
            } else {
                s.bg(rgb(theme.border))
            }
        })
        .on_click(move |_, window, cx| {
            on_toggle_scope(window, cx);
        })
        .child(scope_label)
}

fn render_address_box(
    address_editing: bool,
    address_input: &Entity<InputState>,
    segments: Vec<BreadcrumbSegment>,
    theme: FluentTheme,
    on_navigate: &std::rc::Rc<NavigateCallback>,
    on_begin_edit: std::rc::Rc<ActionCallback>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let address_box = div()
        .id("address-bar-container")
        .flex_1()
        .h(px(28.0))
        .px(px(8.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .rounded(px(4.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(if address_editing {
            theme.accent
        } else {
            theme.border
        }))
        .overflow_hidden();

    if address_editing {
        address_box.child(
            div()
                .w_full()
                .child(Input::new(address_input).appearance(false)),
        )
    } else {
        let mut row = address_box.on_click(move |_, window, cx| {
            on_begin_edit(window, cx);
        });
        for (idx, seg) in segments.into_iter().enumerate() {
            if idx > 0 {
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .px(px(2.0))
                        .child("›"),
                );
            }
            let target = seg.location;
            let nav_cb = std::rc::Rc::clone(on_navigate);
            row = row.child(
                div()
                    .id(("breadcrumb-seg", idx))
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(3.0))
                    .text_xs()
                    .text_color(rgb(theme.text_primary))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(theme.border)))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        nav_cb(target.clone(), window, cx);
                    })
                    .child(seg.label),
            );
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
    toggle_drawer: DrawerCallback,
    open_settings: ActionCallback,
) -> gpui_kit::Div {
    let theme = props.theme;
    let actions = render_command_actions(
        props, new_folder, cut, copy, paste, rename, delete, cycle_sort, cycle_view,
    );
    div()
        .h(px(36.0))
        .w_full()
        .px(px(8.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .bg(theme.bg_chrome())
        .border_b_1()
        .border_color(rgb(theme.border))
        .child(actions)
        .child(render_drawer_toggles(
            props.right_drawer,
            theme,
            props.locale,
            toggle_drawer,
            open_settings,
        ))
}

#[expect(
    clippy::too_many_arguments,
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
) -> gpui_kit::Div {
    let theme = props.theme;
    let locale = props.locale;
    let view_label = match props.view_mode {
        ViewMode::Details => tr(locale, TextKey::ViewDetails),
        ViewMode::List => tr(locale, TextKey::ViewList),
        ViewMode::LargeIcons => tr(locale, TextKey::ViewLargeIcons),
    };

    let btn_new = cmd_btn(
        "cmd-new",
        tr(locale, TextKey::NewFolder),
        true,
        false,
        theme,
    )
    .on_click(move |_, window, cx| new_folder(window, cx));

    let mut btn_cut = cmd_btn(
        "cmd-cut",
        tr(locale, TextKey::Cut),
        props.has_selection,
        false,
        theme,
    );
    if props.has_selection {
        btn_cut = btn_cut.on_click(move |_, window, cx| cut(window, cx));
    }

    let mut btn_copy = cmd_btn(
        "cmd-copy",
        tr(locale, TextKey::Copy),
        props.has_selection,
        false,
        theme,
    );
    if props.has_selection {
        btn_copy = btn_copy.on_click(move |_, window, cx| copy(window, cx));
    }

    let mut btn_paste = cmd_btn(
        "cmd-paste",
        tr(locale, TextKey::Paste),
        props.has_clipboard,
        false,
        theme,
    );
    if props.has_clipboard {
        btn_paste = btn_paste.on_click(move |_, window, cx| paste(window, cx));
    }

    let mut btn_rename = cmd_btn(
        "cmd-rename",
        tr(locale, TextKey::Rename),
        props.has_selection,
        false,
        theme,
    );
    if props.has_selection {
        btn_rename = btn_rename.on_click(move |_, window, cx| rename(window, cx));
    }

    let mut btn_delete = cmd_btn(
        "cmd-delete",
        tr(locale, TextKey::Delete),
        props.has_selection,
        false,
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
        .child(btn_cut)
        .child(btn_copy)
        .child(btn_paste)
        .child(btn_rename)
        .child(btn_delete)
        .child(
            div()
                .w(px(1.0))
                .h(px(18.0))
                .mx(px(4.0))
                .bg(rgb(theme.border)),
        )
        .child(
            cmd_btn("cmd-sort", tr(locale, TextKey::Sort), true, false, theme).on_click(
                move |_, window, cx| {
                    cycle_sort(window, cx);
                },
            ),
        )
        .child(
            cmd_btn("cmd-view", view_label, true, false, theme).on_click(move |_, window, cx| {
                cycle_view(window, cx);
            }),
        )
}

fn render_drawer_toggles(
    right_drawer: RightDrawer,
    theme: FluentTheme,
    locale: Locale,
    toggle_drawer: DrawerCallback,
    open_settings: ActionCallback,
) -> gpui_kit::Div {
    let toggle_ai = std::rc::Rc::new(toggle_drawer);
    let toggle_preview = std::rc::Rc::clone(&toggle_ai);
    let ai_label = format!("✨ {}", tr(locale, TextKey::AiOrganizer));
    let settings_label = format!("⚙ {}", tr(locale, TextKey::Settings));
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(
            cmd_btn(
                "cmd-ai-organizer",
                &ai_label,
                true,
                right_drawer == RightDrawer::AiOrganizer,
                theme,
            )
            .on_click(move |_, window, cx| {
                toggle_ai(RightDrawer::AiOrganizer, window, cx);
            }),
        )
        .child(
            cmd_btn(
                "cmd-preview",
                tr(locale, TextKey::Preview),
                true,
                right_drawer == RightDrawer::Preview,
                theme,
            )
            .on_click(move |_, window, cx| {
                toggle_preview(RightDrawer::Preview, window, cx);
            }),
        )
        .child(
            cmd_btn("cmd-settings", &settings_label, true, false, theme).on_click(
                move |_, window, cx| {
                    open_settings(window, cx);
                },
            ),
        )
}

fn nav_icon_btn(
    id: &'static str,
    glyph: &'static str,
    _label: &'static str,
    enabled: bool,
    theme: FluentTheme,
    on_click: impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let base = div()
        .id(id)
        .w(px(28.0))
        .h(px(28.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .text_sm()
        .text_color(rgb(if enabled {
            theme.text_primary
        } else {
            theme.text_muted
        }))
        .child(glyph);

    if enabled {
        base.cursor_pointer()
            .hover(|s| s.bg(rgb(theme.surface)))
            .on_click(move |_, window, cx| on_click(window, cx))
    } else {
        base
    }
}

fn cmd_btn(
    id: &'static str,
    label: &str,
    enabled: bool,
    active: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let label_owned = label.to_owned();
    let mut el = div()
        .id(id)
        .h(px(26.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .text_xs()
        .text_color(rgb(if active {
            theme.accent
        } else if enabled {
            theme.text_primary
        } else {
            theme.text_muted
        }))
        .child(label_owned);

    if active {
        el = el
            .bg(rgb(theme.surface))
            .border_1()
            .border_color(rgb(theme.accent));
    }
    if enabled {
        el = el.cursor_pointer().hover(|s| s.bg(rgb(theme.surface)));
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
