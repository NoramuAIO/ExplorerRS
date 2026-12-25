//! AI organization guards, bilingual ambiguity heuristics, bounded content extractors, and
//! PII/secret redaction for `ExplorerRS`.

#![deny(missing_docs)]

pub mod ambiguity;
pub mod error;
pub mod extract;
pub mod guard;
pub mod journal;
pub mod plan;
pub mod provider;
pub mod redact;
pub mod scanner;

pub use ambiguity::is_ambiguous_filename;
pub use error::{AiError, PlanValidationError};
pub use extract::extract_bounded_summary;
pub use guard::{AtomicUnitKind, detect_atomic_unit, is_forbidden_system_path, is_secret_file};
pub use journal::{
    DEFAULT_MAX_RETAINED, FailedRestore, JournalStore, TransactionStatus, TransactionSummary,
    UndoReport,
};
pub use plan::{
    ApprovalSelection, Approved, ConflictResolution, Draft, ExecProgress, ExecutionReport,
    FailedOp, OrganizationPlan, PlanOp, SafetyPolicy, Validated,
};
pub use provider::{
    AiProvider, ChunkedPlanner, ClaudeProvider, GeminiProvider, OpenAiCompatProvider,
    OrganizationPreset, PlanRequest, PlannerOptions, PromptItem, ProviderConfig, ProviderKind,
    RawAiOp, RawAiPlan,
};
pub use redact::redact_for_cloud;
pub use scanner::{
    ScanConfig, ScanDepth, ScanSnapshot, ScannedItem, TokenEstimate, estimate_tokens,
    scan_for_organization,
};
