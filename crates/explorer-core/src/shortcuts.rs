//! User-customizable keyboard shortcut definitions, defaults, and GPUI keystroke normalization.

use std::collections::BTreeMap;

use crate::i18n::TextKey;

/// Configurable keyboard shortcut action identifiers in `ExplorerRS`.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum ShortcutAction {
    /// Open a new tab (`ctrl-t`).
    NewTab,
    /// Close the active tab (`ctrl-w`).
    CloseTab,
    /// Cycle to the next tab (`ctrl-tab`).
    NextTab,
    /// Open a new `ExplorerRS` window (`ctrl-n`).
    NewWindow,
    /// Focus the editable address bar (`ctrl-l`).
    FocusAddressBar,
    /// Focus the instant search box (`ctrl-f`).
    FocusSearch,
    /// Navigate back in history (`alt-left`).
    NavigateBack,
    /// Navigate forward in history (`alt-right`).
    NavigateForward,
    /// Navigate up to the parent folder (`alt-up`).
    NavigateUp,
    /// Refresh the active pane (`f5`).
    Refresh,
    /// Toggle the Preview drawer (`alt-p`).
    TogglePreview,
    /// Toggle the AI Organizer drawer (`ctrl-shift-o`).
    ToggleAiOrganizer,
    /// Open an additional split pane (`f3`).
    SplitPane,
    /// Close the active split pane (`ctrl-shift-w`).
    CloseSplitPane,
    /// Focus the next split pane (`f6`).
    FocusNextPane,
    /// Open the Workspaces manager & switcher (`ctrl-shift-k`).
    OpenWorkspaces,
    /// Create a new folder (`ctrl-shift-n`).
    NewFolder,
    /// Rename the selected item inline (`f2`).
    Rename,
    /// Open the Fluent 2 Properties modal (`alt-enter`).
    Properties,
    /// Move selected items to Recycle Bin (`delete`).
    Delete,
    /// Permanently delete selected items (`shift-delete`).
    DeletePermanent,
}

impl ShortcutAction {
    /// Exhaustive list of all customizable shortcut actions in display order.
    pub const ALL: &'static [Self] = &[
        Self::NewTab,
        Self::CloseTab,
        Self::NextTab,
        Self::NewWindow,
        Self::FocusAddressBar,
        Self::FocusSearch,
        Self::NavigateBack,
        Self::NavigateForward,
        Self::NavigateUp,
        Self::Refresh,
        Self::TogglePreview,
        Self::ToggleAiOrganizer,
        Self::SplitPane,
        Self::CloseSplitPane,
        Self::FocusNextPane,
        Self::OpenWorkspaces,
        Self::NewFolder,
        Self::Rename,
        Self::Properties,
        Self::Delete,
        Self::DeletePermanent,
    ];

    /// Stable TOML key persisted inside [`crate::AppSettings::shortcuts`].
    #[must_use]
    pub const fn config_key(self) -> &'static str {
        match self {
            Self::NewTab => "new_tab",
            Self::CloseTab => "close_tab",
            Self::NextTab => "next_tab",
            Self::NewWindow => "new_window",
            Self::FocusAddressBar => "focus_address_bar",
            Self::FocusSearch => "focus_search",
            Self::NavigateBack => "navigate_back",
            Self::NavigateForward => "navigate_forward",
            Self::NavigateUp => "navigate_up",
            Self::Refresh => "refresh",
            Self::TogglePreview => "toggle_preview",
            Self::ToggleAiOrganizer => "toggle_ai_organizer",
            Self::SplitPane => "split_pane",
            Self::CloseSplitPane => "close_split_pane",
            Self::FocusNextPane => "focus_next_pane",
            Self::OpenWorkspaces => "open_workspaces",
            Self::NewFolder => "new_folder",
            Self::Rename => "rename",
            Self::Properties => "properties",
            Self::Delete => "delete",
            Self::DeletePermanent => "delete_permanent",
        }
    }

    /// Default GPUI keybinding string for this action.
    #[must_use]
    pub const fn default_binding(self) -> &'static str {
        match self {
            Self::NewTab => "ctrl-t",
            Self::CloseTab => "ctrl-w",
            Self::NextTab => "ctrl-tab",
            Self::NewWindow => "ctrl-n",
            Self::FocusAddressBar => "ctrl-l",
            Self::FocusSearch => "ctrl-f",
            Self::NavigateBack => "alt-left",
            Self::NavigateForward => "alt-right",
            Self::NavigateUp => "alt-up",
            Self::Refresh => "f5",
            Self::TogglePreview => "alt-p",
            Self::ToggleAiOrganizer => "ctrl-shift-o",
            Self::SplitPane => "f3",
            Self::CloseSplitPane => "ctrl-shift-w",
            Self::FocusNextPane => "f6",
            Self::OpenWorkspaces => "ctrl-shift-k",
            Self::NewFolder => "ctrl-shift-n",
            Self::Rename => "f2",
            Self::Properties => "alt-enter",
            Self::Delete => "delete",
            Self::DeletePermanent => "shift-delete",
        }
    }

    /// Localized label [`TextKey`] for displaying this action in the Shortcuts settings panel.
    #[must_use]
    pub const fn label_key(self) -> TextKey {
        match self {
            Self::NewTab => TextKey::NewTab,
            Self::CloseTab => TextKey::CloseTab,
            Self::NextTab => TextKey::ShortcutNextTab,
            Self::NewWindow => TextKey::ShortcutNewWindow,
            Self::FocusAddressBar => TextKey::ShortcutFocusAddress,
            Self::FocusSearch => TextKey::ShortcutFocusSearch,
            Self::NavigateBack => TextKey::Back,
            Self::NavigateForward => TextKey::Forward,
            Self::NavigateUp => TextKey::Up,
            Self::Refresh => TextKey::Refresh,
            Self::TogglePreview => TextKey::Preview,
            Self::ToggleAiOrganizer => TextKey::AiOrganizer,
            Self::SplitPane => TextKey::SplitPane,
            Self::CloseSplitPane => TextKey::CloseSplitPane,
            Self::FocusNextPane => TextKey::ShortcutFocusNextPane,
            Self::OpenWorkspaces => TextKey::Workspaces,
            Self::NewFolder => TextKey::NewFolder,
            Self::Rename => TextKey::Rename,
            Self::Properties => TextKey::Properties,
            Self::Delete => TextKey::Delete,
            Self::DeletePermanent => TextKey::DeleteConfirmTitlePermanent,
        }
    }
}

