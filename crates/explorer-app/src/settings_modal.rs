//! Fluent Settings modal for UI language, theme, RAM cache caps, AI provider profiles, and
//! Windows Credential Manager API keys.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use compact_str::CompactString;
use directories::ProjectDirs;
use explorer_ai::{ProviderConfig, ProviderKind};
use explorer_core::{
    AppSettings, Locale, MAX_JOURNAL_RETENTION, MAX_SEARCH_INDEX_MB, MAX_THUMBNAIL_CACHE_MB,
    MIN_JOURNAL_RETENTION, MIN_SEARCH_INDEX_MB, MIN_THUMBNAIL_CACHE_MB, TextKey, ThemePreference,
    tr,
};
use explorer_fs::{CredentialStore, WindowsCredentialStore, replace_file_atomic};
use gpui_kit::base::StyledExt;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    AnyElement, App, Entity, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, px, rgb,
};
use serde::{Deserialize, Serialize};

use crate::ai_drawer::{UiAction, UiCallback};
use crate::theme::FluentTheme;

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

/// State backing the Settings modal dialog.
#[derive(Debug, Clone, Default)]
pub struct SettingsModalState {
    /// Whether the modal overlay is currently visible.
    pub is_open: bool,
    /// Editable copy of [`AppSettings`] committed on Save.
    pub draft_settings: AppSettings,
    /// Editable copy of AI provider profiles.
    pub provider_store: ProviderProfileStore,
    /// Whether the currently selected provider has a key stored in Windows Credential Manager.
    pub has_saved_key: bool,
    /// Transient error/status feedback shown inside the modal.
    pub status_message: Option<String>,
}

