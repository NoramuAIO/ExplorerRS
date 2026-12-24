//! Low-memory Win32 filesystem primitives, directory streaming, watching, archives, and
//! credential storage for `ExplorerRS`.

#![deny(missing_docs)]

pub mod error;
pub mod model;
pub mod path;

pub use error::FsError;
pub use model::{
    DriveInfo, DriveKind, EntryFlags, ExtId, ExtInterner, FileEntry, Location, QuickAccessKind,
};
pub use path::{canonicalize_win32, to_extended_win32_path};
