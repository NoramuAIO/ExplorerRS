//! Fluent 2 Settings modal for General preferences, Default Windows File Explorer registration,
//! customizable Keyboard Shortcuts, RAM cache caps, AI provider profiles, and Windows Credential
//! Manager API keys.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use compact_str::CompactString;
use directories::ProjectDirs;
use explorer_ai::{ProviderConfig, ProviderKind};
use explorer_core::{
    AppSettings, GroupBy, Locale, MAX_JOURNAL_RETENTION, MAX_SEARCH_INDEX_MB,
    MAX_THUMBNAIL_CACHE_MB, MIN_JOURNAL_RETENTION, MIN_SEARCH_INDEX_MB, MIN_THUMBNAIL_CACHE_MB,
    PreviewSize, ShortcutAction, SortColumn, SortDirection, TextKey, ThemePreference,
    effective_shortcut_binding, format_shortcut_display, normalize_shortcut_binding, tr,
};
use explorer_fs::{
    CredentialStore, WindowsCredentialStore, discover_new_item_templates, discover_shell_tools,
    is_default_file_explorer, replace_file_atomic,
};
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, Entity, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, StatefulInteractiveElement, Styled, Window, deferred, div, px, rgb,
    rgba,
};
use serde::{Deserialize, Serialize};

use crate::ai_drawer::{UiAction, UiCallback};
use crate::context_menu::BUILTIN_MENU_ITEMS;
use crate::icons::{AppIcon, render_icon, render_tinted_badge};
use crate::theme::FluentTheme;
use crate::ui_shared::{fluent_pill_btn, fluent_toggle_row, section_card, themed_input};

/// Active section tab inside the Settings modal.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum SettingsTab {
    /// Language, theme, preview size, file extensions, pins, delete confirms, Default Explorer, and RAM caps.
    #[default]
    General,
    /// Right-click, Shift + Right-Click, custom commands, and `New >` menu customization.
    ContextMenu,
    /// Customizable application keyboard shortcuts.
    Shortcuts,
    /// AI Organizer provider profiles and Credential Manager API keys.
    AiProviders,
}

/// Non-secret AI provider profile store persisted as JSON alongside `settings.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderProfileStore {
    /// Configured provider profiles (never includes API keys).
    pub profiles: Vec<ProviderConfig>,
    /// Index of the active provider profile.
    pub active_index: usize,
}

impl Default for ProviderProfileStore {
    fn default() -> Self {
        Self {
            profiles: vec![
                ProviderConfig {
                    id: CompactString::from("ollama-local"),
                    kind: ProviderKind::OpenAiCompat,
                    base_url: "http://localhost:11434/v1".to_owned(),
                    model: "llama3.2".to_owned(),
                    is_local: true,
                },
                ProviderConfig {
                    id: CompactString::from("openai-cloud"),
                    kind: ProviderKind::OpenAiCompat,
                    base_url: "https://api.openai.com/v1".to_owned(),
                    model: "gpt-4o-mini".to_owned(),
                    is_local: false,
                },
                ProviderConfig {
                    id: CompactString::from("gemini-cloud"),
                    kind: ProviderKind::Gemini,
                    base_url: "https://generativelanguage.googleapis.com/v1beta".to_owned(),
                    model: "gemini-2.5-flash".to_owned(),
                    is_local: false,
                },
                ProviderConfig {
                    id: CompactString::from("claude-cloud"),
                    kind: ProviderKind::Claude,
                    base_url: "https://api.anthropic.com/v1".to_owned(),
                    model: "claude-3-5-haiku-latest".to_owned(),
                    is_local: false,
                },
            ],
            active_index: 0,
        }
    }
}

impl ProviderProfileStore {
    /// Returns the active [`ProviderConfig`].
    #[must_use]
    pub fn active_profile(&self) -> Option<&ProviderConfig> {
        self.profiles
            .get(self.active_index)
            .or_else(|| self.profiles.first())
    }
}

/// Resolves the default `ai_providers.json` path under the user config directory.
#[must_use]
pub fn default_providers_path() -> Option<PathBuf> {
    ProjectDirs::from("", "", "ExplorerRS").map(|dirs| dirs.config_dir().join("ai_providers.json"))
}

/// Loads [`ProviderProfileStore`] from `path`, falling back to defaults when missing.
#[must_use]
pub fn load_provider_profiles(path: &Path) -> ProviderProfileStore {
    let Ok(raw) = fs::read_to_string(path) else {
        return ProviderProfileStore::default();
    };
    let mut store: ProviderProfileStore =
        serde_json::from_str(&raw).unwrap_or_else(|_| ProviderProfileStore::default());
    if store.profiles.is_empty() {
        return ProviderProfileStore::default();
    }
    if store.active_index >= store.profiles.len() {
        store.active_index = 0;
    }
    for prof in &mut store.profiles {
        if prof.kind != ProviderKind::OpenAiCompat {
            prof.is_local = false;
        }
    }
    store
}

/// Atomically persists non-secret [`ProviderProfileStore`] JSON to `path`.
pub fn save_provider_profiles_atomic(
    path: &Path,
    store: &ProviderProfileStore,
) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("invalid provider store path".to_owned());
    };
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let tmp_path = parent.join(format!("ai_providers.{}.tmp", std::process::id()));
    let payload = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|e| e.to_string())?;
        file.write_all(payload.as_bytes())
            .map_err(|e| e.to_string())?;
        file.sync_data().map_err(|e| e.to_string())?;
    }
    replace_file_atomic(&tmp_path, path).map_err(|e| e.to_string())?;
    Ok(())
}

/// Returns the logical credential key for a provider profile ID.
#[must_use]
pub fn credential_key_for_provider(id: &str) -> String {
    format!("ai_provider_{id}")
}

/// Reads a provider's API key from [`WindowsCredentialStore`].
#[must_use]
pub fn read_provider_api_key(id: &str) -> Option<String> {
    WindowsCredentialStore
        .get_secret(&credential_key_for_provider(id))
        .ok()
        .flatten()
}

/// Converts a GPUI [`KeyDownEvent`] into a normalized GPUI shortcut binding string (such as
/// `"ctrl-shift-k"` or `"f4"`), ignoring bare modifier presses.
#[must_use]
pub fn key_event_to_shortcut(event: &KeyDownEvent) -> Option<String> {
    let key = event.keystroke.key.to_ascii_lowercase();
    if matches!(
        key.as_str(),
        "control" | "shift" | "alt" | "platform" | "meta" | "super" | "fn" | "capslock"
    ) {
        return None;
    }
    let mods = &event.keystroke.modifiers;
    let mut parts = Vec::with_capacity(4);
    if mods.control {
        parts.push("ctrl");
    }
    if mods.alt {
        parts.push("alt");
    }
    if mods.shift {
        parts.push("shift");
    }
    parts.push(key.as_str());
    normalize_shortcut_binding(&parts.join("-"))
}

