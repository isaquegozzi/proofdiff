use crate::diff::DiffTarget;
use crate::error::CoreError;
use crate::mutator::Mutant;
use crate::select::MutationPlan;
use crate::traits::{MutantStatus, SmellFinding};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

/// Explicit engineering honesty disclosure included in all ProofDiff reports (Anti-Misguidance Effect).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportDisclosure {
    pub title: String,
    pub statement: String,
}

impl Default for ReportDisclosure {
    fn default() -> Self {
        Self {
            title: "Scope of Mutation Score".into(),
            statement: "Diff Mutation Score measures the regression-detection strength of your test suite against the code as written — it does NOT prove that the implementation satisfies product requirements or specifications. Verify behavioral intent against the Issue/Spec criteria separately.".into(),
        }
    }
}

/// Optional checklist item linking an Issue/PR specification requirement to test evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecCriterion {
    pub requirement: String,
    pub verified: bool,
    pub evidence: Option<String>,
}

/// Optional Issue/Spec verification section carried in JSON and PR Proof Card outputs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecCheckSection {
    pub spec_ref: Option<String>,
    pub criteria: Vec<SpecCriterion>,
}

/// Per-mutant execution outcome returned by the M2 engine, MCP server, and GitHub Action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutantExecutionResult {
    pub mutant: Mutant,
    pub status: MutantStatus,
    pub duration_ms: u64,
    pub tests_run: Vec<PathBuf>,
    pub detail: String,
}

/// High-level change impact summary displayed on the PR Proof Card.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlastRadius {
    pub changed_source_files: usize,
    pub affected_test_files: usize,
    pub affected_tests: Vec<PathBuf>,
    pub p0_guard_mutants: usize,
    pub surviving_p0_mutants: usize,
}

/// Complete report returned by `proofdiff scan` and MCP `scan_diff_smells`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmellScanReport {
    pub target: DiffTarget,
    pub elapsed_ms: u64,
    pub files_scanned: usize,
    pub findings: Vec<SmellFinding>,
}

/// Complete report returned by `proofdiff run` and MCP `mutate_diff`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MutationRunReport {
    pub target: DiffTarget,
    pub runners_used: Vec<String>,
    pub baseline_ms: u64,
    pub timeout_ms: u64,
    pub elapsed_ms: u64,
    /// `(killed + timeout) / (killed + survived + timeout) * 100.0`, or `None` if 0 scored mutants.
    pub diff_mutation_score_pct: Option<f64>,
    pub killed: usize,
    pub survived: usize,
    pub timeout: usize,
    pub compile_error: usize,
    pub no_coverage: usize,
    pub plan: MutationPlan,
    pub results: Vec<MutantExecutionResult>,
    pub smells: Vec<SmellFinding>,
    pub blast_radius: BlastRadius,
    pub disclosure: ReportDisclosure,
    pub spec_check: SpecCheckSection,
}

/// Frozen workspace isolation policy verified empirically in M0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolationPolicy {
    /// Maximum parallel worker shadow directories (`min(4, nproc, n_mutants)`).
    pub max_workers: usize,
    /// Prefer `/tmp` tmpfs shadow pools; fall back to CoW reflink if source exceeds threshold.
    pub tmpfs_max_source_bytes: u64,
    /// Minimum per-mutant timeout floor in milliseconds (`max(floor, 3 * baseline_ms)`).
    pub min_timeout_ms: u64,
    /// Grace period in milliseconds between `SIGTERM` and `SIGKILL` to the child process group.
    pub kill_grace_ms: u64,
}

impl Default for IsolationPolicy {
    fn default() -> Self {
        Self {
            max_workers: 4,
            tmpfs_max_source_bytes: 100 * 1024 * 1024,
            min_timeout_ms: 5_000,
            kill_grace_ms: 300,
        }
    }
}

