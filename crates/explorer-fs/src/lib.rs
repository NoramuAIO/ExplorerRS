//! Low-memory Win32 filesystem primitives, directory streaming, watching, archives, and
//! credential storage for `ExplorerRS`.

#![deny(missing_docs)]

pub mod archive;
pub mod credentials;
pub mod drag_drop;
pub mod error;
pub mod icons;
pub mod model;
pub mod ops;
pub mod path;
pub mod reader;
pub mod watcher;

pub use archive::{extract_zip_entries, list_zip_dir};
pub use credentials::{
    CREDENTIAL_TARGET_PREFIX, CredentialStore, MemoryCredentialStore, WindowsCredentialStore,
};
pub use drag_drop::{DropEffect, DropSink, DropTargetRegistration, OleDragDropBridge};
pub use error::FsError;
pub use icons::{
    DEFAULT_ICON_CACHE_BYTES, DEFAULT_THUMBNAIL_CACHE_BYTES, IconCache, RgbaImage, ThumbnailCache,
    is_per_file_icon_ext, thumbnail_flags_for,
};
pub use model::{
    DriveInfo, DriveKind, EntryFlags, ExtId, ExtInterner, FileEntry, Location, NetworkLocation,
    QuickAccessKind,
};
pub use ops::{
    ShellOpKind, ShellOpWorker, move_cross_volume_safe, move_same_volume_atomic, open_path_default,
    open_properties_dialog, open_shell_target, open_system_recycle_bin, replace_file_atomic,
    system_ui_language_id, unpin_from_windows_quick_access,
};
pub use path::{canonicalize_win32, to_extended_win32_path};
pub use reader::{
    DirChunk, ReadOptions, known_quick_access_dirs, list_drives, list_network_locations,
    list_windows_pinned_folders, stream_directory,
};
pub use watcher::{DirWatcher, WatchEvent};
