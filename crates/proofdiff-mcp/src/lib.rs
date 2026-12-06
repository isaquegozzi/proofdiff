//! MCP Server (JSON-RPC 2.0 stdio) and PR Proof Card renderer for ProofDiff.
//!
//! Exposes two deterministic agent-facing tools:
//! - `scan_diff_smells`: <100ms static AI Test Smell & Slop scanner over the current diff
//! - `mutate_diff`: diff-scoped high-signal mutation testing returning exact surviving mutants

pub mod proof_card;
pub mod server;

pub use proof_card::render_pr_proof_card;
pub use server::{handle_jsonrpc_message, serve_stdio};

use proofdiff_core::{DiffTarget, MutationRunReport, SmellScanReport};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Tool descriptor metadata published by `proofdiff mcp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub name: &'static str,
    pub description: &'static str,
}

/// Canonical list of MCP tools exposed by ProofDiff.
pub const MCP_TOOLS: &[ToolDescriptor] = &[
    ToolDescriptor {
        name: "scan_diff_smells",
        description: "Deterministically scan changed files in a git diff (<100ms) for AI test smells and slop: assertionless tests, tautological assertions, self-mocking modules under test, silent catch blocks, removed assertions, and unvalidated routes.",
    },
    ToolDescriptor {
        name: "mutate_diff",
        description: "Run deterministic diff-scoped mutation testing (15-30 surgical high-signal mutants in isolated shadow workspaces) and return exact surviving mutants with file, line, operator diff, and rationale so coding agents can strengthen tests before opening a PR.",
    },
];

/// Input schema for the `scan_diff_smells` MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanDiffSmellsRequest {
    pub repo_path: Option<PathBuf>,
    pub target: DiffTarget,
}

/// Input schema for the `mutate_diff` MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutateDiffRequest {
    pub repo_path: Option<PathBuf>,
    pub target: DiffTarget,
    /// Cap on selected mutants (default 24, recommended 15..=30).
    pub max_mutants: Option<usize>,
    /// Optional Issue/Spec acceptance criteria reference included in the report.
    pub spec_ref: Option<String>,
}

/// Backend contract supplied by `proofdiff-cli` when launching `proofdiff mcp`.
pub trait McpBackend: Send + Sync {
    fn scan_diff_smells(&self, req: ScanDiffSmellsRequest) -> Result<SmellScanReport, String>;
    fn mutate_diff(&self, req: MutateDiffRequest) -> Result<MutationRunReport, String>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exposes_frozen_mcp_tool_names() {
        let names: Vec<&str> = MCP_TOOLS.iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["scan_diff_smells", "mutate_diff"]);
    }
}