/// State backing the Settings modal dialog.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Independent Settings modal UI flags (open, saved key, default explorer, draft shift toggle)"
)]
#[derive(Debug, Clone, Default)]
pub struct SettingsModalState {
    /// Whether the modal overlay is currently visible.
    pub is_open: bool,
    /// Currently active Settings section tab.
    pub active_tab: SettingsTab,
    /// Editable copy of [`AppSettings`] committed on Save.
    pub draft_settings: AppSettings,
    /// Editable copy of AI provider profiles.
    pub provider_store: ProviderProfileStore,
    /// Whether the currently selected provider has a key stored in Windows Credential Manager.
    pub has_saved_key: bool,
    /// Whether `ExplorerRS` is currently registered as the per-user default Windows file explorer.
    pub is_default_explorer: bool,
    /// Shortcut action currently capturing a live keystroke, if any.
    pub recording_shortcut: Option<ShortcutAction>,
    /// Draft "Shift-only" toggle for the new custom context menu item form.
    pub draft_custom_shift_only: bool,
    /// Transient error/status feedback shown inside the modal.
    pub status_message: Option<String>,
}

impl SettingsModalState {
    /// Opens the modal seeded from `settings` and `provider_store`.
    pub fn open(&mut self, settings: &AppSettings, provider_store: &ProviderProfileStore) {
        self.is_open = true;
        self.draft_settings = settings.clone();
        self.provider_store = provider_store.clone();
        self.recording_shortcut = None;
        self.status_message = None;
        self.is_default_explorer = is_default_file_explorer();
        self.refresh_key_presence();
    }

    /// Refreshes `has_saved_key` from Windows Credential Manager for the active profile.
    pub fn refresh_key_presence(&mut self) {
        self.has_saved_key = self
            .provider_store
            .active_profile()
            .and_then(|p| read_provider_api_key(&p.id))
            .is_some_and(|k| !k.is_empty());
    }

    /// Stores `api_key` into Windows Credential Manager for the active profile.
    ///
    /// # Errors
    ///
    /// Returns an error message if `WindowsCredentialStore::set_secret` fails.
    pub fn save_active_api_key(&mut self, api_key: &str) -> Result<(), String> {
        let Some(profile) = self.provider_store.active_profile() else {
            return Ok(());
        };
        let key = credential_key_for_provider(&profile.id);
        match WindowsCredentialStore.set_secret(&key, api_key.trim()) {
            Ok(()) => {
                self.has_saved_key = true;
                self.status_message = None;
                Ok(())
            }
            Err(err) => {
                let msg = err.to_string();
                self.status_message = Some(msg.clone());
                Err(msg)
            }
        }
    }

    /// Deletes the stored API key from Windows Credential Manager for the active profile.
    pub fn clear_active_api_key(&mut self) {
        let Some(profile) = self.provider_store.active_profile() else {
            return;
        };
        let key = credential_key_for_provider(&profile.id);
        match WindowsCredentialStore.delete_secret(&key) {
            Ok(()) => {
                self.has_saved_key = false;
                self.status_message = None;
            }
            Err(err) => {
                self.status_message = Some(err.to_string());
            }
        }
    }

    /// Adds a new custom provider profile and selects it.
    pub fn add_custom_profile(&mut self) {
        let n = self.provider_store.profiles.len() + 1;
        let id = CompactString::from(format!("custom-{n}"));
        self.provider_store.profiles.push(ProviderConfig {
            id,
            kind: ProviderKind::OpenAiCompat,
            base_url: "http://localhost:11434/v1".to_owned(),
            model: "llama3.2".to_owned(),
            is_local: true,
        });
        self.provider_store.active_index = self.provider_store.profiles.len() - 1;
        self.refresh_key_presence();
    }
}

/// Callback invoked when a shortcut keydown is captured during live recording.
pub type ShortcutKeyCallback = Box<dyn Fn(&KeyDownEvent, &mut Window, &mut App)>;

/// Callback bundle for [`render_settings_modal`].
#[allow(clippy::struct_field_names)]
pub struct SettingsModalCallbacks {
    pub on_close: UiAction,
    pub on_save: UiAction,
    pub on_set_tab: UiCallback<SettingsTab>,
    pub on_set_locale: UiCallback<Locale>,
    pub on_set_theme: UiCallback<ThemePreference>,
    pub on_set_default_sort: UiCallback<(SortColumn, SortDirection)>,
    pub on_set_default_group_by: UiCallback<GroupBy>,
    pub on_set_preview_size: UiCallback<PreviewSize>,
    pub on_toggle_show_preview_metadata: UiAction,
    pub on_toggle_show_extensions: UiAction,
    pub on_add_address_command: UiAction,
    pub on_toggle_address_command: UiCallback<usize>,
    pub on_remove_address_command: UiCallback<usize>,
    pub on_set_max_pinned_unlimited: UiAction,
    pub on_adjust_max_pinned: UiCallback<isize>,
    pub on_toggle_confirm_move_recycle: UiAction,
    pub on_toggle_confirm_recycle_delete: UiAction,
    pub on_adjust_thumb_mb: UiCallback<i16>,
    pub on_adjust_search_mb: UiCallback<i16>,
    pub on_adjust_journal_retention: UiCallback<isize>,
    pub on_set_default_explorer: UiAction,
    pub on_restore_windows_explorer: UiAction,
    pub on_open_windows_default_apps: UiAction,
    pub on_toggle_menu_item: UiCallback<(String, bool)>,
    pub on_toggle_menu_item_shift: UiCallback<(String, bool)>,
    pub on_toggle_draft_custom_shift: UiAction,
    pub on_add_custom_menu_item: UiAction,
    pub on_toggle_custom_menu_item: UiCallback<usize>,
    pub on_remove_custom_menu_item: UiCallback<usize>,
    pub on_toggle_new_template: UiCallback<String>,
    pub on_add_custom_new_item: UiAction,
    pub on_remove_custom_new_item: UiCallback<usize>,
    pub on_begin_record_shortcut: UiCallback<ShortcutAction>,
    pub on_capture_shortcut_key: ShortcutKeyCallback,
    pub on_reset_shortcut: UiCallback<ShortcutAction>,
    pub on_reset_all_shortcuts: UiAction,
    pub on_select_profile: UiCallback<usize>,
    pub on_add_profile: UiAction,
    pub on_set_provider_kind: UiCallback<ProviderKind>,
    pub on_toggle_provider_local: UiAction,
    pub on_save_api_key: UiAction,
    pub on_clear_api_key: UiAction,
}