impl SettingsModalState {
    /// Opens the modal seeded from `settings` and `provider_store`.
    pub fn open(&mut self, settings: &AppSettings, provider_store: &ProviderProfileStore) {
        self.is_open = true;
        self.draft_settings = settings.clone();
        self.provider_store = provider_store.clone();
        self.status_message = None;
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

/// Callback bundle for [`render_settings_modal`].
#[allow(clippy::struct_field_names)]
pub struct SettingsModalCallbacks {
    /// Close without saving.
    pub on_close: UiAction,
    /// Commit settings atomically and close.
    pub on_save: UiAction,
    /// Select UI locale (`Some(Tr)` or `Some(En)`).
    pub on_set_locale: UiCallback<Locale>,
    /// Select theme preference.
    pub on_set_theme: UiCallback<ThemePreference>,
    /// Adjust thumbnail cache cap (delta in MB).
    pub on_adjust_thumb_mb: UiCallback<i16>,
    /// Adjust search index cap (delta in MB).
    pub on_adjust_search_mb: UiCallback<i16>,
    /// Adjust journal retention cap (delta).
    pub on_adjust_journal_retention: UiCallback<isize>,
    /// Select active provider profile by index.
    pub on_select_profile: UiCallback<usize>,
    /// Add a new provider profile.
    pub on_add_profile: UiAction,
    /// Change active provider `kind`.
    pub on_set_provider_kind: UiCallback<ProviderKind>,
    /// Toggle active provider `is_local`.
    pub on_toggle_provider_local: UiAction,
    /// Save API key to Windows Credential Manager.
    pub on_save_api_key: UiAction,
    /// Clear API key from Windows Credential Manager.
    pub on_clear_api_key: UiAction,
}

/// Renders the Settings modal overlay when [`SettingsModalState::is_open`] is `true`.
#[expect(clippy::too_many_lines, reason = "GPUI settings modal dialog layout")]
pub fn render_settings_modal(
    state: &SettingsModalState,
    base_url_input: &Entity<InputState>,
    model_input: &Entity<InputState>,
    api_key_input: &Entity<InputState>,
    theme: FluentTheme,
    locale: Locale,
    cb: SettingsModalCallbacks,
) -> Option<AnyElement> {
    if !state.is_open {
        return None;
    }

    let draft_locale = state.draft_settings.locale.unwrap_or(locale);
    let on_locale = Rc::new(cb.on_set_locale);
    let l_tr = Rc::clone(&on_locale);
    let l_en = Rc::clone(&on_locale);

    let on_theme = Rc::new(cb.on_set_theme);
    let t_sys = Rc::clone(&on_theme);
    let t_light = Rc::clone(&on_theme);
    let t_dark = Rc::clone(&on_theme);

    let on_thumb = Rc::new(cb.on_adjust_thumb_mb);
    let th_dec = Rc::clone(&on_thumb);
    let th_inc = Rc::clone(&on_thumb);

    let on_search = Rc::new(cb.on_adjust_search_mb);
    let sr_dec = Rc::clone(&on_search);
    let sr_inc = Rc::clone(&on_search);

    let on_journal = Rc::new(cb.on_adjust_journal_retention);
    let jr_dec = Rc::clone(&on_journal);
    let jr_inc = Rc::clone(&on_journal);

    let on_profile = Rc::new(cb.on_select_profile);
    let mut profile_pills = div().flex().flex_row().flex_wrap().gap(px(4.0));
    for (idx, prof) in state.provider_store.profiles.iter().enumerate() {
        let on_p = Rc::clone(&on_profile);
        let active = idx == state.provider_store.active_index;
        profile_pills = profile_pills.child(
            pill_btn(("set-prof", idx), &prof.id, active, theme)
                .on_click(move |_, w, cx| on_p(idx, w, cx)),
        );
    }
    let on_add_prof = cb.on_add_profile;
    profile_pills = profile_pills.child(
        pill_btn(
            "set-add-prof",
            tr(locale, TextKey::SettingsAddProfile),
            false,
            theme,
        )
        .on_click(move |_, w, cx| on_add_prof(w, cx)),
    );

    let active_prof = state.provider_store.active_profile();
    let active_kind = active_prof.map_or(ProviderKind::OpenAiCompat, |p| p.kind);
    let supports_local = active_kind == ProviderKind::OpenAiCompat;
    let active_local = supports_local && active_prof.is_some_and(|p| p.is_local);

    let on_kind = Rc::new(cb.on_set_provider_kind);
    let k_oai = Rc::clone(&on_kind);
    let k_gem = Rc::clone(&on_kind);
    let k_cla = Rc::clone(&on_kind);

    let on_local = cb.on_toggle_provider_local;
    let on_save_key = cb.on_save_api_key;
    let on_clear_key = cb.on_clear_api_key;
    let on_close = cb.on_close;
    let on_save = cb.on_save;

    Some(
        div()
            .id("settings-modal-backdrop")
            .absolute()
            .inset_0()
            .bg(gpui_kit::rgba(0x0000_0088))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .id("settings-modal-dialog")
                    .w(px(580.0))
                    .max_h(px(640.0))
                    .p(px(16.0))
                    .rounded(px(8.0))
                    .bg(rgb(theme.background))
                    .border_1()
                    .border_color(rgb(theme.border))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_base()
                                    .font_semibold()
                                    .text_color(rgb(theme.text_primary))
                                    .child(tr(locale, TextKey::Settings)),
                            )
                            .child(
                                pill_btn(
                                    "set-close-top",
                                    tr(locale, TextKey::AiClose),
                                    false,
                                    theme,
                                )
                                .on_click(move |_, w, cx| on_close(w, cx)),
                            ),
                    )
                    .child(
                        div()
                            .id("settings-modal-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(12.0))
                            // Language & Theme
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
                                            .gap(px(4.0))
                                            .child(label_muted(
                                                tr(locale, TextKey::Language),
                                                theme,
                                            ))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .gap(px(4.0))
                                                    .child(
                                                        pill_btn(
                                                            "set-lang-tr",
                                                            "Türkçe (tr)",
                                                            draft_locale == Locale::Tr,
                                                            theme,
                                                        )
                                                        .on_click(move |_, w, cx| {
                                                            l_tr(Locale::Tr, w, cx);
                                                        }),
                                                    )
                                                    .child(
                                                        pill_btn(
                                                            "set-lang-en",
                                                            "English (en)",
                                                            draft_locale == Locale::En,
                                                            theme,
                                                        )
                                                        .on_click(move |_, w, cx| {
                                                            l_en(Locale::En, w, cx);
                                                        }),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.0))
                                            .child(label_muted(
                                                tr(locale, TextKey::SettingsTheme),
                                                theme,
                                            ))
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .gap(px(4.0))
                                                    .child(
                                                        pill_btn(
                                                            "set-thm-sys",
                                                            tr(locale, TextKey::ThemeSystem),
                                                            state.draft_settings.theme
                                                                == ThemePreference::System,
                                                            theme,
                                                        )
                                                        .on_click(move |_, w, cx| {
                                                            t_sys(ThemePreference::System, w, cx);
                                                        }),
                                                    )
                                                    .child(
                                                        pill_btn(
                                                            "set-thm-light",
                                                            tr(locale, TextKey::ThemeLight),
                                                            state.draft_settings.theme
                                                                == ThemePreference::Light,
                                                            theme,
                                                        )
                                                        .on_click(move |_, w, cx| {
                                                            t_light(ThemePreference::Light, w, cx);
                                                        }),
                                                    )
                                                    .child(
                                                        pill_btn(
                                                            "set-thm-dark",
                                                            tr(locale, TextKey::ThemeDark),
                                                            state.draft_settings.theme
                                                                == ThemePreference::Dark,
                                                            theme,
                                                        )
                                                        .on_click(move |_, w, cx| {
                                                            t_dark(ThemePreference::Dark, w, cx);
                                                        }),
                                                    ),
                                            ),
                                    ),
                            )
                            // RAM Caps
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
                            ))
                            // AI Provider Profiles
                            .child(
                                div()
                                    .pt(px(8.0))
                                    .border_t_1()
                                    .border_color(rgb(theme.border))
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
                                                .on_click(move |_, w, cx| {
                                                    k_oai(ProviderKind::OpenAiCompat, w, cx);
                                                }),
                                            )
                                            .child(
                                                pill_btn(
                                                    "set-kind-gem",
                                                    "Gemini",
                                                    active_kind == ProviderKind::Gemini,
                                                    theme,
                                                )
                                                .on_click(move |_, w, cx| {
                                                    k_gem(ProviderKind::Gemini, w, cx);
                                                }),
                                            )
                                            .child(
                                                pill_btn(
                                                    "set-kind-cla",
                                                    "Claude",
                                                    active_kind == ProviderKind::Claude,
                                                    theme,
                                                )
                                                .on_click(move |_, w, cx| {
                                                    k_cla(ProviderKind::Claude, w, cx);
                                                }),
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
                                                        .child(tr(
                                                            locale,
                                                            TextKey::SettingsLocalEndpoint,
                                                        )),
                                                )
                                                .on_click(move |_, w, cx| on_local(w, cx)),
                                        )
                                    })
                                    .child(label_muted(tr(locale, TextKey::SettingsBaseUrl), theme))
                                    .child(Input::new(base_url_input).cleanable(false))
                                    .child(label_muted(tr(locale, TextKey::SettingsModel), theme))
                                    .child(Input::new(model_input).cleanable(false))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(label_muted(
                                                tr(locale, TextKey::SettingsApiKey),
                                                theme,
                                            ))
                                            .when(state.has_saved_key, |el| {
                                                el.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(theme.accent))
                                                        .child(tr(
                                                            locale,
                                                            TextKey::SettingsApiKeySaved,
                                                        )),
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
                                                div().flex_1().child(
                                                    Input::new(api_key_input).cleanable(true),
                                                ),
                                            )
                                            .child(
                                                pill_btn(
                                                    "set-save-key",
                                                    tr(locale, TextKey::SettingsSaveKey),
                                                    false,
                                                    theme,
                                                )
                                                .on_click(move |_, w, cx| on_save_key(w, cx)),
                                            )
                                            .child(
                                                pill_btn(
                                                    "set-clear-key",
                                                    tr(locale, TextKey::SettingsClearKey),
                                                    false,
                                                    theme,
                                                )
                                                .on_click(move |_, w, cx| on_clear_key(w, cx)),
                                            ),
                                    ),
                            )
                            .when_some(state.status_message.as_ref(), |el, msg| {
                                el.child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0x00D1_3438))
                                        .child(msg.clone()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .pt(px(8.0))
                            .border_t_1()
                            .border_color(rgb(theme.border))
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("set-save-all")
                                    .px(px(14.0))
                                    .py(px(6.0))
                                    .rounded(px(4.0))
                                    .cursor_pointer()
                                    .bg(rgb(theme.accent))
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(rgb(0x00FF_FFFF))
                                    .child(tr(locale, TextKey::SettingsSave))
                                    .on_click(move |_, w, cx| on_save(w, cx)),
                            ),
                    ),
            )
            .into_any_element(),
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
    div()
        .id(id)
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(4.0))
        .cursor_pointer()
        .border_1()
        .border_color(rgb(if active { theme.accent } else { theme.border }))
        .bg(if active {
            theme.selection_bg()
        } else {
            rgb(theme.surface)
        })
        .text_xs()
        .text_color(rgb(theme.text_primary))
        .child(label.to_owned())
}
