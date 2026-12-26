//! Application configuration schema and atomic TOML persistence.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::i18n::Locale;

/// Default thumbnail LRU cache budget in megabytes (Spec §8).
pub const DEFAULT_THUMBNAIL_CACHE_MB: u16 = 16;
/// Minimum allowed thumbnail LRU cache budget in megabytes.
pub const MIN_THUMBNAIL_CACHE_MB: u16 = 4;
/// Maximum allowed thumbnail LRU cache budget in megabytes.
pub const MAX_THUMBNAIL_CACHE_MB: u16 = 32;

/// Default hot in-memory search index budget in megabytes (Spec §8).
pub const DEFAULT_SEARCH_INDEX_MB: u16 = 8;
/// Minimum allowed hot search index budget in megabytes.
pub const MIN_SEARCH_INDEX_MB: u16 = 2;
/// Maximum allowed hot search index budget in megabytes.
pub const MAX_SEARCH_INDEX_MB: u16 = 15;

/// Default number of AI Organizer WAL undo journals retained on disk (Spec §8).
pub const DEFAULT_JOURNAL_RETENTION: usize = 20;
/// Minimum allowed AI Organizer WAL journal retention count.
pub const MIN_JOURNAL_RETENTION: usize = 1;
/// Maximum allowed AI Organizer WAL journal retention count.
pub const MAX_JOURNAL_RETENTION: usize = 100;

const MAX_TEMP_ATTEMPTS: usize = 1024;
static TEMP_SETTINGS_SEQ: AtomicU64 = AtomicU64::new(0);

/// Color theme preference for the `ExplorerRS` UI.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    /// Follow the active Windows system theme (`AppsUseLightTheme`).
    #[default]
    System,
    /// Force the Fluent Light theme.
    Light,
    /// Force the Fluent Dark theme.
    Dark,
}

/// File list layout mode for directory tabs.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMode {
    /// Tabular view displaying Name, Date Modified, Type, and Size columns.
    #[default]
    Details,
    /// Compact list view displaying filenames and icons.
    List,
    /// Virtualized grid view displaying lazily loaded thumbnails.
    LargeIcons,
}

/// Folder-naming language policy used by the AI Organizer.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiLanguageMode {
    /// Name generated folders and rationales in the active UI locale (`tr` or `en`).
    #[default]
    UiLanguage,
    /// Match the language already used by existing folder names in the target directory.
    ExistingFolderLanguage,
}

/// Persistent user configuration serialized to `settings.toml`.
///
/// API keys and credentials are **never** stored in this struct; they live exclusively in Windows
/// Credential Manager under `ExplorerRS/` via `explorer_fs::CredentialStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// Maximum thumbnail LRU cache size in MB (default `16`, clamped to `4..=32` on load).
    pub thumbnail_cache_mb: u16,
    /// Maximum hot in-memory search index size in MB (default `8`, clamped to `2..=15` on load).
    pub search_index_mb: u16,
    /// Maximum completed AI Organizer WAL journals kept for Undo (default `20`, clamped to
    /// `1..=100` on load).
    pub journal_retention: usize,
    /// Explicit UI locale override (`None` follows Windows display language via
    /// [`crate::detect_system_locale`]).
    pub locale: Option<Locale>,
    /// Application light/dark/system theme preference.
    pub theme: ThemePreference,
    /// Default file view mode for newly opened tabs.
    pub default_view: ViewMode,
    /// Whether hidden files and folders are visible by default.
    pub show_hidden: bool,
    /// Whether AI Organizer may propose renames for single ambiguous filenames.
    pub ai_rename_ambiguous: bool,
    /// Whether AI Organizer excludes cloud-only (`OneDrive`) placeholders by default.
    pub ai_exclude_cloud_placeholders: bool,
    /// Language policy for AI Organizer destination folder names.
    pub ai_language_mode: AiLanguageMode,
    /// User-pinned local folders shown in Quick Access.
    pub pinned_folders: Vec<PathBuf>,
    /// User-pinned UNC network shares (`\\server\share`) shown in the sidebar.
    pub pinned_unc_shares: Vec<PathBuf>,
    /// Windows Quick Access folders explicitly unpinned inside `ExplorerRS` so they remain hidden
    /// immediately even if Windows Shell caches Quick Access items.
    pub unpinned_windows_folders: Vec<PathBuf>,
    /// User-customized keyboard shortcut overrides (`action_key -> "ctrl-shift-k"`).
    pub shortcuts: BTreeMap<String, String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            thumbnail_cache_mb: DEFAULT_THUMBNAIL_CACHE_MB,
            search_index_mb: DEFAULT_SEARCH_INDEX_MB,
            journal_retention: DEFAULT_JOURNAL_RETENTION,
            locale: None,
            theme: ThemePreference::System,
            default_view: ViewMode::Details,
            show_hidden: false,
            ai_rename_ambiguous: true,
            ai_exclude_cloud_placeholders: true,
            ai_language_mode: AiLanguageMode::UiLanguage,
            pinned_folders: Vec::new(),
            pinned_unc_shares: Vec::new(),
            unpinned_windows_folders: Vec::new(),
            shortcuts: BTreeMap::new(),
        }
    }
}

