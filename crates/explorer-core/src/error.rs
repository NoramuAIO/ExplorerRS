//! Structured error types for `explorer-core`.

use std::path::PathBuf;

use crate::state::{TabId, WindowId};

/// Structured error type returned by all fallible operations in `explorer-core`.
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    /// An underlying filesystem operation in `explorer-fs` failed.
    #[error(transparent)]
    Fs(#[from] explorer_fs::FsError),

    /// A filesystem I/O error associated with a settings or state path.
    #[error("I/O error for `{}`: {source}", path.display())]
    Io {
        /// Path involved in the failed I/O operation.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },

    /// Failed to parse `settings.toml` due to invalid syntax, unknown enum values, or wrong types.
    #[error("failed to parse settings TOML: {0}")]
    SettingsParse(#[from] toml::de::Error),

    /// Failed to serialize [`crate::AppSettings`] into TOML format.
    #[error("failed to serialize settings TOML: {0}")]
    SettingsSerialize(#[from] toml::ser::Error),

    /// The supplied settings path is empty or does not refer to a file.
    #[error("invalid settings file path: `{}`", .0.display())]
    InvalidSettingsPath(PathBuf),

    /// The referenced window identifier does not correspond to an open window.
    #[error("invalid window id: {0}")]
    InvalidWindow(WindowId),

    /// The referenced tab identifier does not correspond to an open tab in the target window.
    #[error("invalid tab id: {0}")]
    InvalidTab(TabId),

    /// An operation required an active focused window, but no window is currently open.
    #[error("no active window available")]
    NoActiveWindow,
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;
    use std::path::PathBuf;

    use explorer_fs::FsError;

    use super::CoreError;
    use crate::state::{TabId, WindowId};

    fn assert_send_sync_static<T: Send + Sync + 'static>() {}

    #[test]
    fn core_error_is_send_sync_and_formats_all_variants() {
        assert_send_sync_static::<CoreError>();

        let fs_err: CoreError = FsError::Cancelled.into();
        assert_eq!(fs_err.to_string(), "operation cancelled");

        let io_err = CoreError::Io {
            path: PathBuf::from(r"C:\config\settings.toml"),
            source: io::Error::new(io::ErrorKind::PermissionDenied, "denied"),
        };
        assert!(io_err.to_string().contains("settings.toml"));
        assert!(io_err.source().is_some());

        let parse_err: CoreError = toml::from_str::<toml::Value>("[[bad").unwrap_err().into();
        assert!(matches!(parse_err, CoreError::SettingsParse(_)));
        assert!(parse_err.to_string().contains("parse settings TOML"));

        let invalid = CoreError::InvalidSettingsPath(PathBuf::from(r"C:\"));
        assert!(invalid.to_string().contains(r"C:\"));

        let invalid_win = CoreError::InvalidWindow(WindowId(12));
        assert!(invalid_win.to_string().contains("12"));

        let invalid_tab = CoreError::InvalidTab(TabId(34));
        assert!(invalid_tab.to_string().contains("34"));

        let no_win = CoreError::NoActiveWindow;
        assert!(no_win.to_string().contains("no active window"));
    }
}