/// Returns the effective GPUI keybinding string for `action`, honoring a valid user override when
/// present and falling back to [`ShortcutAction::default_binding`].
#[must_use]
pub fn effective_shortcut_binding(
    action: ShortcutAction,
    overrides: &BTreeMap<String, String>,
) -> &str {
    if let Some(custom) = overrides.get(action.config_key())
        && is_valid_shortcut_binding(custom)
    {
        return custom.as_str();
    }
    action.default_binding()
}

/// Normalizes a raw shortcut string (trimming, lowercasing, deduplicating standard modifiers in
/// `ctrl-alt-shift-<key>` order). Returns `None` if no valid primary key is present.
#[must_use]
pub fn normalize_shortcut_binding(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }

    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut key_part: Option<&str> = None;

    for token in trimmed.split(['-', '+']) {
        let t = token.trim();
        if t.is_empty() {
            continue;
        }
        match t {
            "ctrl" | "control" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            _ => {
                if key_part.is_some() {
                    return None;
                }
                key_part = Some(t);
            }
        }
    }

    let key = key_part?;
    if !is_valid_primary_key(key) {
        return None;
    }

    let mut parts = Vec::with_capacity(4);
    if ctrl {
        parts.push("ctrl");
    }
    if alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    parts.push(key);
    Some(parts.join("-"))
}

/// Returns `true` when `binding` is a well-formed GPUI shortcut string.
#[must_use]
pub fn is_valid_shortcut_binding(binding: &str) -> bool {
    normalize_shortcut_binding(binding).is_some()
}

/// Formats a normalized GPUI binding (such as `"ctrl-shift-k"`) into a clean display badge string
/// (`"Ctrl + Shift + K"`).
#[must_use]
pub fn format_shortcut_display(binding: &str) -> String {
    binding
        .split('-')
        .filter(|s| !s.is_empty())
        .map(|part| match part {
            "ctrl" => "Ctrl".to_owned(),
            "alt" => "Alt".to_owned(),
            "shift" => "Shift".to_owned(),
            "delete" => "Del".to_owned(),
            "backspace" => "Backspace".to_owned(),
            "enter" => "Enter".to_owned(),
            "escape" => "Esc".to_owned(),
            "tab" => "Tab".to_owned(),
            "space" => "Space".to_owned(),
            "left" => "←".to_owned(),
            "right" => "→".to_owned(),
            "up" => "↑".to_owned(),
            "down" => "↓".to_owned(),
            other => other.to_ascii_uppercase(),
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

fn is_valid_primary_key(key: &str) -> bool {
    if key.len() == 1 {
        let ch = key.as_bytes()[0];
        return ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                b'[' | b']' | b';' | b'\'' | b',' | b'.' | b'/' | b'\\' | b'-' | b'=' | b'`'
            );
    }
    if let Some(num) = key.strip_prefix('f')
        && let Ok(n) = num.parse::<u8>()
        && (1..=12).contains(&n)
    {
        return true;
    }
    matches!(
        key,
        "enter"
            | "tab"
            | "space"
            | "backspace"
            | "delete"
            | "escape"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "left"
            | "right"
            | "up"
            | "down"
            | "insert"
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{
        ShortcutAction, effective_shortcut_binding, format_shortcut_display,
        normalize_shortcut_binding,
    };

    #[test]
    fn all_default_shortcuts_are_valid_and_distinct_config_keys() {
        let mut keys = std::collections::HashSet::new();
        for &action in ShortcutAction::ALL {
            assert!(
                keys.insert(action.config_key()),
                "duplicate config key for {action:?}"
            );
            assert!(
                normalize_shortcut_binding(action.default_binding()).is_some(),
                "invalid default binding for {action:?}"
            );
        }
    }

    #[test]
    fn normalizes_and_formats_custom_shortcut_bindings() {
        assert_eq!(
            normalize_shortcut_binding("Shift+Ctrl+K").as_deref(),
            Some("ctrl-shift-k")
        );
        assert_eq!(normalize_shortcut_binding("F4").as_deref(), Some("f4"));
        assert_eq!(normalize_shortcut_binding("ctrl-alt-"), None);
        assert_eq!(normalize_shortcut_binding(""), None);
        assert_eq!(format_shortcut_display("ctrl-shift-k"), "Ctrl + Shift + K");
        assert_eq!(format_shortcut_display("alt-left"), "Alt + ←");

        let mut map = BTreeMap::new();
        map.insert("new_tab".to_owned(), "ctrl-shift-t".to_owned());
        assert_eq!(
            effective_shortcut_binding(ShortcutAction::NewTab, &map),
            "ctrl-shift-t"
        );
        assert_eq!(
            effective_shortcut_binding(ShortcutAction::CloseTab, &map),
            "ctrl-w"
        );
    }
}
