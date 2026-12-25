//! Error types for `explorer-ai`.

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
}
