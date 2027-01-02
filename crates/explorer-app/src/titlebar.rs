//! Custom frameless Fluent 2 "Floating Pill" Mica Alt titlebar, draggable tab strip,
//! right-aligned Workspaces switcher capsule, redesigned Windows 11 hairline caption controls,
//! and dynamic global keybindings.

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{Arc, OnceLock};

use explorer_core::{
    Locale, ShortcutAction, TabId, TabState, TextKey, WorkspaceIcon, effective_shortcut_binding, tr,
};
use explorer_fs::Location;
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, App, AppContext, Context, InteractiveElement, IntoElement, KeyBinding, MouseButton,
    ParentElement, Render, RenderImage, StatefulInteractiveElement, Styled, Window,
    WindowControlArea, actions, div, img, px, rgb, rgba,
};
use image::{Frame, ImageBuffer, Rgba, imageops::FilterType};

use crate::icons::{AppIcon, location_icon_and_color, render_icon};
use crate::theme::FluentTheme;
use crate::workspaces_modal::workspace_app_icon;

actions!(
    explorer,
    [
        NewTab,
        CloseTab,
        NextTab,
        NewWindow,
        FocusAddressBar,
        FocusSearch,
        NavigateBack,
        NavigateForward,
        NavigateUp,
        Refresh,
        TogglePreview,
        ToggleAiOrganizer,
        SplitPane,
        CloseSplitPane,
        FocusNextPane,
        FocusPane1,
        FocusPane2,
        FocusPane3,
        FocusPane4,
        FocusPane5,
        FocusPane6,
        OpenWorkspaces,
        ResetZoom,
    ]
);

/// Callback invoked when a tab is activated or closed.
pub type TabCallback = Box<dyn Fn(TabId, &mut Window, &mut App)>;
/// Callback invoked when the new-tab or workspaces button is clicked.
pub type NewTabCallback = Box<dyn Fn(&mut Window, &mut App)>;
/// Callback invoked when a tab is dragged and dropped onto another slot (`from_index`, `to_index`).
pub type ReorderTabCallback = Box<dyn Fn(usize, usize, &mut Window, &mut App)>;

/// Optional active workspace pill displayed inside the titlebar chrome.
#[derive(Debug, Clone)]
pub struct ActiveWorkspaceBadge {
    /// Workspace name.
    pub name: String,
    /// Accent color (`0x00RR_GGBB`).
    pub color: u32,
    /// Workspace icon.
    pub icon: WorkspaceIcon,
}

/// Builds a dynamic GPUI [`KeyBinding`] honoring user shortcut overrides and falling back to
/// `shortcut.default_binding()` if a custom string cannot be parsed by GPUI.
pub(crate) fn dynamic_keybinding<A: gpui_kit::Action + Clone>(
    shortcut: ShortcutAction,
    overrides: &BTreeMap<String, String>,
    action: A,
    context: Option<&str>,
    cx: &App,
) -> KeyBinding {
    let keystrokes = effective_shortcut_binding(shortcut, overrides);
    let predicate = context
        .and_then(|ctx| gpui_kit::KeyBindingContextPredicate::parse(ctx).ok())
        .map(Rc::new);
    KeyBinding::load(
        keystrokes,
        Box::new(action.clone()),
        predicate,
        false,
        None,
        cx,
    )
    .unwrap_or_else(|_| KeyBinding::new(shortcut.default_binding(), action, context))
}

