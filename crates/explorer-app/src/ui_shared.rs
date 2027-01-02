//! Shared Fluent 2 UI building blocks reused across modals, drawers, sidebar, and file views.
//!
//! Centralizes common widgets (themed text inputs, drive capacity colors, pill buttons, toggle
//! rows, section cards, and dividers) so styling stays uniform across Dark and Light modes without
//! duplicating component markup across modules.

use gpui_kit::base::StyledExt;
use gpui_kit::component::Sizable;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::{
    App, Div, ElementId, Entity, InteractiveElement, ParentElement, Stateful,
    StatefulInteractiveElement, Styled, Window, div, px, rgb, rgba,
};

use crate::theme::FluentTheme;

/// High-contrast foreground color used for labels placed directly on [`FluentTheme::accent`].
#[must_use]
pub const fn primary_fg_color(theme: FluentTheme) -> u32 {
    if theme.dwm_dark {
        0x000F_172A
    } else {
        0x00FF_FFFF
    }
}

/// Returns a capacity-proportional Fluent 2 bar color for a drive usage ratio in `0.0..=1.0`.
///
/// - `< 65%`  → Fluent Blue (`#38BDF8`, plenty of free space)
/// - `65–79%` → Warm Amber (`#F59E0B`, moderately full)
/// - `>= 80%` → Alert Red (`#EF4444`, nearly full / low space)
#[must_use]
pub fn drive_usage_color(used_ratio: f32) -> u32 {
    if used_ratio >= 0.80 {
        0x00EF_4444
    } else if used_ratio >= 0.65 {
        0x00F5_9E0B
    } else {
        0x0038_BDF8
    }
}

/// Returns the percentage text color matching [`drive_usage_color`] when a drive is getting full.
#[must_use]
pub fn drive_pct_color(used_ratio: f32, theme: FluentTheme) -> u32 {
    if used_ratio >= 0.65 {
        drive_usage_color(used_ratio)
    } else {
        theme.text_muted
    }
}

/// Renders a Fluent 2 dark/light-aware text input capsule.
///
/// Uses `.appearance(false)` on `gpui_kit::component::Input` inside a themed container so text
/// fields never inherit a stark white background in dark mode.
#[must_use]
pub fn themed_input(state: &Entity<InputState>, theme: FluentTheme, cleanable: bool) -> Div {
    let input = Input::new(state)
        .small()
        .cleanable(cleanable)
        .appearance(false)
        .px(px(0.0))
        .py(px(0.0))
        .h_full()
        .text_xs()
        .text_color(rgb(theme.text_primary));

    div()
        .w_full()
        .h(px(30.0))
        .px(px(9.0))
        .rounded(px(7.0))
        .bg(theme.bg_input())
        .border_1()
        .border_color(rgb(theme.border))
        .flex()
        .flex_row()
        .items_center()
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .flex()
                .items_center()
                .child(input),
        )
}

/// Compact inline variant of [`themed_input`] sized for inline file/category renaming.
#[must_use]
pub fn themed_inline_input(state: &Entity<InputState>, theme: FluentTheme) -> Div {
    let input = Input::new(state)
        .small()
        .cleanable(false)
        .appearance(false)
        .px(px(0.0))
        .py(px(0.0))
        .h_full()
        .text_xs()
        .text_color(rgb(theme.text_primary));

    div()
        .w_full()
        .h(px(24.0))
        .px(px(6.0))
        .rounded(px(5.0))
        .bg(theme.bg_input())
        .border_1()
        .border_color(rgb(theme.accent))
        .flex()
        .flex_row()
        .items_center()
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .flex()
                .items_center()
                .child(input),
        )
}

/// Renders a Fluent 2 pill toggle / action button.
#[must_use]
pub fn fluent_pill_btn(
    id: impl Into<ElementId>,
    label: &str,
    active: bool,
    theme: FluentTheme,
) -> Stateful<Div> {
    div()
        .id(id)
        .px(px(9.0))
        .py(px(5.0))
        .rounded(px(6.0))
        .cursor_pointer()
        .border_1()
        .border_color(if active {
            rgb(theme.accent)
        } else {
            rgb(theme.border)
        })
        .bg(if active {
            theme.selection_bg()
        } else {
            theme.bg_card()
        })
        .hover(|s| s.bg(theme.bg_card_hover()))
        .text_xs()
        .font_medium()
        .text_color(rgb(if active {
            theme.accent
        } else {
            theme.text_primary
        }))
        .child(label.to_owned())
}

/// Renders an interactive Fluent 2 toggle switch row (`label` on the left, pill switch on the right).
#[must_use]
pub fn fluent_toggle_row(
    id: impl Into<ElementId>,
    label: &str,
    enabled: bool,
    theme: FluentTheme,
    on_toggle: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let track_bg = if enabled {
        rgb(theme.accent)
    } else {
        rgb(theme.border)
    };
    let knob_bg = if enabled {
        rgb(primary_fg_color(theme))
    } else {
        rgb(theme.text_secondary)
    };

    div()
        .id(id)
        .w_full()
        .px(px(10.0))
        .py(px(7.0))
        .rounded(px(7.0))
        .bg(theme.bg_card())
        .border_1()
        .border_color(rgb(theme.border_subtle))
        .cursor_pointer()
        .hover(|s| s.bg(theme.bg_card_hover()))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .on_click(move |_, w, cx| on_toggle(w, cx))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .text_xs()
                .text_color(rgb(theme.text_primary))
                .child(label.to_owned()),
        )
        .child(
            div()
                .w(px(34.0))
                .h(px(18.0))
                .px(px(2.0))
                .rounded(px(9.0))
                .bg(track_bg)
                .flex()
                .flex_row()
                .items_center()
                .child(div().when_else_spacer(enabled))
                .child(div().w(px(14.0)).h(px(14.0)).rounded(px(7.0)).bg(knob_bg)),
        )
}

trait ToggleSpacerExt {
    fn when_else_spacer(self, enabled: bool) -> Self;
}

impl ToggleSpacerExt for Div {
    fn when_else_spacer(self, enabled: bool) -> Self {
        if enabled {
            self.flex_1()
        } else {
            self.w(px(0.0))
        }
    }
}

/// Renders a muted caption / section label.
#[must_use]
pub fn muted_label(text: &str, theme: FluentTheme) -> Div {
    div()
        .text_xs()
        .font_semibold()
        .text_color(rgb(theme.text_muted))
        .child(text.to_owned())
}

/// Renders a rounded bordered surface section card.
#[must_use]
pub fn section_card(theme: FluentTheme) -> Div {
    div()
        .w_full()
        .p(px(12.0))
        .rounded(px(9.0))
        .bg(theme.bg_card())
        .border_1()
        .border_color(rgb(theme.border_subtle))
        .flex()
        .flex_col()
        .gap(px(8.0))
}

/// Renders a subtle horizontal 1px divider line.
#[must_use]
pub fn divider_line(theme: FluentTheme) -> Div {
    div()
        .w_full()
        .h(px(1.0))
        .my(px(4.0))
        .bg(rgb(theme.border_subtle))
}

/// Renders a translucent tinted badge pill for compact status indicators.
#[must_use]
pub fn status_badge(label: &str, color: u32) -> Div {
    div()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .bg(rgba((color << 8) | 0x26))
        .text_xs()
        .font_semibold()
        .text_color(rgb(color))
        .child(label.to_owned())
}
