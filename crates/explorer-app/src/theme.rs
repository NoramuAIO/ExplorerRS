//! Fluent Light and Dark theme tokens for `ExplorerRS`.

use explorer_core::ThemePreference;

/// Resolved Fluent UI color palette and DWM dark-mode flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FluentTheme {
    /// Whether Windows DWM immersive dark mode should be enabled.
    pub dwm_dark: bool,
    /// Primary window background color (`0xRRGGBB`).
    pub background: u32,
    /// Elevated surface / card color (`0xRRGGBB`).
    pub surface: u32,
    /// Primary text foreground color (`0xRRGGBB`).
    pub text_primary: u32,
    /// Muted / secondary text color (`0xRRGGBB`).
    pub text_muted: u32,
    /// 1px hairline border color (`0xRRGGBB`).
    pub border: u32,
    /// Accent color (`0xRRGGBB`).
    pub accent: u32,
}

impl FluentTheme {
    /// Returns the Fluent Dark palette.
    #[must_use]
    pub const fn dark() -> Self {
        Self {
            dwm_dark: true,
            background: 0x0020_2020,
            surface: 0x002B_2B2B,
            text_primary: 0x00FF_FFFF,
            text_muted: 0x00A0_A0A0,
            border: 0x003D_3D3D,
            accent: 0x0060_CDFF,
        }
    }

    /// Returns the Fluent Light palette.
    #[must_use]
    pub const fn light() -> Self {
        Self {
            dwm_dark: false,
            background: 0x00F3_F3F3,
            surface: 0x00FF_FFFF,
            text_primary: 0x001A_1A1A,
            text_muted: 0x0061_6161,
            border: 0x00E5_E5E5,
            accent: 0x0000_67C0,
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
