//! Core domain model, diff-to-AST selection engine, mutator catalog,
//! isolated shadow-workspace pool, parallel mutation engine, and extension traits.

pub mod diff;
pub mod engine;
pub mod error;
pub mod language;
pub mod mutator;
pub mod report;
pub mod select;
pub mod shadow;
pub mod traits;

pub use diff::{
    ChangedByteSpan, ChangedFile, ChangedHunk, DiffTarget, FileStatus, LineIndex, LineSpan,
};
pub use engine::{MutationEngineConfig, run_mutation_plan};
pub use error::CoreError;
pub use language::Language;
pub use mutator::{
    Mutant, MutantCandidate, MutatorCategory, MutatorId, PriorityTier, apply_mutant_to_bytes,
    compute_fingerprint,
};
pub use report::{
    BlastRadius, IsolationPolicy, MutantExecutionResult, MutationRunReport, ReportDisclosure,
    SmellScanReport, SpecCheckSection, SpecCriterion, assert_within_shadow,
};
pub use select::{MutationPlan, SelectionConfig, SkippedFile, select_mutants};
pub use shadow::{
    ActivePgids, IsolatedExecResult, ShadowPool, WorkerShadowDir, is_stillborn_output,
    run_command_isolated, sweep_orphan_shadow_dirs,
};
pub use traits::{
    AdapterGenerationResult, FileMutationContext, FileSmellContext, FilteredSkip, LanguageAdapter,
    MutantStatus, ShadowRunContext, SmellFinding, SmellKind, SmellSeverity, TestRunOutcome,
    TestRunner,
};
