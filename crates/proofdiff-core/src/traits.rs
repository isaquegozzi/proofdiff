use crate::diff::{ChangedByteSpan, ChangedHunk, LineIndex};
use crate::error::CoreError;
use crate::language::Language;
use crate::mutator::MutantCandidate;
use crate::shadow::ActivePgids;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Telemetry record when an anti-equivalent or anti-false-positive guard skips a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilteredSkip {
    pub file: PathBuf,
    pub line: usize,
    pub rule: String,
    pub snippet: String,
}

/// Output of `LanguageAdapter::generate_mutants` for a single file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AdapterGenerationResult {
    pub candidates: Vec<MutantCandidate>,
    pub filtered_skips: Vec<FilteredSkip>,
}

/// Borrowed context supplied to a `LanguageAdapter` for diff-scoped mutant generation.
pub struct FileMutationContext<'a> {
    pub path: &'a Path,
    pub language: Language,
    pub source: &'a [u8],
    pub line_index: &'a LineIndex,
    pub changed_spans: &'a [ChangedByteSpan],
}

/// Severity of an M1 deterministic test/diff smell finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SmellSeverity {
    Info,
    Warning,
    High,
}

/// Deterministic M1 AI Test Smell & Slop categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmellKind {
    AssertionlessTest,
    TautologicalAssertion,
    SelfMockingUnderTest,
    SilentCatchBlock,
    RemovedAssertionInRefactor,
    UnvalidatedRouteHandler,
}

impl SmellKind {
    pub const fn code(self) -> &'static str {
        match self {
            Self::AssertionlessTest => "ASSERTIONLESS_TEST",
            Self::TautologicalAssertion => "TAUTOLOGICAL_ASSERTION",
            Self::SelfMockingUnderTest => "SELF_MOCKING_UNDER_TEST",
            Self::SilentCatchBlock => "SILENT_CATCH_BLOCK",
            Self::RemovedAssertionInRefactor => "REMOVED_ASSERTION",
            Self::UnvalidatedRouteHandler => "UNVALIDATED_ROUTE",
        }
    }
}

/// A deterministic static finding emitted by the <100ms M1 scanner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmellFinding {
    pub file: PathBuf,
    pub line: usize,
    pub column: usize,
    pub kind: SmellKind,
    pub severity: SmellSeverity,
    pub message: String,
    pub snippet: String,
}

/// Borrowed context supplied to `LanguageAdapter::scan_smells` (M1).
pub struct FileSmellContext<'a> {
    pub path: &'a Path,
    pub language: Language,
    pub source: &'a [u8],
    pub line_index: &'a LineIndex,
    pub hunks: &'a [ChangedHunk],
    pub changed_spans: &'a [ChangedByteSpan],
}

/// Pluggable language adapter contract (TS/JS and Python in v0.1; Rust/Go in v0.2).
pub trait LanguageAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    fn supports(&self, language: Language) -> bool;
    fn generate_mutants(
        &self,
        ctx: &FileMutationContext<'_>,
    ) -> Result<AdapterGenerationResult, CoreError>;

    /// Deterministic static smell analysis on changed files (M1).
    fn scan_smells(&self, _ctx: &FileSmellContext<'_>) -> Result<Vec<SmellFinding>, CoreError> {
        Ok(Vec::new())
    }
}

/// Outcome of running targeted tests against a single mutant (M2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutantStatus {
    /// At least one test failed on the mutated code (good!).
    Killed,
    /// All targeted tests still passed despite the mutation (regression gap!).
    Survived,
    /// Test process exceeded the per-mutant timeout (e.g., infinite loop).
    Timeout,
    /// Stillborn / syntax or typecheck compilation error — excluded from score denominator.
    CompileError,
    /// No mapped test covered this file.
    NoCoverage,
}

/// Raw outcome of executing a test command inside an isolated shadow workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestRunOutcome {
    pub status: MutantStatus,
    pub duration_ms: u64,
    pub exit_code: Option<i32>,
    pub summary: String,
}

/// Context passed to `TestRunner::run_tests` for isolated shadow execution.
pub struct ShadowRunContext<'a> {
    /// Original user repository path (STRICTLY READ-ONLY — e.g. to invoke `.venv/bin/pytest`).
    pub orig_root: &'a Path,
    /// Ephemeral isolated worker shadow directory containing the mutated source file.
    pub shadow_root: &'a Path,
    /// Relative paths of targeted test files to execute.
    pub tests: &'a [PathBuf],
    /// Per-mutant execution timeout (`max(min_timeout_ms, 3 * baseline_ms)`).
    pub timeout: Duration,
    /// Grace period between `SIGTERM` and `SIGKILL` to the child process group.
    pub kill_grace_ms: u64,
    /// Shared active child PGID registry for immediate `Ctrl+C` / `SIGTERM` cleanup.
    pub active_pgids: &'a ActivePgids,
}

/// Pluggable test runner contract (Vitest, Jest, Pytest in M2; `cargo test`/`go test` in v0.2).
pub trait TestRunner: Send + Sync {
    fn name(&self) -> &'static str;
    fn supports(&self, language: Language) -> bool;
    fn detect(&self, repo_root: &Path) -> bool;
    fn map_affected_tests(
        &self,
        repo_root: &Path,
        changed_files: &[PathBuf],
    ) -> Result<Vec<PathBuf>, CoreError>;
    fn run_tests(&self, ctx: &ShadowRunContext<'_>) -> Result<TestRunOutcome, CoreError>;
}