/// Renders the Settings modal overlay when [`SettingsModalState::is_open`] is `true`.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Four-tab Fluent 2 Settings modal composes General, Context & New, Shortcuts, and AI Providers sections"
)]
pub fn render_settings_modal(
    state: &SettingsModalState,
    focus_handle: &FocusHandle,
    base_url_input: &Entity<InputState>,
    model_input: &Entity<InputState>,
    api_key_input: &Entity<InputState>,
    custom_label_input: &Entity<InputState>,
    custom_cmd_input: &Entity<InputState>,
    custom_args_input: &Entity<InputState>,
    new_label_input: &Entity<InputState>,
    new_ext_input: &Entity<InputState>,
    addr_trigger_input: &Entity<InputState>,
    addr_cmd_input: &Entity<InputState>,
    addr_args_input: &Entity<InputState>,
    theme: FluentTheme,
    locale: Locale,
    cb: SettingsModalCallbacks,
) -> Option<AnyElement> {
    if !state.is_open {
        return None;
    }

    let on_close = Rc::new(cb.on_close);
    let on_close_bg_l = Rc::clone(&on_close);
    let on_close_bg_r = Rc::clone(&on_close);
    let on_close_x = Rc::clone(&on_close);
    let on_save = cb.on_save;
    let on_tab = Rc::new(cb.on_set_tab);
    let on_capture = cb.on_capture_shortcut_key;

    let tab_btn = |id: &'static str, tab: SettingsTab, key: TextKey| {
        let active = state.active_tab == tab;
        let cb_t = Rc::clone(&on_tab);
        div()
            .id(id)
            .px(px(12.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .cursor_pointer()
            .border_1()
            .border_color(if active {
                theme.selection_border()
            } else {
                rgb(theme.border_subtle)
            })
            .bg(if active {
                theme.selection_bg()
            } else {
                theme.bg_card()
            })
            .text_xs()
            .font_medium()
            .text_color(rgb(if active {
                theme.accent
            } else {
                theme.text_secondary
            }))
            .hover(|s| s.bg(theme.bg_card_hover()))
            .on_click(move |_, w, cx| cb_t(tab, w, cx))
            .child(tr(locale, key))
    };

    let body_content = match state.active_tab {
        SettingsTab::General => render_general_tab(
            state,
            addr_trigger_input,
            addr_cmd_input,
            addr_args_input,
            theme,
            locale,
            cb.on_set_locale,
            cb.on_set_theme,
            cb.on_set_default_sort,
            cb.on_set_default_group_by,
            cb.on_set_preview_size,
            cb.on_toggle_show_preview_metadata,
            cb.on_toggle_show_extensions,
            cb.on_add_address_command,
            cb.on_toggle_address_command,
            cb.on_remove_address_command,
            cb.on_set_max_pinned_unlimited,
            cb.on_adjust_max_pinned,
            cb.on_toggle_confirm_move_recycle,
            cb.on_toggle_confirm_recycle_delete,
            cb.on_adjust_thumb_mb,
            cb.on_adjust_search_mb,
            cb.on_adjust_journal_retention,
            cb.on_set_default_explorer,
            cb.on_restore_windows_explorer,
            cb.on_open_windows_default_apps,
        ),
        SettingsTab::ContextMenu => render_context_menu_tab(
            state,
            custom_label_input,
            custom_cmd_input,
            custom_args_input,
            new_label_input,
            new_ext_input,
            theme,
            locale,
            cb.on_toggle_menu_item,
            cb.on_toggle_menu_item_shift,
            cb.on_toggle_draft_custom_shift,
            cb.on_add_custom_menu_item,
            cb.on_toggle_custom_menu_item,
            cb.on_remove_custom_menu_item,
            cb.on_toggle_new_template,
            cb.on_add_custom_new_item,
            cb.on_remove_custom_new_item,
        ),
        SettingsTab::Shortcuts => render_shortcuts_tab(
            state,
            theme,
            locale,
            cb.on_begin_record_shortcut,
            cb.on_reset_shortcut,
            cb.on_reset_all_shortcuts,
        ),
        SettingsTab::AiProviders => render_ai_tab(
            state,
            base_url_input,
            model_input,
            api_key_input,
            theme,
            locale,
            cb.on_select_profile,
            cb.on_add_profile,
            cb.on_set_provider_kind,
            cb.on_toggle_provider_local,
            cb.on_save_api_key,
            cb.on_clear_api_key,
        ),
    };

    let primary_fg = if theme.dwm_dark {
        0x000F_172A
    } else {
        0x00FF_FFFF
    };

    let dialog = div()
        .id("settings-modal-dialog")
        .w(px(620.0))
        .max_h(px(660.0))
        .p(px(18.0))
        .rounded(px(12.0))
        .bg(rgb(theme.surface))
        .border_1()
        .border_color(rgb(theme.border))
        .shadow_lg()
        .track_focus(focus_handle)
        .flex()
        .flex_col()
        .gap(px(12.0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(|_, _, cx| cx.stop_propagation())
        .on_key_down(move |event, w, cx| {
            on_capture(event, w, cx);
        })
        .child(
            div()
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
                            AppIcon::Settings,
                            32.0,
                            16.0,
                            theme.accent,
                            theme.dwm_dark,
                        ))
                        .child(
                            div()
                                .text_base()
                                .font_semibold()
                                .text_color(rgb(theme.text_primary))
                                .child(tr(locale, TextKey::Settings)),
                        ),
                )
                .child(
                    div()
                        .id("set-close-top")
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
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(tab_btn(
                    "set-tab-general",
                    SettingsTab::General,
                    TextKey::SettingsTabGeneral,
                ))
                .child(tab_btn(
                    "set-tab-context",
                    SettingsTab::ContextMenu,
                    TextKey::SettingsTabContextMenu,
                ))
                .child(tab_btn(
                    "set-tab-shortcuts",
                    SettingsTab::Shortcuts,
                    TextKey::SettingsTabShortcuts,
                ))
                .child(tab_btn(
                    "set-tab-ai",
                    SettingsTab::AiProviders,
                    TextKey::SettingsTabAi,
                )),
        )
        .child(
            div()
                .id("settings-modal-scroll")
                .flex_1()
                .min_h(px(220.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(12.0))
                .child(body_content)
                .when_some(state.status_message.as_ref(), |el, msg| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.accent))
                            .child(msg.clone()),
                    )
                }),
        )
        .child(
            div()
                .pt(px(10.0))
                .border_t_1()
                .border_color(rgb(theme.border_subtle))
                .flex()
                .flex_row()
                .justify_end()
                .gap(px(8.0))
                .child(
                    div()
                        .id("set-save-all")
                        .px(px(16.0))
                        .py(px(7.0))
                        .rounded(px(7.0))
                        .cursor_pointer()
                        .bg(rgb(theme.accent))
                        .text_xs()
                        .font_semibold()
                        .text_color(rgb(primary_fg))
                        .child(tr(locale, TextKey::SettingsSave))
                        .on_click(move |_, w, cx| on_save(w, cx)),
                ),
        );

    Some(
        deferred(
            div()
                .id("settings-modal-backdrop")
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
        .into_any_element(),
    )
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "General settings tab renders Language, Theme, Preview Size, Extensions, Max Pins, Delete Confirms, Default Explorer, and RAM caps"
)]
fn render_general_tab(
    state: &SettingsModalState,
    addr_trigger_input: &Entity<InputState>,
    addr_cmd_input: &Entity<InputState>,
    addr_args_input: &Entity<InputState>,
    theme: FluentTheme,
    locale: Locale,
    on_set_locale: UiCallback<Locale>,
    on_set_theme: UiCallback<ThemePreference>,
    on_set_default_sort: UiCallback<(SortColumn, SortDirection)>,
    on_set_default_group_by: UiCallback<GroupBy>,
    on_set_preview_size: UiCallback<PreviewSize>,
    on_toggle_show_preview_metadata: UiAction,
    on_toggle_show_extensions: UiAction,
    on_add_address_command: UiAction,
    on_toggle_address_command: UiCallback<usize>,
    on_remove_address_command: UiCallback<usize>,
    on_set_max_pinned_unlimited: UiAction,
    on_adjust_max_pinned: UiCallback<isize>,
    on_toggle_confirm_move_recycle: UiAction,
    on_toggle_confirm_recycle_delete: UiAction,
    on_adjust_thumb_mb: UiCallback<i16>,
    on_adjust_search_mb: UiCallback<i16>,
    on_adjust_journal_retention: UiCallback<isize>,
    on_set_default_explorer: UiAction,
    on_restore_windows_explorer: UiAction,
    on_open_windows_default_apps: UiAction,
) -> gpui_kit::Div {
    let draft_locale = state.draft_settings.locale.unwrap_or(locale);
    let on_locale = Rc::new(on_set_locale);
    let l_tr = Rc::clone(&on_locale);
    let l_en = Rc::clone(&on_locale);

    let on_theme = Rc::new(on_set_theme);
    let t_sys = Rc::clone(&on_theme);
    let t_light = Rc::clone(&on_theme);
    let t_dark = Rc::clone(&on_theme);

    let on_sort = Rc::new(on_set_default_sort);
    let on_group = Rc::new(on_set_default_group_by);
    let cur_sort_col = state.draft_settings.default_sort_column;
    let cur_sort_dir = state.draft_settings.default_sort_direction;
    let cur_group_by = state.draft_settings.default_group_by;

    let sort_presets: [(&'static str, TextKey, SortColumn, SortDirection); 7] = [
        (
            "set-sort-newest",
            TextKey::SortNewestFirst,
            SortColumn::Modified,
            SortDirection::Descending,
        ),
        (
            "set-sort-oldest",
            TextKey::SortOldestFirst,
            SortColumn::Modified,
            SortDirection::Ascending,
        ),
        (
            "set-sort-name-asc",
            TextKey::SortNameAsc,
            SortColumn::Name,
            SortDirection::Ascending,
        ),
        (
            "set-sort-name-desc",
            TextKey::SortNameDesc,
            SortColumn::Name,
            SortDirection::Descending,
        ),
        (
            "set-sort-largest",
            TextKey::SortLargestFirst,
            SortColumn::Size,
            SortDirection::Descending,
        ),
        (
            "set-sort-kind",
            TextKey::ColumnKind,
            SortColumn::Kind,
            SortDirection::Ascending,
        ),
        (
            "set-sort-random",
            TextKey::SortRandom,
            SortColumn::Random,
            SortDirection::Ascending,
        ),
    ];
    let mut sort_pills = div().flex().flex_row().flex_wrap().gap(px(5.0));
    for (id, key, col, dir) in sort_presets {
        let active = if col == SortColumn::Random {
            cur_sort_col == SortColumn::Random
        } else {
            cur_sort_col == col && cur_sort_dir == dir
        };
        let cb_s = Rc::clone(&on_sort);
        sort_pills = sort_pills.child(
            pill_btn(id, tr(locale, key), active, theme)
                .on_click(move |_, w, cx| cb_s((col, dir), w, cx)),
        );
    }

    let group_presets: [(&'static str, TextKey, GroupBy); 5] = [
        (
            "set-grp-date",
            TextKey::GroupByDateModified,
            GroupBy::DateModified,
        ),
        ("set-grp-none", TextKey::GroupByNone, GroupBy::None),
        ("set-grp-name", TextKey::ColumnName, GroupBy::Name),
        ("set-grp-kind", TextKey::ColumnKind, GroupBy::Kind),
        ("set-grp-size", TextKey::ColumnSize, GroupBy::Size),
    ];
    let mut group_pills = div().flex().flex_row().flex_wrap().gap(px(5.0));
    for (id, key, grp) in group_presets {
        let cb_g = Rc::clone(&on_group);
        group_pills = group_pills.child(
            pill_btn(id, tr(locale, key), cur_group_by == grp, theme)
                .on_click(move |_, w, cx| cb_g(grp, w, cx)),
        );
    }

    let on_prev = Rc::new(on_set_preview_size);
    let p_sm = Rc::clone(&on_prev);
    let p_md = Rc::clone(&on_prev);
    let p_lg = Rc::clone(&on_prev);

    let on_max_pin = Rc::new(on_adjust_max_pinned);
    let mp_dec = Rc::clone(&on_max_pin);
    let mp_inc = Rc::clone(&on_max_pin);
    let max_pin_label = state.draft_settings.max_pinned_folders.map_or_else(
        || tr(locale, TextKey::Unlimited).to_owned(),
        |n| n.to_string(),
    );

    let on_thumb = Rc::new(on_adjust_thumb_mb);
    let th_dec = Rc::clone(&on_thumb);
    let th_inc = Rc::clone(&on_thumb);

    let on_search = Rc::new(on_adjust_search_mb);
    let sr_dec = Rc::clone(&on_search);
    let sr_inc = Rc::clone(&on_search);

    let on_journal = Rc::new(on_adjust_journal_retention);
    let jr_dec = Rc::clone(&on_journal);
    let jr_inc = Rc::clone(&on_journal);

    let on_addr_tog = Rc::new(on_toggle_address_command);
    let on_addr_rm = Rc::new(on_remove_address_command);
    let mut addr_cmds_card = section_card(theme)
        .child(label_muted(
            tr(locale, TextKey::SettingsAddressBarCommands),
            theme,
        ))
        .child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_secondary))
                .child(tr(locale, TextKey::SettingsAddressBarCommandsDesc)),
        );
    for (idx, cmd) in state.draft_settings.address_bar_commands.iter().enumerate() {
        let cb_t = Rc::clone(&on_addr_tog);
        let cb_r = Rc::clone(&on_addr_rm);
        addr_cmds_card = addr_cmds_card.child(
            div()
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(theme.bg_input())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_xs()
                        .text_color(rgb(if cmd.enabled {
                            theme.text_primary
                        } else {
                            theme.text_muted
                        }))
                        .child(if cmd.args.is_empty() {
                            format!("{} -> {}", cmd.trigger, cmd.command)
                        } else {
                            format!("{} -> {} {}", cmd.trigger, cmd.command, cmd.args)
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .child(
                            pill_btn(
                                ("set-addr-tog", idx),
                                if cmd.enabled {
                                    tr(locale, TextKey::EnabledLabel)
                                } else {
                                    tr(locale, TextKey::DisabledLabel)
                                },
                                cmd.enabled,
                                theme,
                            )
                            .on_click(move |_, w, cx| cb_t(idx, w, cx)),
                        )
                        .child(
                            pill_btn(
                                ("set-addr-rm", idx),
                                tr(locale, TextKey::Delete),
                                false,
                                theme,
                            )
                            .on_click(move |_, w, cx| cb_r(idx, w, cx)),
                        ),
                ),
        );
    }
    addr_cmds_card = addr_cmds_card.child(
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .w(px(110.0))
                    .child(themed_input(addr_trigger_input, theme, false)),
            )
            .child(
                div()
                    .flex_1()
                    .child(themed_input(addr_cmd_input, theme, false)),
            )
            .child(
                div()
                    .flex_1()
                    .child(themed_input(addr_args_input, theme, false)),
            )
            .child(
                pill_btn(
                    "set-addr-add",
                    tr(locale, TextKey::AddCustomItem),
                    true,
                    theme,
                )
                .on_click(move |_, w, cx| on_add_address_command(w, cx)),
            ),
    );

    let default_badge_color = if state.is_default_explorer {
        theme.success
    } else {
        theme.text_muted
    };
    let default_status_key = if state.is_default_explorer {
        TextKey::SettingsDefaultExplorerActive
    } else {
        TextKey::SettingsDefaultExplorerInactive
    };

    div()
        .flex()
        .flex_col()
        .gap(px(14.0))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(16.0))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(label_muted(tr(locale, TextKey::Language), theme))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(5.0))
                                .child(
                                    pill_btn(
                                        "set-lang-tr",
                                        "Türkçe (tr)",
                                        draft_locale == Locale::Tr,
                                        theme,
                                    )
                                    .on_click(move |_, w, cx| l_tr(Locale::Tr, w, cx)),
                                )
                                .child(
                                    pill_btn(
                                        "set-lang-en",
                                        "English (en)",
                                        draft_locale == Locale::En,
                                        theme,
                                    )
                                    .on_click(move |_, w, cx| l_en(Locale::En, w, cx)),
                                ),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(label_muted(tr(locale, TextKey::SettingsTheme), theme))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(5.0))
                                .child(
                                    pill_btn(
                                        "set-thm-sys",
                                        tr(locale, TextKey::ThemeSystem),
                                        state.draft_settings.theme == ThemePreference::System,
                                        theme,
                                    )
                                    .on_click(
                                        move |_, w, cx| {
                                            t_sys(ThemePreference::System, w, cx);
                                        },
                                    ),
                                )
                                .child(
                                    pill_btn(
                                        "set-thm-light",
                                        tr(locale, TextKey::ThemeLight),
                                        state.draft_settings.theme == ThemePreference::Light,
                                        theme,
                                    )
                                    .on_click(
                                        move |_, w, cx| {
                                            t_light(ThemePreference::Light, w, cx);
                                        },
                                    ),
                                )
                                .child(
                                    pill_btn(
                                        "set-thm-dark",
                                        tr(locale, TextKey::ThemeDark),
                                        state.draft_settings.theme == ThemePreference::Dark,
                                        theme,
                                    )
                                    .on_click(
                                        move |_, w, cx| {
                                            t_dark(ThemePreference::Dark, w, cx);
                                        },
                                    ),
                                ),
                        ),
                ),
        )
        // Default File Sort & Windows-Style Grouping
        .child(
            section_card(theme)
                .child(label_muted(tr(locale, TextKey::SettingsDefaultSort), theme))
                .child(sort_pills)
                .child(label_muted(
                    tr(locale, TextKey::SettingsDefaultGroupBy),
                    theme,
                ))
                .child(group_pills),
        )
        // Default Windows File Explorer Registration
        .child(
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
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(rgb(theme.text_primary))
                                .child(tr(locale, TextKey::SettingsDefaultExplorer)),
                        )
                        .child(
                            div()
                                .px(px(8.0))
                                .py(px(2.0))
                                .rounded(px(5.0))
                                .bg(rgba((default_badge_color << 8) | 0x26))
                                .text_xs()
                                .font_medium()
                                .text_color(rgb(default_badge_color))
                                .child(tr(locale, default_status_key)),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(theme.text_secondary))
                        .child(tr(locale, TextKey::SettingsDefaultExplorerDesc)),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            pill_btn(
                                "set-default-explorer",
                                tr(locale, TextKey::SettingsSetDefaultExplorer),
                                state.is_default_explorer,
                                theme,
                            )
                            .on_click(move |_, w, cx| on_set_default_explorer(w, cx)),
                        )
                        .child(
                            pill_btn(
                                "set-restore-explorer",
                                tr(locale, TextKey::SettingsRestoreWindowsExplorer),
                                !state.is_default_explorer,
                                theme,
                            )
                            .on_click(move |_, w, cx| on_restore_windows_explorer(w, cx)),
                        )
                        .child(
                            pill_btn(
                                "set-open-win-default-apps",
                                tr(locale, TextKey::SettingsOpenWindowsDefaultApps),
                                false,
                                theme,
                            )
                            .on_click(move |_, w, cx| on_open_windows_default_apps(w, cx)),
                        ),
                ),
        )
        // RAM Caps
        .child(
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
                .child(stepper_row(
                    "thumb",
                    tr(locale, TextKey::SettingsThumbCacheMb),
                    format!(
                        "{} MB ({MIN_THUMBNAIL_CACHE_MB}..{MAX_THUMBNAIL_CACHE_MB})",
                        state.draft_settings.thumbnail_cache_mb
                    ),
                    theme,
                    move |_, w, cx| th_dec(-4, w, cx),
                    move |_, w, cx| th_inc(4, w, cx),
                ))
                .child(stepper_row(
                    "search",
                    tr(locale, TextKey::SettingsSearchIndexMb),
                    format!(
                        "{} MB ({MIN_SEARCH_INDEX_MB}..{MAX_SEARCH_INDEX_MB})",
                        state.draft_settings.search_index_mb
                    ),
                    theme,
                    move |_, w, cx| sr_dec(-1, w, cx),
                    move |_, w, cx| sr_inc(1, w, cx),
                ))
                .child(stepper_row(
                    "journal",
                    tr(locale, TextKey::SettingsJournalRetention),
                    format!(
                        "{} ({MIN_JOURNAL_RETENTION}..{MAX_JOURNAL_RETENTION})",
                        state.draft_settings.journal_retention
                    ),
                    theme,
                    move |_, w, cx| jr_dec(-5, w, cx),
                    move |_, w, cx| jr_inc(5, w, cx),
                )),
        )
        // Preview Size, File Extensions, Max Pinned Folders (no upper cap), and Delete Confirmations
        .child(
            section_card(theme)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme.text_primary))
                                .child(tr(locale, TextKey::SettingsPreviewSize)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .gap(px(5.0))
                                .child(
                                    pill_btn(
                                        "set-prev-sm",
                                        tr(locale, TextKey::PreviewSizeSmall),
                                        state.draft_settings.preview_size == PreviewSize::Small,
                                        theme,
                                    )
                                    .on_click(move |_, w, cx| p_sm(PreviewSize::Small, w, cx)),
                                )
                                .child(
                                    pill_btn(
                                        "set-prev-md",
                                        tr(locale, TextKey::PreviewSizeMedium),
                                        state.draft_settings.preview_size == PreviewSize::Medium,
                                        theme,
                                    )
                                    .on_click(move |_, w, cx| p_md(PreviewSize::Medium, w, cx)),
                                )
                                .child(
                                    pill_btn(
                                        "set-prev-lg",
                                        tr(locale, TextKey::PreviewSizeLarge),
                                        state.draft_settings.preview_size == PreviewSize::Large,
                                        theme,
                                    )
                                    .on_click(move |_, w, cx| p_lg(PreviewSize::Large, w, cx)),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(theme.text_primary))
                                .child(tr(locale, TextKey::SettingsMaxPinnedFolders)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(5.0))
                                .child(
                                    pill_btn(
                                        "set-maxpin-unlim",
                                        tr(locale, TextKey::Unlimited),
                                        state.draft_settings.max_pinned_folders.is_none(),
                                        theme,
                                    )
                                    .on_click(move |_, w, cx| on_set_max_pinned_unlimited(w, cx)),
                                )
                                .child(
                                    pill_btn("set-maxpin-dec", "-", false, theme)
                                        .on_click(move |_, w, cx| mp_dec(-1, w, cx)),
                                )
                                .child(
                                    div()
                                        .min_w(px(54.0))
                                        .text_center()
                                        .text_xs()
                                        .text_color(rgb(theme.text_secondary))
                                        .child(max_pin_label),
                                )
                                .child(
                                    pill_btn("set-maxpin-inc", "+", false, theme)
                                        .on_click(move |_, w, cx| mp_inc(1, w, cx)),
                                ),
                        ),
                )
                .child(fluent_toggle_row(
                    "set-toggle-preview-meta",
                    tr(locale, TextKey::SettingsShowPreviewMetadata),
                    state.draft_settings.show_preview_metadata,
                    theme,
                    move |w, cx| on_toggle_show_preview_metadata(w, cx),
                ))
                .child(fluent_toggle_row(
                    "set-toggle-exts",
                    tr(locale, TextKey::SettingsShowFileExtensions),
                    state.draft_settings.show_file_extensions,
                    theme,
                    move |w, cx| on_toggle_show_extensions(w, cx),
                ))
                .child(fluent_toggle_row(
                    "set-toggle-confirm-move-rb",
                    tr(locale, TextKey::SettingsConfirmMoveToRecycle),
                    state.draft_settings.confirm_move_to_recycle_bin,
                    theme,
                    move |w, cx| on_toggle_confirm_move_recycle(w, cx),
                ))
                .child(fluent_toggle_row(
                    "set-toggle-confirm-rb-del",
                    tr(locale, TextKey::SettingsConfirmRecycleDelete),
                    state.draft_settings.confirm_recycle_bin_delete,
                    theme,
                    move |w, cx| on_toggle_confirm_recycle_delete(w, cx),
                )),
        )
        .child(addr_cmds_card)
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "Context & New tab lets users toggle built-in/discovered items, switch Normal vs Shift visibility, and add/remove custom commands and New > templates"
)]
fn render_context_menu_tab(
    state: &SettingsModalState,
    custom_label_input: &Entity<InputState>,
    custom_cmd_input: &Entity<InputState>,
    custom_args_input: &Entity<InputState>,
    new_label_input: &Entity<InputState>,
    new_ext_input: &Entity<InputState>,
    theme: FluentTheme,
    locale: Locale,
    on_toggle_item: UiCallback<(String, bool)>,
    on_toggle_shift: UiCallback<(String, bool)>,
    on_toggle_draft_shift: UiAction,
    on_add_custom: UiAction,
    on_toggle_custom: UiCallback<usize>,
    on_remove_custom: UiCallback<usize>,
    on_toggle_new_tpl: UiCallback<String>,
    on_add_custom_new: UiAction,
    on_remove_custom_new: UiCallback<usize>,
) -> gpui_kit::Div {
    let cfg = &state.draft_settings.context_menu;
    let on_tog = Rc::new(on_toggle_item);
    let on_sh = Rc::new(on_toggle_shift);
    let on_cust_tog = Rc::new(on_toggle_custom);
    let on_cust_rm = Rc::new(on_remove_custom);
    let on_new_tog = Rc::new(on_toggle_new_tpl);
    let on_new_rm = Rc::new(on_remove_custom_new);

    // 1. Built-in & Discovered Shell Items (Toggle ON/OFF + Toggle Normal vs Shift)
    let mut items_card = section_card(theme).child(label_muted(
        tr(locale, TextKey::ContextMenuNormalItems),
        theme,
    ));

    let mut all_menu_rows: Vec<(String, String, bool)> = BUILTIN_MENU_ITEMS
        .iter()
        .map(|&(id, key, def_shift)| (id.to_owned(), tr(locale, key).to_owned(), def_shift))
        .collect();
    for tool in discover_shell_tools() {
        all_menu_rows.push((tool.id.clone(), tool.label.clone(), tool.shift_only));
    }

    for (idx, (id, label, default_shift)) in all_menu_rows.into_iter().enumerate() {
        let enabled = cfg.is_item_enabled(&id, default_shift);
        let is_shift = cfg.is_item_shift_only(&id, default_shift);
        let id_en = id.clone();
        let id_sh = id;
        let cb_en = Rc::clone(&on_tog);
        let cb_sh = Rc::clone(&on_sh);
        items_card = items_card.child(
            div()
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(theme.bg_input())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_xs()
                        .text_color(rgb(if enabled {
                            theme.text_primary
                        } else {
                            theme.text_muted
                        }))
                        .child(label),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .child(
                            pill_btn(
                                ("set-ctx-shift", idx),
                                if is_shift {
                                    tr(locale, TextKey::ShiftOnlyLabel)
                                } else {
                                    "Normal"
                                },
                                is_shift,
                                theme,
                            )
                            .on_click(move |_, w, cx| {
                                cb_sh((id_sh.clone(), default_shift), w, cx);
                            }),
                        )
                        .child(
                            pill_btn(
                                ("set-ctx-en", idx),
                                if enabled {
                                    tr(locale, TextKey::EnabledLabel)
                                } else {
                                    tr(locale, TextKey::DisabledLabel)
                                },
                                enabled,
                                theme,
                            )
                            .on_click(move |_, w, cx| {
                                cb_en((id_en.clone(), default_shift), w, cx);
                            }),
                        ),
                ),
        );
    }

    // 2. Custom Right-Click / Shift+Right-Click Commands (Add / Remove)
    let mut custom_card = section_card(theme)
        .child(label_muted(
            tr(locale, TextKey::ContextMenuCustomItems),
            theme,
        ))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .child(themed_input(custom_label_input, theme, true)),
                )
                .child(
                    div()
                        .flex_1()
                        .child(themed_input(custom_cmd_input, theme, true)),
                ),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .child(themed_input(custom_args_input, theme, true)),
                )
                .child(
                    pill_btn(
                        "set-custom-shift-draft",
                        tr(locale, TextKey::ShiftOnlyLabel),
                        state.draft_custom_shift_only,
                        theme,
                    )
                    .on_click(move |_, w, cx| on_toggle_draft_shift(w, cx)),
                )
                .child(
                    pill_btn(
                        "set-custom-add",
                        tr(locale, TextKey::AddCustomItem),
                        true,
                        theme,
                    )
                    .on_click(move |_, w, cx| on_add_custom(w, cx)),
                ),
        );

    for (idx, item) in cfg.custom_entries.iter().enumerate() {
        let cb_t = Rc::clone(&on_cust_tog);
        let cb_r = Rc::clone(&on_cust_rm);
        custom_card = custom_card.child(
            div()
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(theme.bg_input())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_xs()
                        .text_color(rgb(theme.text_primary))
                        .child(format!(
                            "{}{}  —  {} {}",
                            item.label,
                            if item.shift_only { " [Shift]" } else { "" },
                            item.command,
                            item.args
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(4.0))
                        .child(
                            pill_btn(
                                ("set-cust-tog", idx),
                                if item.enabled {
                                    tr(locale, TextKey::EnabledLabel)
                                } else {
                                    tr(locale, TextKey::DisabledLabel)
                                },
                                item.enabled,
                                theme,
                            )
                            .on_click(move |_, w, cx| cb_t(idx, w, cx)),
                        )
                        .child(
                            pill_btn(("set-cust-rm", idx), "×", false, theme)
                                .on_click(move |_, w, cx| cb_r(idx, w, cx)),
                        ),
                ),
        );
    }

    // 3. `New >` Submenu Templates (Windows defaults + User Custom Extensions)
    let mut new_card = section_card(theme)
        .child(label_muted(tr(locale, TextKey::NewMenuItems), theme))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .child(themed_input(new_label_input, theme, true)),
                )
                .child(
                    div()
                        .w(px(100.0))
                        .child(themed_input(new_ext_input, theme, true)),
                )
                .child(
                    pill_btn(
                        "set-new-add",
                        tr(locale, TextKey::AddCustomItem),
                        true,
                        theme,
                    )
                    .on_click(move |_, w, cx| on_add_custom_new(w, cx)),
                ),
        );

    for (idx, tpl) in discover_new_item_templates().iter().enumerate() {
        let enabled = cfg.is_new_template_enabled(&tpl.id);
        let tpl_id = tpl.id.clone();
        let cb_n = Rc::clone(&on_new_tog);
        let label = if tpl.extension.is_empty() {
            tpl.label.clone()
        } else {
            format!("{} ({})", tpl.label, tpl.extension)
        };
        new_card = new_card.child(
            div()
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(theme.bg_input())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_xs()
                        .text_color(rgb(if enabled {
                            theme.text_primary
                        } else {
                            theme.text_muted
                        }))
                        .child(label),
                )
                .child(
                    pill_btn(
                        ("set-new-tpl", idx),
                        if enabled {
                            tr(locale, TextKey::EnabledLabel)
                        } else {
                            tr(locale, TextKey::DisabledLabel)
                        },
                        enabled,
                        theme,
                    )
                    .on_click(move |_, w, cx| cb_n(tpl_id.clone(), w, cx)),
                ),
        );
    }

    for (idx, custom_new) in cfg.custom_new_entries.iter().enumerate() {
        let cb_r = Rc::clone(&on_new_rm);
        new_card = new_card.child(
            div()
                .w_full()
                .px(px(8.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .bg(theme.bg_input())
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_xs()
                        .text_color(rgb(theme.text_primary))
                        .child(format!("{} ({})", custom_new.label, custom_new.extension)),
                )
                .child(
                    pill_btn(("set-new-custom-rm", idx), "×", false, theme)
                        .on_click(move |_, w, cx| cb_r(idx, w, cx)),
                ),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(items_card)
        .child(custom_card)
        .child(new_card)
}

#[expect(
    clippy::too_many_lines,
    reason = "Shortcuts tab lists all configurable ShortcutAction bindings with live click-to-record controls"
)]
fn render_shortcuts_tab(
    state: &SettingsModalState,
    theme: FluentTheme,
    locale: Locale,
    on_begin_record: UiCallback<ShortcutAction>,
    on_reset_one: UiCallback<ShortcutAction>,
    on_reset_all: UiAction,
) -> gpui_kit::Div {
    let on_rec = Rc::new(on_begin_record);
    let on_rst = Rc::new(on_reset_one);

    let mut rows = div().flex().flex_col().gap(px(6.0)).child(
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
                    .gap(px(6.0))
                    .child(render_icon(AppIcon::Keyboard, 14.0, theme.accent))
                    .child(label_muted(
                        tr(locale, TextKey::SettingsTabShortcuts),
                        theme,
                    )),
            )
            .child(
                pill_btn(
                    "set-shortcuts-reset-all",
                    tr(locale, TextKey::ShortcutResetAll),
                    false,
                    theme,
                )
                .on_click(move |_, w, cx| on_reset_all(w, cx)),
            ),
    );

    for (idx, &action) in ShortcutAction::ALL.iter().enumerate() {
        let is_recording = state.recording_shortcut == Some(action);
        let binding = effective_shortcut_binding(action, &state.draft_settings.shortcuts);
        let is_customized = state
            .draft_settings
            .shortcuts
            .contains_key(action.config_key());
        let badge_text = if is_recording {
            tr(locale, TextKey::ShortcutPressKeys).to_owned()
        } else {
            format_shortcut_display(binding)
        };
        let cb_rec = Rc::clone(&on_rec);
        let cb_rst = Rc::clone(&on_rst);

        let mut row = div()
            .w_full()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(7.0))
            .bg(theme.bg_card())
            .border_1()
            .border_color(rgb(if is_recording {
                theme.accent
            } else {
                theme.border_subtle
            }))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(theme.text_primary))
                    .child(tr(locale, action.label_key())),
            );

        let mut controls = div().flex().flex_row().items_center().gap(px(6.0)).child(
            div()
                .id(("set-sc-rec", idx))
                .px(px(10.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .border_1()
                .border_color(rgb(if is_recording || is_customized {
                    theme.accent
                } else {
                    theme.border
                }))
                .bg(if is_recording {
                    theme.selection_bg()
                } else {
                    theme.bg_input()
                })
                .text_xs()
                .font_medium()
                .text_color(rgb(if is_recording {
                    theme.accent
                } else {
                    theme.text_primary
                }))
                .on_click(move |_, w, cx| cb_rec(action, w, cx))
                .child(badge_text),
        );

        if is_customized {
            controls = controls.child(
                pill_btn(
                    ("set-sc-rst", idx),
                    tr(locale, TextKey::ShortcutReset),
                    false,
                    theme,
                )
                .on_click(move |_, w, cx| cb_rst(action, w, cx)),
            );
        }

        row = row.child(controls);
        rows = rows.child(row);
    }

    rows
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "AI Providers tab renders profile selector, endpoint kind, model inputs, and Credential Manager vault"
)]
fn render_ai_tab(
    state: &SettingsModalState,
    base_url_input: &Entity<InputState>,
    model_input: &Entity<InputState>,
    api_key_input: &Entity<InputState>,
    theme: FluentTheme,
    locale: Locale,
    on_select_profile: UiCallback<usize>,
    on_add_profile: UiAction,
    on_set_provider_kind: UiCallback<ProviderKind>,
    on_toggle_provider_local: UiAction,
    on_save_api_key: UiAction,
    on_clear_api_key: UiAction,
) -> gpui_kit::Div {
    let on_profile = Rc::new(on_select_profile);
    let mut profile_pills = div().flex().flex_row().flex_wrap().gap(px(4.0));
    for (idx, prof) in state.provider_store.profiles.iter().enumerate() {
        let on_p = Rc::clone(&on_profile);
        let active = idx == state.provider_store.active_index;
        profile_pills = profile_pills.child(
            pill_btn(("set-prof", idx), &prof.id, active, theme)
                .on_click(move |_, w, cx| on_p(idx, w, cx)),
        );
    }
    profile_pills = profile_pills.child(
        pill_btn(
            "set-add-prof",
            tr(locale, TextKey::SettingsAddProfile),
            false,
            theme,
        )
        .on_click(move |_, w, cx| on_add_profile(w, cx)),
    );

    let active_prof = state.provider_store.active_profile();
    let active_kind = active_prof.map_or(ProviderKind::OpenAiCompat, |p| p.kind);
    let supports_local = active_kind == ProviderKind::OpenAiCompat;
    let active_local = supports_local && active_prof.is_some_and(|p| p.is_local);

    let on_kind = Rc::new(on_set_provider_kind);
    let k_oai = Rc::clone(&on_kind);
    let k_gem = Rc::clone(&on_kind);
    let k_cla = Rc::clone(&on_kind);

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
        .child(label_muted(
            tr(locale, TextKey::SettingsProviderProfiles),
            theme,
        ))
        .child(profile_pills)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(
                    pill_btn(
                        "set-kind-oai",
                        "OpenAI-Compat",
                        active_kind == ProviderKind::OpenAiCompat,
                        theme,
                    )
                    .on_click(move |_, w, cx| k_oai(ProviderKind::OpenAiCompat, w, cx)),
                )
                .child(
                    pill_btn(
                        "set-kind-gem",
                        "Gemini",
                        active_kind == ProviderKind::Gemini,
                        theme,
                    )
                    .on_click(move |_, w, cx| k_gem(ProviderKind::Gemini, w, cx)),
                )
                .child(
                    pill_btn(
                        "set-kind-cla",
                        "Claude",
                        active_kind == ProviderKind::Claude,
                        theme,
                    )
                    .on_click(move |_, w, cx| k_cla(ProviderKind::Claude, w, cx)),
                ),
        )
        .when(supports_local, |el| {
            el.child(
                div()
                    .id("set-local-toggle")
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded(px(3.0))
                            .border_1()
                            .border_color(rgb(if active_local {
                                theme.accent
                            } else {
                                theme.border
                            }))
                            .bg(rgb(if active_local {
                                theme.accent
                            } else {
                                theme.surface
                            }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(rgb(0x00FF_FFFF))
                            .when(active_local, |el| el.child("✓")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.text_primary))
                            .child(tr(locale, TextKey::SettingsLocalEndpoint)),
                    )
                    .on_click(move |_, w, cx| on_toggle_provider_local(w, cx)),
            )
        })
        .child(label_muted(tr(locale, TextKey::SettingsBaseUrl), theme))
        .child(themed_input(base_url_input, theme, false))
        .child(label_muted(tr(locale, TextKey::SettingsModel), theme))
        .child(themed_input(model_input, theme, false))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(label_muted(tr(locale, TextKey::SettingsApiKey), theme))
                .when(state.has_saved_key, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(rgb(theme.accent))
                            .child(tr(locale, TextKey::SettingsApiKeySaved)),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .child(themed_input(api_key_input, theme, true)),
                )
                .child(
                    pill_btn(
                        "set-save-key",
                        tr(locale, TextKey::SettingsSaveKey),
                        false,
                        theme,
                    )
                    .on_click(move |_, w, cx| on_save_api_key(w, cx)),
                )
                .child(
                    pill_btn(
                        "set-clear-key",
                        tr(locale, TextKey::SettingsClearKey),
                        false,
                        theme,
                    )
                    .on_click(move |_, w, cx| on_clear_api_key(w, cx)),
                ),
        )
}

fn label_muted(text: &str, theme: FluentTheme) -> gpui_kit::Div {
    div()
        .text_xs()
        .font_semibold()
        .text_color(rgb(theme.text_muted))
        .child(text.to_owned())
}

fn stepper_row(
    id_prefix: &'static str,
    label: &str,
    value_text: String,
    theme: FluentTheme,
    on_dec: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
    on_inc: impl Fn(&gpui_kit::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui_kit::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .text_xs()
                .text_color(rgb(theme.text_primary))
                .child(label.to_owned()),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(pill_btn(format!("set-{id_prefix}-dec"), "-", false, theme).on_click(on_dec))
                .child(
                    div()
                        .w(px(110.0))
                        .text_xs()
                        .text_color(rgb(theme.text_muted))
                        .child(value_text),
                )
                .child(
                    pill_btn(format!("set-{id_prefix}-inc"), "+", false, theme).on_click(on_inc),
                ),
        )
}

fn pill_btn(
    id: impl Into<gpui_kit::ElementId>,
    label: &str,
    active: bool,
    theme: FluentTheme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    fluent_pill_btn(id, label, active, theme)
}
