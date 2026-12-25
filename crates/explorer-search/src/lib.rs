//! Hybrid search query parsing, Turkish-safe text folding, filtering, and parallel scanning
//! for `ExplorerRS`.

#![deny(missing_docs)]

pub mod backend;
pub mod coordinator;
pub mod error;
pub mod hot_index;
pub mod parallel;
pub mod query;

pub use backend::{SearchBackend, SearchHit, SearchStats};
pub use coordinator::{SearchCoordinator, SearchHandle};
pub use error::SearchError;
pub use hot_index::{DEFAULT_HOT_INDEX_MAX_BYTES, HotMemoryIndexBackend};
pub use parallel::{ParallelWin32Backend, should_descend};
pub use query::{FileKind, ParsedQuery, fold_search_text, matches_filters, parse_query};
