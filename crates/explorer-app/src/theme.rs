//! Fluent 2 Light and Dark theme tokens for `ExplorerRS`.

use explorer_core::ThemePreference;
use gpui_kit::{Rgba, rgba};

/// Resolved Fluent 2 UI color palette and DWM dark-mode flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FluentTheme {
    /// Whether Windows DWM immersive dark mode should be enabled.
    pub dwm_dark: bool,
    /// Primary window Mica base color (`0x00RR_GGBB`).
    pub background: u32,
    /// Elevated surface / card / input color (`0x00RR_GGBB`).
    pub surface: u32,
    /// Elevated content canvas color (`0x00RR_GGBB`).
    pub canvas: u32,
    /// Hover surface color (`0x00RR_GGBB`).
    pub surface_hover: u32,
    /// Primary high-contrast foreground color (`0x00RR_GGBB`).
    pub text_primary: u32,
    /// Secondary foreground color (`0x00RR_GGBB`).
    pub text_secondary: u32,
    /// Muted / caption text color (`0x00RR_GGBB`).
    pub text_muted: u32,
    /// Crisp 1px border color (`0x00RR_GGBB`).
    pub border: u32,
    /// Subtle inner divider color (`0x00RR_GGBB`).
    pub border_subtle: u32,
    /// Primary Fluent accent color (`0x00RR_GGBB`).
    pub accent: u32,
    /// Semantic success color (`0x00RR_GGBB`).
    pub success: u32,
    /// Semantic warning color (`0x00RR_GGBB`).
    pub warning: u32,
    /// Semantic danger / destructive color (`0x00RR_GGBB`).
    pub danger: u32,
}

impl FluentTheme {
    /// Returns the Fluent 2 Dark palette with distinct layered depth.
    #[must_use]
    pub const fn dark() -> Self {
        Self {
            dwm_dark: true,
            background: 0x0015_171C,
            surface: 0x0022_252E,
            canvas: 0x001B_1D24,
            surface_hover: 0x002B_2F3A,
            text_primary: 0x00F3_F4F6,
            text_secondary: 0x00B8_C0CC,
            text_muted: 0x0080_8999,
            border: 0x0030_3542,
            border_subtle: 0x0026_2A34,
            accent: 0x0060_CDFF,
            success: 0x0034_D399,
            warning: 0x00FB_BF24,
            danger: 0x00F8_7171,
        }
    }

    /// Returns the Fluent 2 Light palette with soft elevation.
    #[must_use]
    pub const fn light() -> Self {
        Self {
            dwm_dark: false,
            background: 0x00F0_F3F8,
            surface: 0x00FF_FFFF,
            canvas: 0x00FC_FDFF,
            surface_hover: 0x00E9_EEF6,
            text_primary: 0x000F_172A,
            text_secondary: 0x0033_4155,
            text_muted: 0x0064_748B,
            border: 0x00DC_E3EE,
            border_subtle: 0x00E8_EEF6,
            accent: 0x0000_67C0,
            success: 0x0005_9669,
            warning: 0x00D9_7706,
            danger: 0x00DC_2626,
        }
    }

    /// Resolves the active [`FluentTheme`] for `preference` given an explicit `system_dark` flag.
    #[must_use]
    pub const fn resolve(preference: ThemePreference, system_dark: bool) -> Self {
        match preference {
            ThemePreference::System => {
                if system_dark {
                    Self::dark()
                } else {
                    Self::light()
                }
            }
            ThemePreference::Light => Self::light(),
            ThemePreference::Dark => Self::dark(),
        }
    }

    /// Resolves the active [`FluentTheme`] for `preference` by querying Windows system settings.
    #[must_use]
    pub fn for_preference(preference: ThemePreference) -> Self {
        Self::resolve(preference, crate::win32_chrome::detect_system_dark_mode())
    }

    /// Synchronizes `gpui-component` and `gpui-base` global theme mode (`Dark` / `Light`) so
    /// native inputs (address bar, search box, inline rename, settings) and scrollbars use
    /// matching foreground, placeholder, caret, and selection colors.
    pub fn sync_gpui_theme(self, cx: &mut gpui_kit::App) {
        crate::win32_chrome::apply_process_dark_mode(self.dwm_dark);
        let mode = if self.dwm_dark {
            gpui_kit::component::ThemeMode::Dark
        } else {
            gpui_kit::component::ThemeMode::Light
        };
        gpui_kit::component::Theme::change(mode, None, cx);
    }