impl AppSettings {
    /// Returns a copy of `self` with RAM and journal retention limits clamped to spec bounds.
    #[must_use]
    pub fn clamped(mut self) -> Self {
        self.clamp_in_place();
        self
    }

    fn clamp_in_place(&mut self) {
        self.thumbnail_cache_mb = self
            .thumbnail_cache_mb
            .clamp(MIN_THUMBNAIL_CACHE_MB, MAX_THUMBNAIL_CACHE_MB);
        self.search_index_mb = self
            .search_index_mb
            .clamp(MIN_SEARCH_INDEX_MB, MAX_SEARCH_INDEX_MB);
        self.journal_retention = self
            .journal_retention
            .clamp(MIN_JOURNAL_RETENTION, MAX_JOURNAL_RETENTION);
    }
}

/// Resolves the default per-user `settings.toml` path using [`directories::ProjectDirs`].
///
/// Returns `None` only if the platform user configuration directory cannot be determined.
#[must_use]
pub fn default_settings_path() -> Option<PathBuf> {
    ProjectDirs::from("", "", "ExplorerRS").map(|dirs| dirs.config_dir().join("settings.toml"))
}

/// Loads [`AppSettings`] from `path`, clamping RAM and retention caps to spec limits.
///
/// If `path` does not exist (`ErrorKind::NotFound`), returns [`AppSettings::default()`].
///
/// # Errors
///
/// - Returns [`CoreError::Io`] if reading `path` fails for any reason other than `NotFound`.
/// - Returns [`CoreError::SettingsParse`] if the file contains invalid TOML, unknown enum values
///   (such as unsupported locale codes), or incompatible field types.
pub fn load_settings(path: &Path) -> Result<AppSettings, CoreError> {
    let raw = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(AppSettings::default()),
        Err(source) => {
            return Err(CoreError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let mut settings: AppSettings = toml::from_str(&raw)?;
    settings.clamp_in_place();
    Ok(settings)
}

/// Atomically persists `settings` as pretty-printed TOML at `path`.
///
/// Creates missing parent directories, writes the full payload into a uniquely named sibling
/// temporary file, flushes data to disk via `sync_data()`, closes the file handle, and atomically
/// swaps it into `path` via [`explorer_fs::replace_file_atomic`]. Any error before the final swap
/// removes the temporary file automatically via an RAII guard.
///
/// # Errors
///
/// - Returns [`CoreError::InvalidSettingsPath`] if `path` is empty or has no filename component.
/// - Returns [`CoreError::SettingsSerialize`] if TOML serialization fails.
/// - Returns [`CoreError::Io`] if directory creation, temp file creation, writing, or syncing
///   fails.
/// - Returns [`CoreError::Fs`] if the atomic Win32 replacement (`MoveFileExW`) fails.
pub fn save_settings_atomic(path: &Path, settings: &AppSettings) -> Result<(), CoreError> {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return Err(CoreError::InvalidSettingsPath(path.to_path_buf()));
    }

    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    if parent != Path::new(".") {
        fs::create_dir_all(parent).map_err(|source| CoreError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let payload = toml::to_string_pretty(settings)?;
    let mut temp_guard = create_unique_sibling_temp(parent)?;
    let tmp_path = temp_guard.path().to_path_buf();

    {
        let Some(file) = temp_guard.file_mut() else {
            return Err(CoreError::Io {
                path: tmp_path,
                source: io::Error::other("temporary settings file handle unavailable"),
            });
        };
        file.write_all(payload.as_bytes())
            .map_err(|source| CoreError::Io {
                path: tmp_path.clone(),
                source,
            })?;
        file.sync_data().map_err(|source| CoreError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    // Close the Windows handle before invoking `MoveFileExW` replacement.
    temp_guard.close_file();
    explorer_fs::replace_file_atomic(&tmp_path, path)?;
    temp_guard.disarm();
    Ok(())
}

struct TempFileGuard {
    path: PathBuf,
    file: Option<File>,
    armed: bool,
}

impl TempFileGuard {
    const fn new(path: PathBuf, file: File) -> Self {
        Self {
            path,
            file: Some(file),
            armed: true,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn file_mut(&mut self) -> Option<&mut File> {
        self.file.as_mut()
    }

    fn close_file(&mut self) {
        self.file.take();
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        // Close the open file handle before unlinking so FAT32/exFAT/SMB do not reject deletion.
        self.file.take();
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn create_unique_sibling_temp(parent_dir: &Path) -> Result<TempFileGuard, CoreError> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let seq = TEMP_SETTINGS_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent_dir.join(format!(".settings-{pid}-{seq:x}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok(TempFileGuard::new(candidate, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(CoreError::Io {
                    path: parent_dir.to_path_buf(),
                    source,
                });
            }
        }
    }

    Err(CoreError::Io {
        path: parent_dir.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "unable to allocate unique temporary settings file",
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    use super::{
        AiLanguageMode, AppSettings, ThemePreference, ViewMode, default_settings_path,
        load_settings, save_settings_atomic,
    };
    use crate::error::CoreError;
    use crate::i18n::Locale;

    #[test]
    fn defaults_enforce_spec_ram_and_journal_caps() {
        let defaults = AppSettings::default();
        assert_eq!(defaults.thumbnail_cache_mb, 16);
        assert_eq!(defaults.search_index_mb, 8);
        assert_eq!(defaults.journal_retention, 20);
        assert_eq!(defaults.locale, None);
        assert_eq!(defaults.theme, ThemePreference::System);
        assert_eq!(defaults.default_view, ViewMode::Details);
        assert!(!defaults.show_hidden);
        assert!(defaults.ai_rename_ambiguous);
        assert!(defaults.ai_exclude_cloud_placeholders);
        assert_eq!(defaults.ai_language_mode, AiLanguageMode::UiLanguage);
        assert_eq!(defaults.pinned_folders, Vec::<PathBuf>::new());
        assert_eq!(defaults.pinned_unc_shares, Vec::<PathBuf>::new());
    }

    #[test]
    fn save_atomic_and_load_roundtrips_and_rejects_corrupt_toml() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("nested").join("settings.toml");

        let custom = AppSettings {
            thumbnail_cache_mb: 24,
            search_index_mb: 12,
            journal_retention: 35,
            locale: Some(Locale::Tr),
            theme: ThemePreference::Dark,
            default_view: ViewMode::LargeIcons,
            show_hidden: true,
            ai_rename_ambiguous: false,
            ai_exclude_cloud_placeholders: true,
            ai_language_mode: AiLanguageMode::ExistingFolderLanguage,
            pinned_folders: vec![PathBuf::from(r"C:\Users\Demo\Projects")],
            pinned_unc_shares: vec![PathBuf::from(r"\\nas\archive")],
            unpinned_windows_folders: Vec::new(),
            shortcuts: std::collections::BTreeMap::from([(
                "open_workspaces".to_owned(),
                "ctrl-shift-k".to_owned(),
            )]),
        };

        save_settings_atomic(&path, &custom).unwrap();
        let loaded = load_settings(&path).unwrap();
        assert_eq!(loaded, custom);

        // Verify serialized TOML contains zero API key or secret fields.
        let raw_toml = fs::read_to_string(&path).unwrap();
        let lower = raw_toml.to_ascii_lowercase();
        for forbidden in ["api_key", "apikey", "secret", "password", "token", "bearer"] {
            assert!(
                !lower.contains(forbidden),
                "settings.toml must never serialize secret field `{forbidden}`:\n{raw_toml}"
            );
        }

        // Verify atomic overwrite leaves no orphaned sibling temp files.
        let updated = AppSettings {
            locale: Some(Locale::En),
            theme: ThemePreference::Light,
            ..custom
        };
        save_settings_atomic(&path, &updated).unwrap();
        assert_eq!(load_settings(&path).unwrap(), updated);

        let siblings: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(siblings, vec!["settings.toml"]);

        // Garbage TOML must return Err(CoreError::SettingsParse(_)) and never panic.
        fs::write(&path, "[[[not valid toml = = =").unwrap();
        let corrupt_err = load_settings(&path).unwrap_err();
        assert!(matches!(corrupt_err, CoreError::SettingsParse(_)));

        // Unknown locale value must also fail cleanly with SettingsParse.
        fs::write(&path, "locale = \"fr\"\n").unwrap();
        let locale_err = load_settings(&path).unwrap_err();
        assert!(matches!(locale_err, CoreError::SettingsParse(_)));
    }

    #[test]
    fn load_settings_returns_defaults_when_file_missing() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist.toml");
        let loaded = load_settings(&missing).unwrap();
        assert_eq!(loaded, AppSettings::default());
    }

    #[test]
    fn load_settings_clamps_out_of_range_ram_and_journal_caps() {
        let tmp = TempDir::new().unwrap();
        let low_path = tmp.path().join("low.toml");
        fs::write(
            &low_path,
            "thumbnail_cache_mb = 0\nsearch_index_mb = 1\njournal_retention = 0\n",
        )
        .unwrap();
        let low = load_settings(&low_path).unwrap();
        assert_eq!(low.thumbnail_cache_mb, 4);
        assert_eq!(low.search_index_mb, 2);
        assert_eq!(low.journal_retention, 1);

        let high_path = tmp.path().join("high.toml");
        fs::write(
            &high_path,
            "thumbnail_cache_mb = 512\nsearch_index_mb = 999\njournal_retention = 5000\n",
        )
        .unwrap();
        let high = load_settings(&high_path).unwrap();
        assert_eq!(high.thumbnail_cache_mb, 32);
        assert_eq!(high.search_index_mb, 15);
        assert_eq!(high.journal_retention, 100);

        let manual = AppSettings {
            thumbnail_cache_mb: 100,
            search_index_mb: 0,
            journal_retention: 250,
            ..AppSettings::default()
        }
        .clamped();
        assert_eq!(manual.thumbnail_cache_mb, 32);
        assert_eq!(manual.search_index_mb, 2);
        assert_eq!(manual.journal_retention, 100);
    }

    #[test]
    fn save_settings_atomic_rejects_empty_and_root_paths() {
        let settings = AppSettings::default();
        assert!(matches!(
            save_settings_atomic(Path::new(""), &settings),
            Err(CoreError::InvalidSettingsPath(_))
        ));
        assert!(matches!(
            save_settings_atomic(Path::new(r"C:\"), &settings),
            Err(CoreError::InvalidSettingsPath(_))
        ));
    }

    #[test]
    fn save_settings_atomic_cleans_up_temp_file_when_replace_fails() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("existing_dir_as_target");
        fs::create_dir(&target_dir).unwrap();

        let err = save_settings_atomic(&target_dir, &AppSettings::default()).unwrap_err();
        assert!(matches!(err, CoreError::Fs(_)));

        let siblings: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(siblings, vec!["existing_dir_as_target"]);
    }

    #[test]
    fn default_settings_path_resolves_to_settings_toml() {
        let path = default_settings_path().unwrap();
        assert_eq!(
            path.file_name().and_then(|name| name.to_str()),
            Some("settings.toml")
        );
    }
}
