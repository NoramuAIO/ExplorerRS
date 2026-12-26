//! Error types for `explorer-fs`.

use std::fmt;
use std::path::{Path, PathBuf};

/// Structured error type returned by all fallible operations in `explorer-fs`.
#[derive(Debug, thiserror::Error)]
pub enum FsError {
    /// An I/O error associated with a filesystem path.
    #[error("I/O error for `{}`: {source}", path.display())]
    Io {
        /// Filesystem path involved in the failed I/O operation.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },

    /// A Win32 API call returned a failure status code.
    #[error("Win32 `{api}` failed with code 0x{code:08x}{}", OptionalPathDisplay(path.as_deref()))]
    Win32 {
        /// Name of the Win32 API function that failed.
        api: &'static str,
        /// Win32 error code (`GetLastError()` or `HRESULT` bits).
        code: u32,
        /// Optional path associated with the Win32 call.
        path: Option<PathBuf>,
    },

    /// A path is syntactically invalid, unsafe (for example Zip Slip), or unsupported.
    #[error("invalid path: `{}`", .0.display())]
    InvalidPath(PathBuf),

    /// A `.zip` archive operation failed.
    #[error("ZIP archive error: {0}")]
    Zip(#[from] zip::result::ZipError),

    /// A Windows Credential Manager operation failed.
    #[error("credential store error: {0}")]
    Credential(String),

    /// The operation was cancelled via its generation token or cancellation flag.
    #[error("operation cancelled")]
    Cancelled,
}

impl FsError {
    /// Returns `true` when this error represents a Windows Access Denied (`ERROR_ACCESS_DENIED` /
    /// `E_ACCESSDENIED` / `PermissionDenied`) failure.
    #[must_use]
    pub fn is_access_denied(&self) -> bool {
        const ERROR_ACCESS_DENIED_CODE: u32 = 5;
        const E_ACCESSDENIED_CODE: u32 = 0x8007_0005;
        match self {
            Self::Win32 { code, .. } => {
                *code == ERROR_ACCESS_DENIED_CODE || *code == E_ACCESSDENIED_CODE
            }
            Self::Io { source, .. } => source.kind() == std::io::ErrorKind::PermissionDenied,
            _ => false,
        }
    }
}

struct OptionalPathDisplay<'a>(Option<&'a Path>);

impl fmt::Display for OptionalPathDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(path) = self.0 {
            write!(f, " for `{}`", path.display())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::io;
    use std::path::PathBuf;

    use zip::result::ZipError;

    use super::FsError;

    fn assert_send_sync_static<T: Send + Sync + 'static>() {}

    #[test]
    fn fs_error_formats_all_variants_and_exposes_io_source() {
        assert_send_sync_static::<FsError>();

        let io_err = FsError::Io {
            path: PathBuf::from(r"C:\missing.txt"),
            source: io::Error::new(io::ErrorKind::NotFound, "not found"),
        };
        assert!(io_err.to_string().contains(r"C:\missing.txt"));
        assert!(io_err.source().is_some());

        let win32_with_path = FsError::Win32 {
            api: "FindFirstFileExW",
            code: 5,
            path: Some(PathBuf::from(r"C:\System Volume Information")),
        };
        let msg = win32_with_path.to_string();
        assert!(msg.contains("FindFirstFileExW"));
        assert!(msg.contains(r"C:\System Volume Information"));

        let win32_no_path = FsError::Win32 {
            api: "GetLogicalDrives",
            code: 0,
            path: None,
        };
        assert!(win32_no_path.to_string().contains("GetLogicalDrives"));

        let invalid = FsError::InvalidPath(PathBuf::from("../evil.txt"));
        assert!(invalid.to_string().contains("../evil.txt"));

        let zip_err: FsError = ZipError::FileNotFound.into();
        assert!(matches!(zip_err, FsError::Zip(ZipError::FileNotFound)));

        let cred_err = FsError::Credential("access denied".to_owned());
        assert!(cred_err.to_string().contains("access denied"));

        let cancelled = FsError::Cancelled;
        assert_eq!(cancelled.to_string(), "operation cancelled");
    }
}