/// Registers global keyboard shortcuts for tabs, windows, navigation, drawers, and workspaces
/// using user overrides from `shortcuts` (falling back to built-in defaults).
pub fn register_keybindings(cx: &mut App, shortcuts: &BTreeMap<String, String>) {
    let bindings = [
        dynamic_keybinding(ShortcutAction::NewTab, shortcuts, NewTab, None, cx),
        dynamic_keybinding(ShortcutAction::CloseTab, shortcuts, CloseTab, None, cx),
        dynamic_keybinding(ShortcutAction::NextTab, shortcuts, NextTab, None, cx),
        dynamic_keybinding(ShortcutAction::NewWindow, shortcuts, NewWindow, None, cx),
        dynamic_keybinding(
            ShortcutAction::FocusAddressBar,
            shortcuts,
            FocusAddressBar,
            None,
            cx,
        ),
        KeyBinding::new("alt-d", FocusAddressBar, None),
        dynamic_keybinding(
            ShortcutAction::FocusSearch,
            shortcuts,
            FocusSearch,
            None,
            cx,
        ),
        dynamic_keybinding(
            ShortcutAction::NavigateBack,
            shortcuts,
            NavigateBack,
            None,
            cx,
        ),
        dynamic_keybinding(
            ShortcutAction::NavigateForward,
            shortcuts,
            NavigateForward,
            None,
            cx,
        ),
        dynamic_keybinding(ShortcutAction::NavigateUp, shortcuts, NavigateUp, None, cx),
        dynamic_keybinding(ShortcutAction::Refresh, shortcuts, Refresh, None, cx),
        KeyBinding::new("ctrl-r", Refresh, None),
        dynamic_keybinding(
            ShortcutAction::TogglePreview,
            shortcuts,
            TogglePreview,
            None,
            cx,
        ),
        dynamic_keybinding(
            ShortcutAction::ToggleAiOrganizer,
            shortcuts,
            ToggleAiOrganizer,
            None,
            cx,
        ),
        dynamic_keybinding(ShortcutAction::SplitPane, shortcuts, SplitPane, None, cx),
        KeyBinding::new("ctrl-shift-e", SplitPane, None),
        dynamic_keybinding(
            ShortcutAction::CloseSplitPane,
            shortcuts,
            CloseSplitPane,
            None,
            cx,
        ),
        dynamic_keybinding(
            ShortcutAction::FocusNextPane,
            shortcuts,
            FocusNextPane,
            None,
            cx,
        ),
        dynamic_keybinding(
            ShortcutAction::OpenWorkspaces,
            shortcuts,
            OpenWorkspaces,
            None,
            cx,
        ),
        KeyBinding::new("ctrl-0", ResetZoom, None),
        KeyBinding::new("alt-1", FocusPane1, None),
        KeyBinding::new("alt-2", FocusPane2, None),
        KeyBinding::new("alt-3", FocusPane3, None),
        KeyBinding::new("alt-4", FocusPane4, None),
        KeyBinding::new("alt-5", FocusPane5, None),
        KeyBinding::new("alt-6", FocusPane6, None),
    ];
    cx.bind_keys(bindings);
}

/// Derives a concise tab label from a [`Location`].
#[must_use]
pub fn tab_title(location: &Location, locale: Locale) -> String {
    match location {
        Location::ThisPc => tr(locale, TextKey::ThisPc).to_owned(),
        Location::Linux => tr(locale, TextKey::Linux).to_owned(),
        Location::NetworkLocations => tr(locale, TextKey::NetworkLocations).to_owned(),
        Location::Fs(path) => path
            .file_name()
            .filter(|name| !name.is_empty())
            .map_or_else(
                || path.to_string_lossy().into_owned(),
                |name| name.to_string_lossy().into_owned(),
            ),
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
            scheme, host, path, ..
        } => {
            if let Some(last) = path.split('/').rfind(|seg| !seg.is_empty()) {
                format!("{last} ({host})")
            } else {
                format!("{}://{host}", scheme.as_str())
            }
        }
        Location::ZipArchive {
            archive_path,
            inner_dir,
        } => {
            if let Some(last) = inner_dir
                .split(['/', '\\'])
                .rfind(|segment| !segment.is_empty())
            {
                return last.to_owned();
            }
            archive_path.file_name().map_or_else(
                || archive_path.to_string_lossy().into_owned(),
                |name| name.to_string_lossy().into_owned(),
            )
        }
    }
}

