//! Bottom status bar displaying item count, selection badge, index status dot, RAM readout,
//! and interactive view-mode icon switcher.

use std::rc::Rc;

use explorer_core::{Locale, TextKey, ViewMode, format_bytes, tr};
use gpui_kit::base::StyledExt;
use gpui_kit::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, Window, div, px, rgb,
};

use crate::icons::{AppIcon, render_icon};
use crate::theme::FluentTheme;

type SetViewCallback = Rc<dyn Fn(ViewMode, &mut Window, &mut App)>;

/// Live selection byte-size readout shown in the bottom status bar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SelectionSizeSummary {
    /// Total bytes across all selected files and (once scanned) selected directories.
    pub total_bytes: u64,
    /// `true` while a background folder walk is still accumulating bytes.
    pub calculating: bool,
    /// `true` when at least one selected item has a meaningful byte size (or is a directory).
    pub has_size: bool,
}

/// Renders the bottom Fluent 2 status bar.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Status bar displays counts, combined selection size, zoom badge, index/RAM badges, and view switcher"
)]
pub fn render_status_bar(
    total_items: usize,
    selected_items: usize,
    selection_size: SelectionSizeSummary,
    zoom_pct: Option<u16>,
    is_loading: bool,
    view_mode: ViewMode,
    index_ready: bool,
    ram_mb: Option<u32>,
    theme: FluentTheme,
    locale: Locale,
    on_set_view: impl Fn(ViewMode, &mut Window, &mut App) + 'static,
    on_reset_zoom: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let on_view: SetViewCallback = Rc::new(on_set_view);

    let mut left = div().flex().flex_row().items_center().gap(px(10.0)).child(
        div()
            .text_xs()
            .text_color(rgb(theme.text_secondary))
            .child(format!(
                "{total_items} {}",
                tr(locale, TextKey::StatusItems)
            )),
    );

    if selected_items > 0 {
        let size_suffix = if selection_size.has_size {
            let formatted = format_bytes(selection_size.total_bytes, locale);
            if selection_size.calculating {
                format!(" • {formatted}…")
            } else {
                format!(" • {formatted}")
            }
        } else {
            String::new()
        };
        left = left.child(
            div()
                .px(px(8.0))
                .py(px(2.0))
                .rounded(px(5.0))
                .bg(theme.selection_bg())
                .border_1()
                .border_color(theme.selection_border())
                .text_xs()
                .font_medium()
                .text_color(rgb(theme.accent))
                .child(format!(
                    "{selected_items} {}{size_suffix}",
                    tr(locale, TextKey::StatusSelected)
                )),
        );
    }

    if is_loading {
        left = left.child(
            div()
                .text_xs()
                .text_color(rgb(theme.accent))
                .child(format!("• {}", tr(locale, TextKey::Loading))),
        );
    }

    let index_label = if index_ready {
        tr(locale, TextKey::IndexStatusReady)
    } else {
        tr(locale, TextKey::IndexStatusIndexing)
    };
    let dot_color = if index_ready {
        theme.success
    } else {
        theme.warning
    };

    let mut right = div().flex().flex_row().items_center().gap(px(10.0));

    if let Some(pct) = zoom_pct {
        right = right.child(
            div()
                .id("status-zoom-pill")
                .h(px(22.0))
                .px(px(8.0))
                .flex()
                .items_center()
                .rounded(px(6.0))
                .bg(theme.selection_bg())
                .border_1()
                .border_color(theme.selection_border())
                .cursor_pointer()
                .text_xs()
                .font_medium()
                .text_color(rgb(theme.accent))
                .on_click(move |_, window, cx| on_reset_zoom(window, cx))
                .child(format!("{pct}%")),
        );
    }

    right = right.child(
        div()
            .h(px(22.0))
            .px(px(8.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .rounded(px(6.0))
            .bg(theme.bg_card())
            .border_1()
            .border_color(rgb(theme.border_subtle))
            .text_xs()
            .text_color(rgb(theme.text_secondary))
            .child(
                div()
                    .w(px(6.0))
                    .h(px(6.0))
                    .rounded(px(3.0))
                    .bg(rgb(dot_color)),
            )
            .child(index_label),
    );

    if let Some(mb) = ram_mb {
        right = right.child(
            div()
                .h(px(22.0))
                .px(px(8.0))
                .flex()
                .items_center()
                .rounded(px(6.0))
                .bg(theme.bg_card())
                .border_1()
                .border_color(rgb(theme.border_subtle))
                .text_xs()
                .text_color(rgb(theme.text_muted))
                .child(format!("RAM: {mb} MB")),
        );
    }

    let switcher = div()
        .h(px(24.0))
        .p(px(2.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .rounded(px(6.0))
        .bg(theme.bg_card())
        .border_1()
        .border_color(rgb(theme.border_subtle))
        .child(view_mode_btn(
            "status-view-details",
            AppIcon::LayoutList,
            ViewMode::Details,
            view_mode == ViewMode::Details,
            theme,
            Rc::clone(&on_view),
        ))
        .child(view_mode_btn(
            "status-view-list",
            AppIcon::List,
            ViewMode::List,
            view_mode == ViewMode::List,
            theme,
            Rc::clone(&on_view),
        ))
        .child(view_mode_btn(
            "status-view-grid",
            AppIcon::LayoutGrid,
            ViewMode::LargeIcons,
            view_mode == ViewMode::LargeIcons,
            theme,
            on_view,
        ));

    right = right.child(switcher);

    div()
        .h(px(32.0))
        .w_full()
        .px(px(16.0))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .bg(theme.bg_chrome())
        .border_t_1()
        .border_color(rgb(theme.border_subtle))
        .child(left)
        .child(right)
        .into_any_element()
}

fn view_mode_btn(
    id: &'static str,
    icon: AppIcon,
    target: ViewMode,
    active: bool,
    theme: FluentTheme,
    on_set_view: SetViewCallback,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let fg = if active {
        theme.accent
    } else {
        theme.text_muted
    };
    let mut btn = div()
        .id(id)
        .w(px(24.0))
        .h(px(20.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.0))
        .cursor_pointer()
        .on_click(move |_, window, cx| {
            on_set_view(target, window, cx);
        })
        .child(render_icon(icon, 13.0, fg));

    if active {
        btn = btn.bg(theme.selection_bg());
    } else {
        btn = btn.hover(|s| s.bg(theme.hover_bg()));
    }
    btn
}