/// Structural zero-write safety check: guarantees that `target` resolves strictly inside
/// `shadow_root` (rejecting relative paths, `shadow_root` itself, `..` traversal, and any
/// symlink — broken, chained, intermediate, or final — inside `shadow_root`).
pub fn assert_within_shadow(shadow_root: &Path, target: &Path) -> Result<PathBuf, CoreError> {
    let canonical_root = shadow_root.canonicalize()?;

    // Require absolute target paths so containment never depends on process CWD.
    if !target.is_absolute() {
        return Err(CoreError::IsolationViolation {
            shadow_root: canonical_root,
            target: target.to_path_buf(),
        });
    }

    // Reconstruct normalized path without trailing slashes or `.` segments.
    // Any `..` (`Component::ParentDir`) is preserved here and rejected by the strict
    // `Component::Normal` walk below.
    let target_norm = normalize_lexical(target);
    let shadow_norm = normalize_lexical(shadow_root);

    let rel = if let Ok(r) = target_norm.strip_prefix(&canonical_root) {
        r.to_path_buf()
    } else if let Ok(r) = target_norm.strip_prefix(&shadow_norm) {
        r.to_path_buf()
    } else {
        return Err(CoreError::IsolationViolation {
            shadow_root: canonical_root,
            target: target.to_path_buf(),
        });
    };

    // Must be strictly *inside* `shadow_root` (never `shadow_root` itself or `shadow_root/.`).
    if rel.as_os_str().is_empty() {
        return Err(CoreError::IsolationViolation {
            shadow_root: canonical_root,
            target: target.to_path_buf(),
        });
    }

    // Walk every component inside `canonical_root`, forbidding any symlink along the write path
    // (blocks broken symlinks, intermediate symlink directories, trailing-slash bypasses, and chains).
    let mut cur = canonical_root.clone();
    let mut missing_ancestor = false;
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return Err(CoreError::IsolationViolation {
                shadow_root: canonical_root,
                target: target.to_path_buf(),
            });
        };
        cur.push(seg);
        if !missing_ancestor {
            match std::fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(CoreError::IsolationViolation {
                            shadow_root: canonical_root,
                            target: target.to_path_buf(),
                        });
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    missing_ancestor = true;
                }
                Err(e) => return Err(CoreError::Io(e)),
            }
        }
    }

    if !cur.starts_with(&canonical_root) || cur == canonical_root {
        return Err(CoreError::IsolationViolation {
            shadow_root: canonical_root,
            target: target.to_path_buf(),
        });
    }

    Ok(cur)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        if !matches!(comp, Component::CurDir) {
            out.push(comp.as_os_str());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn assert_within_shadow_blocks_escape_and_parent_traversal() {
        let base =
            std::env::temp_dir().join(format!("proofdiff-core-iso-test-{}", std::process::id()));
        let shadow = base.join("shadow");
        let outside = base.join("outside");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(shadow.join("src")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let inside_file = shadow.join("src/a.ts");
        fs::write(&inside_file, b"export const x = 1;").unwrap();

        assert!(assert_within_shadow(&shadow, &inside_file).is_ok());
        assert!(assert_within_shadow(&shadow, &shadow.join("src/new.ts")).is_ok());
        assert!(assert_within_shadow(&shadow, &shadow.join("src/deep/new.ts")).is_ok());
        assert!(assert_within_shadow(&shadow, &shadow).is_err());
        assert!(assert_within_shadow(&shadow, &shadow.join(".")).is_err());
        assert!(assert_within_shadow(&shadow, Path::new("src/a.ts")).is_err());
        assert!(assert_within_shadow(&shadow, &shadow.join("src/../src/a.ts")).is_err());
        assert!(assert_within_shadow(&shadow, &shadow.join("../outside/x.ts")).is_err());
        assert!(assert_within_shadow(&shadow, &outside.join("x.ts")).is_err());
        assert!(assert_within_shadow(&shadow, &base.join("shadow2/x.ts")).is_err());

        #[cfg(unix)]
        {
            let escape_link = shadow.join("escape");
            std::os::unix::fs::symlink(&outside, &escape_link).unwrap();
            assert!(assert_within_shadow(&shadow, &escape_link.join("secret.ts")).is_err());

            let broken_link = shadow.join("src/broken.ts");
            std::os::unix::fs::symlink(outside.join("does_not_exist.ts"), &broken_link).unwrap();
            assert!(assert_within_shadow(&shadow, &broken_link).is_err());
            let trailing_slash = PathBuf::from(format!("{}/", broken_link.display()));
            assert!(assert_within_shadow(&shadow, &trailing_slash).is_err());

            let broken_dir = shadow.join("broken_dir");
            std::os::unix::fs::symlink(outside.join("missing_dir"), &broken_dir).unwrap();
            assert!(assert_within_shadow(&shadow, &broken_dir.join("evil.ts")).is_err());
            assert!(assert_within_shadow(&shadow, &broken_dir.join("a/b/evil.ts")).is_err());

            let l2 = shadow.join("l2");
            let l1 = shadow.join("l1");
            std::os::unix::fs::symlink(outside.join("missing_chain"), &l2).unwrap();
            std::os::unix::fs::symlink(&l2, &l1).unwrap();
            assert!(assert_within_shadow(&shadow, &l1.join("evil.ts")).is_err());
        }

        let _ = fs::remove_dir_all(&base);
    }
}
