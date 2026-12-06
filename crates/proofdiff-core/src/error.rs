use std::path::PathBuf;
use thiserror::Error;

/// Errors returned by `proofdiff-core` operations.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("failed to parse source file '{path}': {reason}")]
    ParseError { path: PathBuf, reason: String },

    #[error("unsupported language for file '{0}'")]
    UnsupportedLanguage(PathBuf),

    #[error("invalid splice range {start}..{end} for buffer of length {len} in '{path}'")]
    InvalidSpliceRange {
        path: PathBuf,
        start: usize,
        end: usize,
        len: usize,
    },

    #[error(
        "splice mismatch in '{path}' at {start}..{end}: expected '{expected}', found '{actual}'"
    )]
    SpliceMismatch {
        path: PathBuf,
        start: usize,
        end: usize,
        expected: String,
        actual: String,
    },

    #[error("isolation violation: path '{target}' escapes shadow root '{shadow_root}'")]
    IsolationViolation {
        shadow_root: PathBuf,
        target: PathBuf,
    },

    #[error("baseline tests failed on unmutated code using runner '{runner}': {summary}")]
    BaselineTestsFailed { runner: String, summary: String },

    #[error("mutation run cancelled by signal")]
    Cancelled,

    #[error("runner '{runner}' error: {reason}")]
    RunnerError { runner: String, reason: String },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
