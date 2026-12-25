//! Object-safe search backend trait and result types.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use compact_str::CompactString;
use crossbeam_channel::Sender;
use explorer_fs::EntryFlags;

use crate::{ParsedQuery, SearchError};

/// A single matching filesystem entry produced by a [`SearchBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// Full path to the matched entry.
    pub path: PathBuf,
    /// Display filename of the matched entry.
    pub name: CompactString,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// Last modification timestamp in nanoseconds since the Unix epoch.
    pub modified_ns: i64,
    /// Win32 and cloud attribute bitflags.
    pub flags: EntryFlags,
    /// Fuzzy match score (higher is a better match; `0` when no free-text query is present).
    pub score: u32,
}

/// Summary statistics for a completed or cancelled search operation.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub struct SearchStats {
    /// Total number of directory entries inspected during the search.
    pub scanned: usize,
    /// Total number of matching hits emitted to the sink.
    pub matched: usize,
    /// Wall-clock duration of the search in milliseconds.
    pub elapsed_ms: u64,
    /// `true` if the search terminated early due to cancellation.
    pub cancelled: bool,
}

/// Object-safe backend interface for executing cancellable file searches.
pub trait SearchBackend: Send + Sync {
    /// Returns the static human-readable name of this backend.
    fn name(&self) -> &'static str;

    /// Returns `true` if this backend can search under `root`.
    fn supports_scope(&self, root: &Path) -> bool;

    /// Executes a search for `query` under `root`, streaming [`SearchHit`] items to `sink`
    /// until completion or `cancel` is set.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError`] if `root` cannot be accessed or an unrecoverable I/O error occurs.
    fn search(
        &self,
        query: &ParsedQuery,
        root: &Path,
        cancel: &AtomicBool,
        sink: &Sender<SearchHit>,
    ) -> Result<SearchStats, SearchError>;
}
