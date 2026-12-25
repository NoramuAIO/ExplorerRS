//! Hybrid search query parsing, Turkish-safe text folding, and filtering for `ExplorerRS`.

#![deny(missing_docs)]

pub mod error;
pub mod query;

pub use error::SearchError;
pub use query::{FileKind, ParsedQuery, fold_search_text, matches_filters, parse_query};
