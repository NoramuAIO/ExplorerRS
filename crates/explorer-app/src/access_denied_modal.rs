//! Fluent 2 Dark/Light Access Denied modal replacing unthemed legacy white Win32 permission
//! dialogs, offering one-click elevated retry or launching the folder as Administrator.

use std::path::PathBuf;
use std::rc::Rc;

use explorer_core::{Locale, TextKey, tr};
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, App, InteractiveElement, IntoElement, MouseButton, ParentElement,
    StatefulInteractiveElement, Styled, Window, deferred, div, px, rgb, rgba,
};

use crate::icons::{AppIcon, render_icon, render_tinted_badge};
use crate::theme::FluentTheme;

/// Action callback wired from [`render_access_denied_modal`].
pub type AccessDeniedAction = Box<dyn Fn(&mut Window, &mut App)>;

/// What kind of operation triggered the Access Denied modal.
#[derive(Debug, Clone)]
pub enum AccessDeniedContext {
    /// Navigating into a restricted folder (offers "Open as Administrator").
    #[expect(
        dead_code,
        reason = "Retained for explicit elevated folder navigation modal triggers"
    )]
    BrowseFolder(PathBuf),
    /// A file operation failed with `ERROR_ACCESS_DENIED` (offers retrying via Windows UAC).
    FileOperation {
        /// Representative path that triggered Access Denied.
        path: PathBuf,
        /// Optional raw error message for diagnostics.
        detail: String,
    },
}

/// Modal state for the Fluent 2 Access Denied dialog.
#[derive(Debug, Clone)]
pub struct AccessDeniedModalState {
    /// Context describing the blocked path and operation.
    pub context: AccessDeniedContext,
}

impl AccessDeniedModalState {
    /// Returns the display path associated with this access-denied event.
    #[must_use]
    pub fn display_path(&self) -> String {
        match &self.context {
            AccessDeniedContext::BrowseFolder(p)
            | AccessDeniedContext::FileOperation { path: p, .. } => p.display().to_string(),
        }
    }

    /// Returns the target folder path to launch elevated when applicable.
    #[must_use]
    pub fn folder_path(&self) -> PathBuf {
        match &self.context {
            AccessDeniedContext::BrowseFolder(p) => p.clone(),
            AccessDeniedContext::FileOperation { path, .. } => {
                if path.is_dir() {
                    path.clone()
                } else {
                    path.parent().unwrap_or(path).to_path_buf()
                }
            }
        }
    }
}

/// Renders the Fluent 2 Dark/Light Access Denied overlay with `.occlude()` backdrop blocking.
#[expect(
    clippy::too_many_lines,
    reason = "Fluent 2 Access Denied modal composes header badge, path pill, detail caption, and actions"
)]
pub fn render_access_denied_modal(
    state: &AccessDeniedModalState,
    theme: FluentTheme,
    locale: Locale,
    on_close: AccessDeniedAction,
    on_elevated_action: AccessDeniedAction,
) -> AnyElement {
    let on_close = Rc::new(on_close);
    let on_close_bg = Rc::clone(&on_close);
    let on_close_btn = Rc::clone(&on_close);
    let on_close_x = Rc::clone(&on_close);

    let (primary_label, detail_text) = match &state.context {
        AccessDeniedContext::BrowseFolder(_) => {
            (tr(locale, TextKey::AccessDeniedOpenAsAdmin), None)
        }
        AccessDeniedContext::FileOperation { detail, .. } => (
            tr(locale, TextKey::AccessDeniedRetryElevated),
            (!detail.is_empty()).then_some(detail.clone()),
        ),
    };

    let primary_text_color = if theme.dwm_dark {
        0x000F_172A
    } else {
        0x00FF_FFFF
    };

    let mut dialog = div()
        .id("access-denied-dialog")
        .w(px(450.0))
        .p(px(20.0))
        .rounded(px(12.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(14.0))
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
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(render_tinted_badge(
                            AppIcon::ShieldAlert,
                            40.0,
                            20.0,
                            theme.danger,
                            theme.dwm_dark,
                        ))
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .text_color(rgb(theme.text_primary))
                                .child(tr(locale, TextKey::AccessDeniedTitle)),
                        ),
                )
                .child(
                    div()
                        .id("access-denied-close-x")
                        .w(px(28.0))
                        .h(px(28.0))
                        .rounded(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.hover_bg()))
                        .on_click(move |_, window, cx| on_close_x(window, cx))
                        .child(render_icon(AppIcon::Close, 13.0, theme.text_secondary)),
                ),
        )
        .child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_secondary))
                .child(tr(locale, TextKey::AccessDeniedMessage)),
        )
        .child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(7.0))
                .bg(theme.bg_input())
                .border_1()
                .border_color(rgb(theme.border_subtle))
                .text_xs()
                .font_medium()
                .text_color(rgb(theme.text_primary))
                .truncate()
                .child(state.display_path()),
        );

    if let Some(detail) = detail_text {
        dialog = dialog.child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_muted))
                .truncate()
                .child(detail),
        );
    }

    dialog = dialog.child(
        div()
            .w_full()
            .pt(px(4.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .child(
                div()
                    .id("access-denied-cancel")
                    .px(px(14.0))
                    .py(px(6.0))
                    .rounded(px(7.0))
                    .bg(theme.bg_card())
                    .border_1()
                    .border_color(rgb(theme.border))
                    .text_xs()
                    .font_medium()
                    .text_color(rgb(theme.text_primary))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.bg_card_hover()))
                    .on_click(move |_, window, cx| on_close_btn(window, cx))
                    .child(tr(locale, TextKey::Close)),
            )
            .child(
                div()
                    .id("access-denied-elevate")
                    .px(px(14.0))
                    .py(px(6.0))
                    .rounded(px(7.0))
                    .bg(rgb(theme.accent))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .text_xs()
                    .font_semibold()
                    .text_color(rgb(primary_text_color))
                    .cursor_pointer()
                    .on_click(move |_, window, cx| on_elevated_action(window, cx))
                    .child(render_icon(AppIcon::ShieldAlert, 13.0, primary_text_color))
                    .child(primary_label),
            ),
    );

    deferred(
        div()
            .id("access-denied-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(rgba(0x0000_0088))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                on_close_bg(window, cx);
            })
            .on_mouse_down(MouseButton::Right, move |_, window, cx| {
                on_close(window, cx);
            })
            .child(dialog),
    )
    .into_any_element()
}
