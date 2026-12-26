//! Error types for `explorer-ai`.

use std::path::PathBuf;

use thiserror::Error;

/// Top-level error type for AI organization operations.
#[derive(Debug, Error)]
pub enum AiError {
    /// I/O error encountered while inspecting local files.
    #[error("filesystem I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// A proposed AI organization plan failed safety or structural validation.
    #[error("invalid organization plan: {0}")]
    Validation(#[from] PlanValidationError),

    /// Filesystem enumeration or move error from `explorer-fs`.
    #[error("filesystem enumeration error: {0}")]
    Fs(#[from] explorer_fs::FsError),

    /// JSON serialization or deserialization error in the WAL journal.
    #[error("journal serialization error: {0}")]
    Json(#[from] serde_json::Error),

    /// WAL journal integrity or state error.
    #[error("journal error: {0}")]
    Journal(String),

    /// Requested transaction ID was not found in the journal directory.
    #[error("transaction not found: {0}")]
    TransactionNotFound(String),

    /// User approval selection is invalid or references non-existent paths.
    #[error("invalid approval selection: {0}")]
    InvalidApproval(String),

    /// The operation was cancelled via the cancellation flag.
    #[error("operation cancelled")]
    Cancelled,

    /// HTTP transport or TLS error communicating with an AI provider.
    #[error("AI provider HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    /// AI provider returned an unexpected HTTP status or malformed structured response.
    #[error("invalid AI provider response: {0}")]
    InvalidResponse(String),

    /// Required API key or credential was not provided for a cloud AI provider.
    #[error("missing credentials for AI provider: {0}")]
    MissingCredentials(String),
}

/// Validation errors for AI-proposed folder organization plans.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PlanValidationError {
    /// Target path is inside a forbidden OS or system directory.
    #[error("target path is in a forbidden system location: {0}")]
    ForbiddenSystemPath(String),

    /// Operation attempts to split or mutate an atomic project/app unit.
    #[error("cannot modify contents of atomic unit ({0})")]
    AtomicUnitViolation(String),

    /// Operation touches a secret or credential file.
    #[error("cannot process secret file: {0}")]
    SecretFileViolation(String),

    /// Target path escapes or lies outside `SafetyPolicy::allowed_target_roots`.
    #[error("target path is outside allowed target roots: {0}")]
    TargetOutsideAllowedRoots(String),

    /// Source path lies outside `SafetyPolicy::source_roots`.
    #[error("source path is outside allowed source roots: {0}")]
    SourceOutsideAllowedRoots(String),

    /// Source path does not exist in the scanned snapshot.
    #[error("source path is not in scan snapshot: {0}")]
    SourceNotInSnapshot(String),

    /// Move would place a directory inside itself or onto itself.
    #[error("circular move rejected: {} -> {}", src.display(), dst.display())]
    CircularMove {
        /// Source path of the circular move.
        src: PathBuf,
        /// Destination path of the circular move.
        dst: PathBuf,
    },

    /// Path is empty, malformed, or contains invalid segments.
    #[error("invalid path in plan: {0}")]
    InvalidPath(String),

    /// Operation targets a cloud-only placeholder when excluded by policy.
    #[error("cloud placeholder excluded by policy: {0}")]
    CloudPlaceholderViolation(String),

    /// Multiple operations target the same source path.
    #[error("duplicate source path in plan: {0}")]
    DuplicateSource(String),
}
