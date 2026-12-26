//! Custom frameless Mica Alt tab bar and global navigation/tab keybindings.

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
        Location::Shell { display_name, .. } => display_name.to_string(),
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
            .h(px(32.0))
            .min_w(px(120.0))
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

/// Renders the frameless Mica Alt tab strip, active workspace switcher pill, and native Win32
/// window controls.
#[expect(
    clippy::too_many_lines,
    reason = "Titlebar renders app logo, workspace pill, draggable tabs, drag region, and Win32 controls"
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

    let mut tab_strip = div()
        .h_full()
        .flex()
        .flex_row()
        .items_end()
        .gap(px(4.0))
        .pl(px(14.0))
        .pt(px(6.0));

    if let Some(logo) = app_logo_image() {
        tab_strip = tab_strip.child(
            div()
                .h(px(32.0))
                .mb(px(2.0))
                .pr(px(4.0))
                .flex()
                .items_center()
                .justify_center()
                .child(img(logo).w(px(22.0)).h(px(22.0)).rounded(px(4.0))),
        );
    }

    // Active Workspace switcher pill
    let (ws_label, ws_icon, ws_color, ws_is_active) = if let Some(ws) = active_workspace {
        (ws.name.clone(), workspace_app_icon(ws.icon), ws.color, true)
    } else {
        (
            tr(locale, TextKey::Workspaces).to_owned(),
            AppIcon::Layers,
            theme.text_muted,
            false,
        )
    };
    let mut ws_pill = div()
        .id("titlebar-workspace-pill")
        .h(px(26.0))
        .max_w(px(150.0))
        .mb(px(5.0))
        .mr(px(4.0))
        .px(px(8.0))
        .rounded(px(6.0))
        .border_1()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .cursor_pointer()
        .text_xs()
        .font_medium()
        .on_click(move |_, window, cx| on_ws(window, cx))
        .child(render_icon(ws_icon, 12.0, ws_color))
        .child(div().truncate().child(ws_label));
    if ws_is_active {
        ws_pill = ws_pill
            .bg(rgba((ws_color << 8) | 0x26))
            .border_color(rgba((ws_color << 8) | 0x55))
            .text_color(rgb(theme.text_primary));
    } else {
        ws_pill = ws_pill
            .bg(theme.bg_card())
            .border_color(rgb(theme.border_subtle))
            .text_color(rgb(theme.text_secondary))
            .hover(|s| s.bg(theme.bg_card_hover()));
    }
    tab_strip = tab_strip.child(ws_pill);

    for (idx, tab) in tabs.iter().enumerate() {
        tab_strip = tab_strip.child(render_tab_pill(
            tab,
            idx,
            idx == active_tab_index,
            theme,
            locale,
            Rc::clone(&on_activate),
            Rc::clone(&on_close),
            Rc::clone(&on_reorder),
        ));
    }

    let last_slot = tabs.len().saturating_sub(1);
    let on_reorder_end = Rc::clone(&on_reorder);
    let _new_tab_label = tr(locale, TextKey::NewTab);
    tab_strip = tab_strip.child(
        div()
            .id("tab-new-btn")
            .w(px(28.0))
            .h(px(28.0))
            .mb(px(4.0))
            .ml(px(2.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(|s| s.bg(theme.hover_bg()))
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
            .child(render_icon(AppIcon::Plus, 14.0, theme.text_secondary)),
    );

    let drag_region = div()
        .id("titlebar-drag-region")
        .flex_1()
        .h_full()
        .window_control_area(WindowControlArea::Drag)
        .on_mouse_down(MouseButton::Left, |event, window, _| {
            if event.click_count == 2 {
                window.zoom_window();
            }
        });

    div()
        .h(px(42.0))
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .bg(theme.bg_chrome())
        .border_b_1()
        .border_color(rgb(theme.border_subtle))
        .child(tab_strip)
        .child(drag_region)
        .child(render_window_controls(window.is_maximized(), theme))
        .into_any_element()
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

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Tab pill renders icon, title, close button, and drag-to-reorder listeners"
)]
fn render_tab_pill(
    tab: &TabState,
    idx: usize,
    is_active: bool,
    theme: FluentTheme,
    locale: Locale,
    on_activate: Rc<TabCallback>,
    on_close: Rc<TabCallback>,
    on_reorder: Rc<ReorderTabCallback>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let tab_id = tab.id();
    let title = tab_title(tab.location(), locale);
    let (tab_icon, tab_icon_color) = location_icon_and_color(tab.location());
    let _close_label = tr(locale, TextKey::CloseTab);

    let drag_payload = DraggedTab {
        from_index: idx,
        title: title.clone(),
        icon: tab_icon,
        icon_color: tab_icon_color,
        theme,
    };

    let mut pill = div()
        .id(("tab-pill", tab_id.0))
        .h(px(34.0))
        .min_w(px(140.0))
        .max_w(px(230.0))
        .px(px(10.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .rounded_t(px(8.0))
        .cursor_pointer()
        .text_xs()
        .text_color(rgb(if is_active {
            theme.text_primary
        } else {
            theme.text_muted
        }))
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
        .on_click(move |_, window, cx| {
            on_activate(tab_id, window, cx);
        });

    if is_active {
        pill = pill
            .font_medium()
            .bg(theme.bg_toolbar())
            .border_1()
            .border_b_0()
            .border_color(rgb(theme.border));
    } else {
        pill = pill.hover(|s| s.bg(theme.hover_bg()));
    }

    pill.child(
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
            .child(div().flex_1().truncate().child(title)),
    )
    .child(
        div()
            .id(("tab-close", tab_id.0))
            .w(px(20.0))
            .h(px(20.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(5.0))
            .hover(|s| s.bg(theme.bg_card_hover()))
            .on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                on_close(tab_id, window, cx);
            })
            .child(render_icon(AppIcon::Close, 11.0, theme.text_muted)),
    )
}

fn render_window_controls(is_maximized: bool, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .h_full()
        .flex()
        .flex_row()
        .items_center()
        .child(win_control_btn(
            "win-min",
            AppIcon::Minimize,
            WindowControlArea::Min,
            false,
            theme,
        ))
        .child(win_control_btn(
            "win-max",
            if is_maximized {
                AppIcon::Restore
            } else {
                AppIcon::Maximize
            },
            WindowControlArea::Max,
            false,
            theme,
        ))
        .child(win_control_btn(
            "win-close",
            AppIcon::Close,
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
    div()
        .id(id)
        .w(px(46.0))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .window_control_area(area)
        .hover(move |s| {
            if is_close {
                s.bg(rgb(0x00C4_2B1C))
            } else {
                s.bg(theme.hover_bg())
            }
        })
        .child(render_icon(icon, 13.0, theme.text_secondary))
}
