//! Error types for `explorer-search`.

use std::path::PathBuf;

/// Structured error type returned by fallible operations in `explorer-search`.
#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    /// An underlying filesystem error occurred during search or indexing.
    #[error("filesystem error: {0}")]
    Fs(#[from] explorer_fs::FsError),

    /// An I/O error associated with a searched path.
    #[error("I/O error for `{}`: {source}", path.display())]
    Io {
        /// Path involved in the failed I/O operation.
        path: PathBuf,
        /// Underlying OS I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The search operation was cancelled.
    #[error("search cancelled")]
    Cancelled,

    /// Failed to initialize the parallel search thread pool.
    #[error("failed to initialize search thread pool: {0}")]
    ThreadPool(#[from] rayon::ThreadPoolBuildError),
}