/// Drag payload carried while reordering tabs on the titlebar tab strip.
#[derive(Clone)]
struct DraggedTab {
    from_index: usize,
    title: String,
    icon: AppIcon,
    icon_color: u32,
    theme: FluentTheme,
}

/// Floating ghost tab pill rendered under the pointer during a tab drag gesture.
struct DraggedTabView(DraggedTab);

impl Render for DraggedTabView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let d = &self.0;
        div()
            .h(px(30.0))
            .min_w(px(124.0))
            .max_w(px(210.0))
            .px(px(10.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.0))
            .rounded(px(8.0))
            .bg(rgb(d.theme.surface))
            .border_1()
            .border_color(rgb(d.theme.accent))
            .shadow_lg()
            .text_xs()
            .font_medium()
            .text_color(rgb(d.theme.text_primary))
            .child(render_icon(d.icon, 14.0, d.icon_color))
            .child(div().flex_1().truncate().child(d.title.clone()))
    }
}

/// Callbacks triggered by the titlebar tab strip.
pub struct TitlebarCallbacks {
    pub activate: TabCallback,
    pub close: TabCallback,
    pub create: NewTabCallback,
    pub reorder: ReorderTabCallback,
    pub open_workspaces: NewTabCallback,
}

/// Renders the redesigned Fluent 2 "Floating Pill" Mica Alt titlebar:
/// - Left: framed app emblem, hairline divider, vertically centered floating-pill tabs, and `+`
/// - Middle: flexible native Win32 drag & double-click maximize region
/// - Right: refined Workspaces switcher pill, hairline divider, and sleek hairline caption buttons
#[expect(
    clippy::too_many_lines,
    reason = "Titlebar composes brand badge, floating-pill tab strip, drag area, workspace pill, and caption controls"
)]
pub fn render_titlebar(
    tabs: &[TabState],
    active_tab_index: usize,
    active_workspace: Option<&ActiveWorkspaceBadge>,
    theme: FluentTheme,
    locale: Locale,
    window: &Window,
    cb: TitlebarCallbacks,
) -> AnyElement {
    let on_activate = Rc::new(cb.activate);
    let on_close = Rc::new(cb.close);
    let on_new = Rc::new(cb.create);
    let on_reorder = Rc::new(cb.reorder);
    let on_ws = Rc::new(cb.open_workspaces);

    // Left: App emblem + hairline divider + floating pill tabs + new-tab button
    let mut left_cluster = div()
        .h_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .pl(px(10.0))
        .min_w(px(0.0));

    if let Some(logo) = app_logo_image() {
        left_cluster = left_cluster
            .child(
                div()
                    .id("titlebar-brand-badge")
                    .w(px(28.0))
                    .h(px(28.0))
                    .flex_shrink_0()
                    .rounded(px(7.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border_subtle))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(img(logo).w(px(19.0)).h(px(19.0)).rounded(px(3.0))),
            )
            .child(titlebar_divider(theme));
    }

    let tab_count = tabs.len();
    for (idx, tab) in tabs.iter().enumerate() {
        let is_active = idx == active_tab_index;
        let show_leading_sep = idx > 0 && !is_active && idx.saturating_sub(1) != active_tab_index;
        if show_leading_sep {
            left_cluster = left_cluster.child(
                div()
                    .w(px(1.0))
                    .h(px(14.0))
                    .flex_shrink_0()
                    .bg(rgb(theme.border_subtle)),
            );
        }

        left_cluster = left_cluster.child(render_floating_tab(
            tab,
            idx,
            is_active,
            tab_count > 1,
            theme,
            locale,
            Rc::clone(&on_activate),
            Rc::clone(&on_close),
            Rc::clone(&on_reorder),
        ));
    }

    let last_slot = tabs.len().saturating_sub(1);
    let on_reorder_end = Rc::clone(&on_reorder);
    left_cluster = left_cluster.child(
        div()
            .id("tab-new-btn")
            .group("tab-new-btn")
            .w(px(28.0))
            .h(px(28.0))
            .ml(px(2.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(7.0))
            .border_1()
            .border_color(rgba(0x0000_0000))
            .cursor_pointer()
            .hover(move |s| {
                s.bg(theme.bg_card_hover())
                    .border_color(rgb(theme.border_subtle))
            })
            .drag_over::<DraggedTab>(move |style, dragged, _, _| {
                if dragged.from_index == last_slot {
                    style
                } else {
                    style.border_l_2().border_color(rgb(theme.accent))
                }
            })
            .on_drop::<DraggedTab>(move |dragged, window, cx| {
                if dragged.from_index != last_slot {
                    on_reorder_end(dragged.from_index, last_slot, window, cx);
                }
            })
            .on_click(move |_, window, cx| {
                on_new(window, cx);
            })
            .child(
                render_icon(AppIcon::Plus, 14.0, theme.text_secondary)
                    .group_hover("tab-new-btn", move |s| {
                        s.text_color(rgb(theme.text_primary))
                    }),
            ),
    );

    // Middle: Native drag & double-click maximize region
    let drag_region = div()
        .id("titlebar-drag-region")
        .flex_1()
        .min_w(px(36.0))
        .h_full()
        .window_control_area(WindowControlArea::Drag)
        .on_mouse_down(MouseButton::Left, |event, window, _| {
            if event.click_count == 2 {
                window.zoom_window();
            }
        });

    // Right: Optional Admin badge + Refined Workspaces switcher capsule + hairline divider + redesigned caption buttons
    let mut right_cluster = div()
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .pr(px(8.0));
    if explorer_fs::is_process_elevated() {
        right_cluster = right_cluster.child(
            div()
                .px(px(7.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .bg(rgba((theme.warning << 8) | 0x26))
                .border_1()
                .border_color(rgba((theme.warning << 8) | 0x5A))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .text_xs()
                .font_semibold()
                .text_color(rgb(theme.warning))
                .child(render_icon(AppIcon::ShieldAlert, 11.0, theme.warning))
                .child(tr(locale, TextKey::AdminBadge)),
        );
    }
    right_cluster = right_cluster
        .child(render_workspace_pill(
            active_workspace,
            theme,
            locale,
            on_ws,
        ))
        .child(titlebar_divider(theme))
        .child(render_window_controls(window.is_maximized(), theme));

    div()
        .h(px(44.0))
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .bg(theme.bg_chrome())
        .border_b_1()
        .border_color(rgb(theme.border_subtle))
        .child(left_cluster)
        .child(drag_region)
        .child(right_cluster)
        .into_any_element()
}

fn titlebar_divider(theme: FluentTheme) -> gpui_kit::Div {
    div()
        .w(px(1.0))
        .h(px(16.0))
        .mx(px(3.0))
        .flex_shrink_0()
        .bg(rgb(theme.border))
}

fn render_workspace_pill(
    active_workspace: Option<&ActiveWorkspaceBadge>,
    theme: FluentTheme,
    locale: Locale,
    on_ws: Rc<NewTabCallback>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let (ws_label, ws_icon, ws_color, ws_is_active) = if let Some(ws) = active_workspace {
        (ws.name.clone(), workspace_app_icon(ws.icon), ws.color, true)
    } else {
        (
            tr(locale, TextKey::Workspaces).to_owned(),
            AppIcon::Layers,
            theme.accent,
            false,
        )
    };

    let mut pill = div()
        .id("titlebar-workspace-pill")
        .h(px(28.0))
        .max_w(px(164.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .border_1()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .cursor_pointer()
        .text_xs()
        .font_medium()
        .on_click(move |_, window, cx| on_ws(window, cx));

    if ws_is_active {
        pill = pill
            .bg(rgba((ws_color << 8) | 0x24))
            .border_color(rgba((ws_color << 8) | 0x5A))
            .text_color(rgb(theme.text_primary))
            .hover(move |s| s.bg(rgba((ws_color << 8) | 0x36)))
            .child(
                div()
                    .w(px(6.0))
                    .h(px(6.0))
                    .rounded(px(3.0))
                    .flex_shrink_0()
                    .bg(rgb(ws_color)),
            )
            .child(render_icon(ws_icon, 13.0, ws_color));
    } else {
        pill = pill
            .bg(theme.bg_card())
            .border_color(rgb(theme.border_subtle))
            .text_color(rgb(theme.text_secondary))
            .hover(move |s| {
                s.bg(theme.bg_card_hover())
                    .border_color(rgb(theme.border))
                    .text_color(rgb(theme.text_primary))
            })
            .child(render_icon(ws_icon, 13.0, theme.text_secondary));
    }

    pill.child(div().min_w(px(0.0)).truncate().child(ws_label))
        .child(render_icon(AppIcon::ChevronDown, 12.0, theme.text_muted))
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Floating pill tab renders icon, title, bottom accent bar, close action, middle-click close, and drag reorder"
)]
fn render_floating_tab(
    tab: &TabState,
    idx: usize,
    is_active: bool,
    show_close_always: bool,
    theme: FluentTheme,
    locale: Locale,
    on_activate: Rc<TabCallback>,
    on_close: Rc<TabCallback>,
    on_reorder: Rc<ReorderTabCallback>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let tab_id = tab.id();
    let title = tab_title(tab.location(), locale);
    let (tab_icon, tab_icon_color) = location_icon_and_color(tab.location());

    let drag_payload = DraggedTab {
        from_index: idx,
        title: title.clone(),
        icon: tab_icon,
        icon_color: tab_icon_color,
        theme,
    };

    let on_close_middle = Rc::clone(&on_close);
    let active_bg = if theme.dwm_dark {
        rgb(theme.surface)
    } else {
        rgb(0x00FF_FFFF)
    };

    let mut pill = div()
        .id(("tab-pill", tab_id.0))
        .relative()
        .h(px(30.0))
        .min_w(px(132.0))
        .max_w(px(228.0))
        .px(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .rounded(px(8.0))
        .border_1()
        .cursor_pointer()
        .text_xs()
        .on_drag(drag_payload, |dragged, _offset, _window, cx| {
            cx.new(|_| DraggedTabView(dragged.clone()))
        })
        .drag_over::<DraggedTab>(move |style, dragged, _, _| {
            if dragged.from_index == idx {
                return style;
            }
            if dragged.from_index < idx {
                style.border_r_2().border_color(rgb(theme.accent))
            } else {
                style.border_l_2().border_color(rgb(theme.accent))
            }
        })
        .on_drop::<DraggedTab>(move |dragged, window, cx| {
            if dragged.from_index != idx {
                on_reorder(dragged.from_index, idx, window, cx);
            }
        })
        .on_mouse_down(MouseButton::Middle, move |_, window, cx| {
            cx.stop_propagation();
            on_close_middle(tab_id, window, cx);
        })
        .on_click(move |_, window, cx| {
            on_activate(tab_id, window, cx);
        });

    if is_active {
        pill = pill
            .font_medium()
            .bg(active_bg)
            .border_color(rgb(theme.border))
            .text_color(rgb(theme.text_primary))
            .shadow_sm();
    } else {
        pill = pill
            .border_color(rgba(0x0000_0000))
            .text_color(rgb(theme.text_secondary))
            .hover(move |s| s.bg(theme.hover_bg()).text_color(rgb(theme.text_primary)));
    }

    let close_idle_color = if is_active {
        theme.text_secondary
    } else if show_close_always {
        theme.text_muted
    } else {
        theme.border
    };

    let mut inner = pill
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .child(render_icon(
                    tab_icon,
                    14.0,
                    if is_active {
                        tab_icon_color
                    } else {
                        theme.text_muted
                    },
                ))
                .child(div().flex_1().min_w(px(0.0)).truncate().child(title)),
        )
        .child({
            let close_group = gpui_kit::SharedString::from(format!("tab-close-{}", tab_id.0));
            div()
                .id(("tab-close", tab_id.0))
                .group(close_group.clone())
                .w(px(18.0))
                .h(px(18.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .hover(move |s| s.bg(theme.bg_card_hover()))
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_close(tab_id, window, cx);
                })
                .child(
                    render_icon(AppIcon::WindowClose, 11.0, close_idle_color)
                        .group_hover(close_group, move |s| s.text_color(rgb(theme.text_primary))),
                )
        });

    if is_active {
        inner = inner.child(
            div()
                .absolute()
                .bottom(px(0.0))
                .left(px(14.0))
                .right(px(14.0))
                .h(px(2.0))
                .rounded_t(px(2.0))
                .bg(rgb(theme.accent)),
        );
    }

    inner
}

/// Renders sleek Fluent 2 floating-pill Windows caption controls (`Minimize`, `Maximize/Restore`,
/// `Close`) with crisp 16×16 hairline glyphs, native Windows 11 Snap Layout hit-testing, and a
/// vibrant crimson-with-pure-white hover transition on Close.
fn render_window_controls(is_maximized: bool, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(win_control_btn(
            "win-min",
            AppIcon::WindowMinimize,
            WindowControlArea::Min,
            false,
            theme,
        ))
        .child(win_control_btn(
            "win-max",
            if is_maximized {
                AppIcon::WindowRestore
            } else {
                AppIcon::WindowMaximize
            },
            WindowControlArea::Max,
            false,
            theme,
        ))
        .child(win_control_btn(
            "win-close",
            AppIcon::WindowClose,
            WindowControlArea::Close,
            true,
            theme,
        ))
}

fn win_control_btn(
    id: &'static str,
    icon: AppIcon,
    area: WindowControlArea,
    is_close: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let idle_glyph = if theme.dwm_dark {
        0x00CB_D5E1
    } else {
        0x0033_4155
    };
    let base = div()
        .id(id)
        .group(id)
        .w(px(34.0))
        .h(px(28.0))
        .flex_shrink_0()
        .rounded(px(7.0))
        .border_1()
        .border_color(rgba(0x0000_0000))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .window_control_area(area);

    if is_close {
        base.hover(|s| s.bg(rgb(0x00E8_1123)).border_color(rgb(0x00F1_3B4A)))
            .active(|s| s.bg(rgb(0x00B8_0E1C)))
            .child(
                render_icon(icon, 14.0, idle_glyph)
                    .group_hover(id, |s| s.text_color(rgb(0x00FF_FFFF))),
            )
    } else {
        base.hover(move |s| {
            s.bg(theme.bg_card_hover())
                .border_color(rgb(theme.border_subtle))
        })
        .active(move |s| s.bg(theme.hover_bg()))
        .child(
            render_icon(icon, 14.0, idle_glyph)
                .group_hover(id, move |s| s.text_color(rgb(theme.text_primary))),
        )
    }
}

fn app_logo_image() -> Option<Arc<RenderImage>> {
    static LOGO: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();
    LOGO.get_or_init(|| {
        let bytes = include_bytes!("../../../assets/logo.png");
        let decoded = image::load_from_memory(bytes).ok()?;
        let resized = decoded
            .resize_exact(48, 48, FilterType::Triangle)
            .to_rgba8();
        let (w, h) = resized.dimensions();
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for chunk in resized.as_raw().as_chunks::<4>().0 {
            bgra.push(chunk[2]);
            bgra.push(chunk[1]);
            bgra.push(chunk[0]);
            bgra.push(chunk[3]);
        }
        let buf: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(w, h, bgra)?;
        Some(Arc::new(RenderImage::new(vec![Frame::new(buf)])))
    })
    .clone()
}
