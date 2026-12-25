//! Bottom status bar displaying item count, selection count, loading state, and view mode.

use std::fmt::Write as _;

use explorer_core::{Locale, TextKey, ViewMode, tr};
use gpui_kit::{AnyElement, IntoElement, ParentElement, Styled, div, px, rgb};

use crate::theme::FluentTheme;

/// Renders the bottom status bar.
pub fn render_status_bar(
    total_items: usize,
    selected_items: usize,
    is_loading: bool,
    view_mode: ViewMode,
    theme: FluentTheme,
    locale: Locale,
) -> AnyElement {
    let mut summary = format!("{total_items} {}", tr(locale, TextKey::StatusItems));
    if selected_items > 0 {
        let _ = write!(
            summary,
            "  |  {selected_items} {}",
            tr(locale, TextKey::StatusSelected)
        );
    }
    if is_loading {
        let _ = write!(summary, "  •  {}", tr(locale, TextKey::Loading));
    }

    let view_label = match view_mode {
        ViewMode::Details => tr(locale, TextKey::ViewDetails),
        ViewMode::List => tr(locale, TextKey::ViewList),
        ViewMode::LargeIcons => tr(locale, TextKey::ViewLargeIcons),
    };

    div()
        .h(px(26.0))
        .w_full()
        .px(px(12.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .bg(rgb(theme.background))
        .border_t_1()
        .border_color(rgb(theme.border))
        .text_xs()
        .text_color(rgb(theme.text_muted))
        .child(div().child(summary))
        .child(div().child(view_label))
        .into_any_element()
}
