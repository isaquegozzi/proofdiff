//! Git diff invocation and lossless unified-diff hunk parsing for ProofDiff.

pub mod error;
pub mod parser;
pub mod runner;

pub use error::GitError;
pub use parser::parse_unified_diff;
pub use runner::{collect_diff, read_target_bytes, repo_root};
