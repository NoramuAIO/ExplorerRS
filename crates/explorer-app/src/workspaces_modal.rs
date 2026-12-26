//! Comprehensive Fluent 2 Workspaces Switcher & Manager modal.
//!
//! Lets users create, switch, update, edit, duplicate, delete, and bookmark folders into rich
//! multi-tab + multi-pane (1..=6 split panes) workspaces persisted atomically in `workspaces.toml`.

use std::rc::Rc;

use explorer_core::{
    Locale, TextKey, WORKSPACE_COLOR_PALETTE, Workspace, WorkspaceIcon, WorkspaceStore, tr,
};
use gpui_kit::base::StyledExt;
use gpui_kit::component::Sizable;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{
    AnyElement, App, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, deferred, div, px, rgb, rgba,
};

use crate::icons::{AppIcon, render_icon, render_tinted_badge};
use crate::theme::FluentTheme;

/// Maps a [`WorkspaceIcon`] to its embedded [`AppIcon`].
#[must_use]
pub const fn workspace_app_icon(icon: WorkspaceIcon) -> AppIcon {
    match icon {
        WorkspaceIcon::Layers => AppIcon::Layers,
        WorkspaceIcon::Folder => AppIcon::Folder,
        WorkspaceIcon::Code => AppIcon::Code,
        WorkspaceIcon::Terminal => AppIcon::Terminal,
        WorkspaceIcon::Sparkles => AppIcon::Sparkles,
        WorkspaceIcon::Monitor => AppIcon::Monitor,
        WorkspaceIcon::Music => AppIcon::Music,
        WorkspaceIcon::HardDrive => AppIcon::HardDrive,
    }
}

/// Interactive state for the Workspaces Manager modal overlay.
#[derive(Debug, Clone)]
pub struct WorkspacesModalState {
    /// Whether the modal is currently visible.
    pub is_open: bool,
    /// When `Some(id)`, editing an existing workspace's metadata; when `None`, creating a new one.
    pub editing_id: Option<String>,
    /// Selected color for the create/edit form.
    pub draft_color: u32,
    /// Selected icon for the create/edit form.
    pub draft_icon: WorkspaceIcon,
    /// Optional status feedback message.
    pub status_message: Option<String>,
}

impl Default for WorkspacesModalState {
    fn default() -> Self {
        Self {
            is_open: false,
            editing_id: None,
            draft_color: WORKSPACE_COLOR_PALETTE[0],
            draft_icon: WorkspaceIcon::Layers,
            status_message: None,
        }
    }
}

impl WorkspacesModalState {
    /// Opens the modal in "create new workspace" mode.
    pub fn open_create(&mut self, next_color_idx: usize) {
        self.is_open = true;
        self.editing_id = None;
        self.draft_color = WORKSPACE_COLOR_PALETTE[next_color_idx % WORKSPACE_COLOR_PALETTE.len()];
        self.draft_icon = WorkspaceIcon::Layers;
        self.status_message = None;
    }

    /// Loads an existing [`Workspace`] into the edit form.
    pub fn begin_edit(&mut self, ws: &Workspace) {
        self.editing_id = Some(ws.id.clone());
        self.draft_color = ws.color;
        self.draft_icon = ws.icon;
        self.status_message = None;
    }
}

/// Parameterless workspace modal callback.
pub type WsAction = Box<dyn Fn(&mut Window, &mut App)>;
/// String-argument workspace modal callback (workspace ID).
pub type WsIdAction = Box<dyn Fn(String, &mut Window, &mut App)>;
/// Color selection callback.
pub type WsColorAction = Box<dyn Fn(u32, &mut Window, &mut App)>;
/// Icon selection callback.
pub type WsIconAction = Box<dyn Fn(WorkspaceIcon, &mut Window, &mut App)>;

/// Callback bundle wired from [`render_workspaces_modal`] to `ExplorerWindow`.
#[expect(
    clippy::struct_field_names,
    reason = "Callback fields consistently use `on_` event handler naming"
)]
pub struct WorkspacesModalCallbacks {
    pub on_close: WsAction,
    pub on_submit_form: WsAction,
    pub on_cancel_edit: WsAction,
    pub on_set_color: WsColorAction,
    pub on_set_icon: WsIconAction,
    pub on_switch: WsIdAction,
    pub on_save_current: WsAction,
    pub on_edit: WsIdAction,
    pub on_duplicate: WsIdAction,
    pub on_delete: WsIdAction,
    pub on_pin_current_folder: WsAction,
}

