use std::path::PathBuf;
use thiserror::Error;

/// Errors returned by `proofdiff-git`.
#[derive(Debug, Error)]
pub enum GitError {
    #[error("git command failed ({args}): {stderr}")]
    CommandFailed { args: String, stderr: String },

    #[error("path '{0}' is not inside a git repository")]
    NotAGitRepo(PathBuf),

    #[error("invalid git reference '{0}'")]
    InvalidRef(String),

    #[error("refusing to read symlink target '{0}'")]
    SymlinkNotAllowed(PathBuf),

    #[error("failed to read file '{path}': {source}")]
    ReadFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("I/O error invoking git: {0}")]
    Io(#[from] std::io::Error),
}
