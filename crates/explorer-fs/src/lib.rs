//! Low-memory Win32 filesystem primitives, directory streaming, watching, archives, and
//! credential storage for `ExplorerRS`.

#![deny(missing_docs)]

pub mod error;
pub mod model;
pub mod path;
pub mod reader;
pub mod watcher;

pub use error::FsError;
pub use model::{
    DriveInfo, DriveKind, EntryFlags, ExtId, ExtInterner, FileEntry, Location, QuickAccessKind,
};
pub use path::{canonicalize_win32, to_extended_win32_path};
pub use reader::{DirChunk, ReadOptions, known_quick_access_dirs, list_drives, stream_directory};
pub use watcher::{DirWatcher, WatchEvent};
