//! UI-agnostic multi-window navigation state, settings persistence, natural sorting, and
//! compile-time localization (`tr`/`en`) for `ExplorerRS`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

pub mod error;
pub mod i18n;
pub mod settings;
pub mod shortcuts;
pub mod sort;
pub mod state;
pub mod workspaces;

pub use error::CoreError;
pub use i18n::{Locale, TextKey, detect_system_locale, format_bytes, locale_from_lang_id, tr};
pub use settings::{
    AddressBarCommand, AiLanguageMode, AppSettings, ContextMenuConfig, CustomMenuEntry,
    CustomNewEntry, DEFAULT_JOURNAL_RETENTION, DEFAULT_SEARCH_INDEX_MB, DEFAULT_THUMBNAIL_CACHE_MB,
    MAX_JOURNAL_RETENTION, MAX_SEARCH_INDEX_MB, MAX_THUMBNAIL_CACHE_MB, MIN_JOURNAL_RETENTION,
    MIN_SEARCH_INDEX_MB, MIN_THUMBNAIL_CACHE_MB, PreviewSize, ThemePreference, ViewMode,
    default_settings_path, load_settings, save_settings_atomic,
};
pub use shortcuts::{
    ShortcutAction, effective_shortcut_binding, format_shortcut_display, is_valid_shortcut_binding,
    normalize_shortcut_binding,
};
pub use sort::{
    DateGroup, EntryGroupRange, GroupBy, NameGroup, SizeGroup, SortColumn, SortDirection,
    civil_from_days, compare_natural, compute_entry_groups, date_group_for_timestamp,
    sort_and_group_entries_by_key, sort_entries, sort_entries_by_key,
    sort_entries_by_key_with_seed, sort_entries_with_seed,
};
pub use state::{
    AppState, ClipboardIntent, ClipboardOp, CloseTabOutcome, MAX_HISTORY_LEN, RightDrawer, TabId,
    TabState, WindowId, WindowState,
};
pub use workspaces::{
    SerializedLocation, WORKSPACE_COLOR_PALETTE, Workspace, WorkspaceIcon, WorkspacePaneState,
    WorkspaceStore, current_unix_epoch_s, default_workspaces_path, load_workspaces,
    save_workspaces_atomic,
};