/// Renders the comprehensive Fluent 2 Workspaces Switcher & Manager modal overlay.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Comprehensive Workspaces manager composes header, create/edit form with color+icon pickers, and workspace cards"
)]
pub fn render_workspaces_modal(
    state: &WorkspacesModalState,
    store: &WorkspaceStore,
    name_input: &Entity<InputState>,
    desc_input: &Entity<InputState>,
    can_pin_current_folder: bool,
    theme: FluentTheme,
    locale: Locale,
    cb: WorkspacesModalCallbacks,
) -> Option<AnyElement> {
    if !state.is_open {
        return None;
    }

    let on_close = Rc::new(cb.on_close);
    let on_close_bg = Rc::clone(&on_close);
    let on_close_bg_r = Rc::clone(&on_close);
    let on_close_x = Rc::clone(&on_close);
    let on_submit = cb.on_submit_form;
    let on_cancel_edit = cb.on_cancel_edit;
    let on_color = Rc::new(cb.on_set_color);
    let on_icon = Rc::new(cb.on_set_icon);
    let on_switch = Rc::new(cb.on_switch);
    let on_save_current = cb.on_save_current;
    let on_edit = Rc::new(cb.on_edit);
    let on_dup = Rc::new(cb.on_duplicate);
    let on_del = Rc::new(cb.on_delete);
    let on_pin_cur = cb.on_pin_current_folder;

    let primary_fg = if theme.dwm_dark {
        0x000F_172A
    } else {
        0x00FF_FFFF
    };

    let active_ws = store.active_workspace();

    // Header
    let mut header_actions = div().flex().flex_row().items_center().gap(px(6.0));
    if active_ws.is_some() {
        header_actions = header_actions.child(
            div()
                .id("ws-save-current")
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(theme.selection_bg())
                .border_1()
                .border_color(theme.selection_border())
                .text_xs()
                .font_medium()
                .text_color(rgb(theme.accent))
                .cursor_pointer()
                .hover(|s| s.bg(theme.bg_card_hover()))
                .on_click(move |_, w, cx| on_save_current(w, cx))
                .child(tr(locale, TextKey::WorkspaceSaveCurrent)),
        );
        if can_pin_current_folder {
            header_actions = header_actions.child(
                div()
                    .id("ws-pin-current")
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .text_xs()
                    .text_color(rgb(theme.text_primary))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.bg_card_hover()))
                    .on_click(move |_, w, cx| on_pin_cur(w, cx))
                    .child(render_icon(AppIcon::Pin, 12.0, theme.accent))
                    .child(tr(locale, TextKey::WorkspacePinCurrent)),
            );
        }
    }
    header_actions = header_actions.child(
        div()
            .id("ws-close-x")
            .w(px(28.0))
            .h(px(28.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|s| s.bg(theme.hover_bg()))
            .on_click(move |_, w, cx| on_close_x(w, cx))
            .child(render_icon(AppIcon::Close, 13.0, theme.text_secondary)),
    );

    let header = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(render_tinted_badge(
                    AppIcon::Layers,
                    34.0,
                    17.0,
                    active_ws.map_or(theme.accent, |w| w.color),
                    theme.dwm_dark,
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(rgb(theme.text_primary))
                                .child(tr(locale, TextKey::Workspaces)),
                        )
                        .child(div().text_xs().text_color(rgb(theme.text_muted)).child(
                            active_ws.map_or_else(
                                || tr(locale, TextKey::WorkspaceNoActive).to_owned(),
                                |w| format!("{}: {}", tr(locale, TextKey::WorkspaceActive), w.name),
                            ),
                        )),
                ),
        )
        .child(header_actions);

    // Create / Edit Form
    let mut color_row = div().flex().flex_row().items_center().gap(px(6.0));
    for (idx, &hex) in WORKSPACE_COLOR_PALETTE.iter().enumerate() {
        let selected = state.draft_color == hex;
        let cb_c = Rc::clone(&on_color);
        let mut swatch = div()
            .id(("ws-color", idx))
            .w(px(20.0))
            .h(px(20.0))
            .rounded(px(10.0))
            .bg(rgb(hex))
            .cursor_pointer()
            .on_click(move |_, w, cx| cb_c(hex, w, cx));
        if selected {
            swatch = swatch.border_2().border_color(rgb(theme.text_primary));
        }
        color_row = color_row.child(swatch);
    }

    let mut icon_row = div().flex().flex_row().items_center().gap(px(4.0));
    for (idx, &ws_icon) in WorkspaceIcon::ALL.iter().enumerate() {
        let selected = state.draft_icon == ws_icon;
        let cb_i = Rc::clone(&on_icon);
        let app_ic = workspace_app_icon(ws_icon);
        let mut btn = div()
            .id(("ws-icon", idx))
            .w(px(26.0))
            .h(px(26.0))
            .rounded(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .border_1()
            .border_color(rgb(if selected {
                state.draft_color
            } else {
                theme.border_subtle
            }))
            .on_click(move |_, w, cx| cb_i(ws_icon, w, cx))
            .child(render_icon(
                app_ic,
                14.0,
                if selected {
                    state.draft_color
                } else {
                    theme.text_secondary
                },
            ));
        if selected {
            btn = btn.bg(theme.selection_bg());
        } else {
            btn = btn.hover(|s| s.bg(theme.hover_bg()));
        }
        icon_row = icon_row.child(btn);
    }

    let is_editing = state.editing_id.is_some();
    let form_title = if is_editing {
        tr(locale, TextKey::WorkspaceEdit)
    } else {
        tr(locale, TextKey::WorkspaceNew)
    };
    let submit_label = if is_editing {
        tr(locale, TextKey::SettingsSave)
    } else {
        tr(locale, TextKey::WorkspaceCreate)
    };

    let mut form_footer = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(color_row)
                .child(icon_row),
        );

    let mut form_btns = div().flex().flex_row().items_center().gap(px(6.0));
    if is_editing {
        form_btns = form_btns.child(
            div()
                .id("ws-cancel-edit")
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(theme.bg_card())
                .border_1()
                .border_color(rgb(theme.border))
                .text_xs()
                .text_color(rgb(theme.text_secondary))
                .cursor_pointer()
                .hover(|s| s.bg(theme.bg_card_hover()))
                .on_click(move |_, w, cx| on_cancel_edit(w, cx))
                .child(tr(locale, TextKey::AiClose)),
        );
    }
    form_btns = form_btns.child(
        div()
            .id("ws-submit-form")
            .px(px(14.0))
            .py(px(6.0))
            .rounded(px(6.0))
            .bg(rgb(theme.accent))
            .text_xs()
            .font_semibold()
            .text_color(rgb(primary_fg))
            .cursor_pointer()
            .on_click(move |_, w, cx| on_submit(w, cx))
            .child(submit_label),
    );
    form_footer = form_footer.child(form_btns);

    let form_card = div()
        .w_full()
        .p(px(12.0))
        .rounded(px(9.0))
        .bg(theme.bg_card())
        .border_1()
        .border_color(rgb(theme.border_subtle))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(rgb(theme.text_muted))
                .child(form_title),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .child(Input::new(name_input).small().cleanable(true)),
                )
                .child(
                    div()
                        .flex_1()
                        .child(Input::new(desc_input).small().cleanable(true)),
                ),
        )
        .child(form_footer);

    // Saved Workspaces List
    let mut list_col = div()
        .id("ws-list-scroll")
        .flex_1()
        .min_h(px(120.0))
        .max_h(px(340.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(8.0));

    if store.workspaces.is_empty() {
        list_col = list_col.child(
            div()
                .w_full()
                .py(px(28.0))
                .px(px(16.0))
                .rounded(px(9.0))
                .bg(theme.bg_card())
                .border_1()
                .border_color(rgb(theme.border_subtle))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .child(render_tinted_badge(
                    AppIcon::Layers,
                    40.0,
                    20.0,
                    theme.accent,
                    theme.dwm_dark,
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(tr(locale, TextKey::WorkspaceEmpty)),
                ),
        );
    } else {
        for (idx, ws) in store.workspaces.iter().enumerate() {
            let is_active = store.active_workspace_id.as_deref() == Some(ws.id.as_str());
            let total_panes = 1 + ws.extra_panes.len();
            let meta_summary = format!(
                "{} {} • {} {} • {} {}",
                ws.tabs.len(),
                tr(locale, TextKey::WorkspaceTabsCount),
                total_panes,
                tr(locale, TextKey::WorkspacePanesCount),
                ws.pinned_folders.len(),
                tr(locale, TextKey::WorkspaceBookmarks),
            );

            let id_sw = ws.id.clone();
            let id_ed = ws.id.clone();
            let id_dp = ws.id.clone();
            let id_remove = ws.id.clone();
            let cb_sw = Rc::clone(&on_switch);
            let cb_ed = Rc::clone(&on_edit);
            let cb_dp = Rc::clone(&on_dup);
            let cb_remove = Rc::clone(&on_del);

            let mut title_row = div().flex().flex_row().items_center().gap(px(6.0)).child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(rgb(theme.text_primary))
                    .truncate()
                    .child(ws.name.clone()),
            );
            if is_active {
                title_row = title_row.child(
                    div()
                        .px(px(6.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(rgba((ws.color << 8) | 0x33))
                        .text_xs()
                        .font_semibold()
                        .text_color(rgb(ws.color))
                        .child(tr(locale, TextKey::WorkspaceActive)),
                );
            }

            let mut info_col = div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(title_row);
            if !ws.description.is_empty() {
                info_col = info_col.child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_secondary))
                        .truncate()
                        .child(ws.description.clone()),
                );
            }
            info_col = info_col.child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_muted))
                    .truncate()
                    .child(meta_summary),
            );

            let mut card = div()
                .id(("ws-card", idx))
                .w_full()
                .p(px(11.0))
                .rounded(px(9.0))
                .bg(if is_active {
                    theme.selection_bg()
                } else {
                    theme.bg_card()
                })
                .border_1()
                .border_color(if is_active {
                    rgb(ws.color)
                } else {
                    rgb(theme.border_subtle)
                })
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(render_tinted_badge(
                    workspace_app_icon(ws.icon),
                    34.0,
                    16.0,
                    ws.color,
                    theme.dwm_dark,
                ))
                .child(info_col);

            let mut btns = div().flex().flex_row().items_center().gap(px(4.0));
            if !is_active {
                btns = btns.child(
                    div()
                        .id(("ws-switch", idx))
                        .px(px(10.0))
                        .py(px(5.0))
                        .rounded(px(6.0))
                        .bg(rgb(theme.accent))
                        .text_xs()
                        .font_semibold()
                        .text_color(rgb(primary_fg))
                        .cursor_pointer()
                        .on_click(move |_, w, cx| cb_sw(id_sw.clone(), w, cx))
                        .child(tr(locale, TextKey::WorkspaceSwitch)),
                );
            }
            btns = btns
                .child(ws_small_btn(
                    ("ws-edit", idx),
                    AppIcon::Pencil,
                    theme.text_secondary,
                    false,
                    theme,
                    move |w, cx| cb_ed(id_ed.clone(), w, cx),
                ))
                .child(ws_small_btn(
                    ("ws-dup", idx),
                    AppIcon::Copy,
                    theme.text_secondary,
                    false,
                    theme,
                    move |w, cx| cb_dp(id_dp.clone(), w, cx),
                ))
                .child(ws_small_btn(
                    ("ws-del", idx),
                    AppIcon::Trash,
                    theme.danger,
                    true,
                    theme,
                    move |w, cx| cb_remove(id_remove.clone(), w, cx),
                ));

            card = card.child(btns);
            list_col = list_col.child(card);
        }
    }

    let mut dialog = div()
        .id("workspaces-modal-dialog")
        .w(px(640.0))
        .max_h(px(640.0))
        .p(px(18.0))
        .rounded(px(12.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(header)
        .child(form_card)
        .child(list_col);

    if let Some(msg) = &state.status_message {
        dialog = dialog.child(
            div()
                .text_xs()
                .text_color(rgb(theme.accent))
                .child(msg.clone()),
        );
    }

    Some(
        deferred(
            div()
                .id("workspaces-modal-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .bg(rgba(0x0000_0088))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, move |_, w, cx| on_close_bg(w, cx))
                .on_mouse_down(MouseButton::Right, move |_, w, cx| on_close_bg_r(w, cx))
                .child(dialog),
        )
        .into_any_element(),
    )
}

fn ws_small_btn(
    id: (&'static str, usize),
    icon: AppIcon,
    color: u32,
    danger: bool,
    theme: FluentTheme,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .w(px(26.0))
        .h(px(26.0))
        .rounded(px(6.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| {
            if danger {
                s.bg(theme.danger_hover_bg())
            } else {
                s.bg(theme.hover_bg())
            }
        })
        .on_click(move |_, w, cx| on_click(w, cx))
        .child(render_icon(icon, 13.0, color))
}