    /// Translucent window root background allowing Windows 11 Mica Alt backdrop to show through.
    #[must_use]
    pub fn bg_mica(self) -> Rgba {
        let alpha = if self.dwm_dark { 0xCC } else { 0xC8 };
        rgba((self.background << 8) | alpha)
    }

    /// Translucent chrome background for titlebar, toolbar, sidebar, and status bar.
    #[must_use]
    pub fn bg_chrome(self) -> Rgba {
        let alpha = if self.dwm_dark { 0xB8 } else { 0xB4 };
        rgba((self.background << 8) | alpha)
    }

    /// Slightly lifted toolbar band surface distinguishing navigation & command chrome from the tab bar.
    #[must_use]
    pub fn bg_toolbar(self) -> Rgba {
        let alpha = if self.dwm_dark { 0xD8 } else { 0xDC };
        rgba((self.canvas << 8) | alpha)
    }

    /// Elevated rounded content canvas background for file lists and the This PC dashboard.
    #[must_use]
    pub fn bg_canvas(self) -> Rgba {
        let alpha = if self.dwm_dark { 0xEB } else { 0xEE };
        rgba((self.canvas << 8) | alpha)
    }

    /// Subtle translucent content surface for lists, drawers, and cards.
    #[must_use]
    pub fn surface_translucent(self) -> Rgba {
        let alpha = if self.dwm_dark { 0xE6 } else { 0xEE };
        rgba((self.canvas << 8) | alpha)
    }

    /// Elevated interactive card background (This PC folders, drives, command pills).
    #[must_use]
    pub fn bg_card(self) -> Rgba {
        let alpha = if self.dwm_dark { 0xD4 } else { 0xF2 };
        rgba((self.surface << 8) | alpha)
    }

    /// Lifted hover background for interactive cards and tiles.
    #[must_use]
    pub fn bg_card_hover(self) -> Rgba {
        let alpha = if self.dwm_dark { 0xEC } else { 0xFA };
        rgba((self.surface_hover << 8) | alpha)
    }

    /// Input capsule background (address bar & search box).
    #[must_use]
    pub fn bg_input(self) -> Rgba {
        let alpha = if self.dwm_dark { 0xE2 } else { 0xF5 };
        rgba((self.surface << 8) | alpha)
    }

    /// Translucent accent tint for selected rows, tiles, and active navigation items.
    #[must_use]
    pub fn selection_bg(self) -> Rgba {
        let alpha = if self.dwm_dark { 0x2E } else { 0x22 };
        rgba((self.accent << 8) | alpha)
    }

    /// Subtle accent border for selected items or highlighted pills.
    #[must_use]
    pub fn selection_border(self) -> Rgba {
        let alpha = if self.dwm_dark { 0x58 } else { 0x48 };
        rgba((self.accent << 8) | alpha)
    }

    /// Subtle translucent hover background for list rows, sidebar items, and menu rows.
    #[must_use]
    pub fn hover_bg(self) -> Rgba {
        let alpha = if self.dwm_dark { 0x9E } else { 0xA8 };
        rgba((self.surface_hover << 8) | alpha)
    }

    /// Subtle translucent danger tint for destructive hover states.
    #[must_use]
    pub fn danger_hover_bg(self) -> Rgba {
        rgba((self.danger << 8) | 0x26)
    }

    /// Luminous soft accent pill fill for the flagship AI Organizer button.
    #[must_use]
    pub fn ai_pill_bg(self, active: bool) -> Rgba {
        let alpha = if active {
            0x44
        } else if self.dwm_dark {
            0x22
        } else {
            0x1A
        };
        rgba((self.accent << 8) | alpha)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_palette_and_dwm_dark_flag_on_system_theme_toggle() {
        let dark = FluentTheme::resolve(ThemePreference::System, true);
        assert!(dark.dwm_dark);
        assert_eq!(dark, FluentTheme::dark());

        let light = FluentTheme::resolve(ThemePreference::System, false);
        assert!(!light.dwm_dark);
        assert_eq!(light, FluentTheme::light());
    }
}
