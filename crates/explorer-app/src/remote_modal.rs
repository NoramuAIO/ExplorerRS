//! Fluent 2 dark/light authentication modal for FTP and SFTP connections.
//!
//! Credentials entered by the user are stored securely in Windows Credential Manager via
//! `explorer_fs::save_remote_password` and are never written to plaintext settings files.

use compact_str::CompactString;
use explorer_core::{Locale, TextKey, tr};
use explorer_fs::RemoteScheme;
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::InputState;
use gpui_kit::{
    AnyElement, App, Entity, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, deferred, div, px, rgb, rgba,
};

use crate::icons::{AppIcon, palette, render_icon, render_tinted_badge};
use crate::theme::FluentTheme;
use crate::ui_shared::{muted_label, primary_fg_color, themed_input};

/// State for an open FTP/SFTP login prompt.
#[derive(Debug, Clone)]
pub struct RemoteAuthModalState {
    /// Target pane index that requested the connection.
    pub pane_idx: usize,
    /// Protocol (`ftp` or `sftp`).
    pub scheme: RemoteScheme,
    /// Hostname or IP address.
    pub host: CompactString,
    /// Port number.
    pub port: u16,
    /// Remote directory path to navigate to upon login.
    pub path: CompactString,
    /// Optional server error message explaining why login is required.
    pub error_message: Option<String>,
}

/// Parameterless callback invoked by the remote auth modal.
pub type RemoteAuthAction = Box<dyn Fn(&mut Window, &mut App)>;

/// Callback bundle for [`render_remote_auth_modal`].
#[expect(
    clippy::struct_field_names,
    reason = "Callback fields consistently follow on_* event naming"
)]
pub struct RemoteAuthCallbacks {
    pub on_close: RemoteAuthAction,
    pub on_connect: RemoteAuthAction,
    pub on_connect_anonymous: RemoteAuthAction,
}

/// Renders the Fluent 2 FTP/SFTP authentication modal overlay.
#[expect(
    clippy::too_many_lines,
    reason = "Remote login dialog renders host header, error hint, themed username/password inputs, and connect buttons"
)]
pub fn render_remote_auth_modal(
    state: &RemoteAuthModalState,
    user_input: &Entity<InputState>,
    pass_input: &Entity<InputState>,
    theme: FluentTheme,
    locale: Locale,
    cb: RemoteAuthCallbacks,
) -> AnyElement {
    let on_close = std::rc::Rc::new(cb.on_close);
    let on_close_bg_l = std::rc::Rc::clone(&on_close);
    let on_close_bg_r = std::rc::Rc::clone(&on_close);
    let on_close_x = std::rc::Rc::clone(&on_close);
    let on_close_btn = std::rc::Rc::clone(&on_close);
    let on_connect = cb.on_connect;
    let on_anon = cb.on_connect_anonymous;

    let endpoint = format!(
        "{}://{}:{}",
        state.scheme.as_str().to_ascii_uppercase(),
        state.host,
        state.port
    );

    let mut actions = div()
        .w_full()
        .pt(px(6.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0));

    if state.scheme == RemoteScheme::Ftp {
        actions = actions.child(
            div()
                .id("remote-auth-anon")
                .px(px(11.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(theme.bg_card())
                .border_1()
                .border_color(rgb(theme.border))
                .text_xs()
                .text_color(rgb(theme.text_secondary))
                .cursor_pointer()
                .hover(|s| s.bg(theme.bg_card_hover()))
                .on_click(move |_, w, cx| on_anon(w, cx))
                .child(tr(locale, TextKey::RemoteAnonymous)),
        );
    } else {
        actions = actions.child(div());
    }

    actions = actions.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .child(
                div()
                    .id("remote-auth-cancel")
                    .px(px(12.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border))
                    .text_xs()
                    .text_color(rgb(theme.text_primary))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.bg_card_hover()))
                    .on_click(move |_, w, cx| on_close_btn(w, cx))
                    .child(tr(locale, TextKey::AiCancel)),
            )
            .child(
                div()
                    .id("remote-auth-connect")
                    .px(px(15.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(rgb(theme.accent))
                    .text_xs()
                    .font_semibold()
                    .text_color(rgb(primary_fg_color(theme)))
                    .cursor_pointer()
                    .on_click(move |_, w, cx| on_connect(w, cx))
                    .child(tr(locale, TextKey::RemoteConnect)),
            ),
    );

    let mut dialog = div()
        .id("remote-auth-dialog")
        .w(px(420.0))
        .p(px(18.0))
        .rounded(px(12.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(render_tinted_badge(
                            AppIcon::Cloud,
                            34.0,
                            17.0,
                            palette::NETWORK,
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
                                        .child(tr(locale, TextKey::RemoteConnectTitle)),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(theme.text_muted))
                                        .child(endpoint),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("remote-auth-close-x")
                        .w(px(26.0))
                        .h(px(26.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover_bg()))
                        .on_click(move |_, w, cx| on_close_x(w, cx))
                        .child(render_icon(AppIcon::Close, 13.0, theme.text_secondary)),
                ),
        );

    if let Some(err) = &state.error_message {
        dialog = dialog.child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(6.0))
                .bg(theme.danger_hover_bg())
                .border_1()
                .border_color(rgba((theme.danger << 8) | 0x55))
                .text_xs()
                .text_color(rgb(theme.danger))
                .child(err.clone()),
        );
    }

    dialog = dialog
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(muted_label(tr(locale, TextKey::RemoteUsername), theme))
                .child(themed_input(user_input, theme, true)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(muted_label(tr(locale, TextKey::RemotePassword), theme))
                .child(themed_input(pass_input, theme, true)),
        )
        .child(actions);

    deferred(
        div()
            .id("remote-auth-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(rgba(0x0000_0088))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, move |_, w, cx| on_close_bg_l(w, cx))
            .on_mouse_down(MouseButton::Right, move |_, w, cx| on_close_bg_r(w, cx))
            .child(dialog),
    )
    .with_priority(3)
    .into_any_element()
}
