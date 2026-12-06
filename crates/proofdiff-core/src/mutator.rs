use crate::error::CoreError;
use crate::language::Language;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Priority tier governing deterministic mutant selection when capping to 15-30 mutants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PriorityTier {
    /// Highest signal: security/control-flow guards, equality/identity/membership flips.
    P0 = 300,
    /// High signal: boundary `<`/`<=`, boolean logic `&&`/`||`, negation, bool returns.
    P1 = 200,
    /// Targeted signal: nullish coalescing, optional chaining, `await` drop, return null, arithmetic.
    P2 = 100,
}

impl PriorityTier {
    pub const fn score(self) -> u16 {
        self as u16
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::P0 => "P0",
            Self::P1 => "P1",
            Self::P2 => "P2",
        }
    }
}

/// High-level semantic category of a mutator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutatorCategory {
    ControlFlow,
    Equality,
    Boundary,
    BooleanLogic,
    Negation,
    ReturnValue,
    AsyncNullish,
    Arithmetic,
}

/// Frozen v0.1 high-signal mutator catalog identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MutatorId {
    CfTrue,
    CfFalse,
    EqFlip,
    Boundary,
    LogicFlip,
    NegRemove,
    RetBool,
    NullishOr,
    OptChain,
    AwaitDrop,
    RetNull,
    ArithFlip,
}

impl MutatorId {
    pub const fn code(self) -> &'static str {
        match self {
            Self::CfTrue => "CF_TRUE",
            Self::CfFalse => "CF_FALSE",
            Self::EqFlip => "EQ_FLIP",
            Self::Boundary => "BOUNDARY",
            Self::LogicFlip => "LOGIC_FLIP",
            Self::NegRemove => "NEG_REMOVE",
            Self::RetBool => "RET_BOOL",
            Self::NullishOr => "NULLISH_OR",
            Self::OptChain => "OPT_CHAIN",
            Self::AwaitDrop => "AWAIT_DROP",
            Self::RetNull => "RET_NULL",
            Self::ArithFlip => "ARITH_FLIP",
        }
    }

    pub const fn default_tier(self) -> PriorityTier {
        match self {
            Self::CfTrue | Self::CfFalse | Self::EqFlip => PriorityTier::P0,
            Self::Boundary | Self::LogicFlip | Self::NegRemove | Self::RetBool => PriorityTier::P1,
            Self::NullishOr
            | Self::OptChain
            | Self::AwaitDrop
            | Self::RetNull
            | Self::ArithFlip => PriorityTier::P2,
        }
    }

    pub const fn category(self) -> MutatorCategory {
        match self {
            Self::CfTrue | Self::CfFalse => MutatorCategory::ControlFlow,
            Self::EqFlip => MutatorCategory::Equality,
            Self::Boundary => MutatorCategory::Boundary,
            Self::LogicFlip => MutatorCategory::BooleanLogic,
            Self::NegRemove => MutatorCategory::Negation,
            Self::RetBool | Self::RetNull => MutatorCategory::ReturnValue,
            Self::NullishOr | Self::OptChain | Self::AwaitDrop => MutatorCategory::AsyncNullish,
            Self::ArithFlip => MutatorCategory::Arithmetic,
        }
    }
}

/// An unranked mutant candidate emitted by a `LanguageAdapter` for a diff-touched AST node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutantCandidate {
    pub file: PathBuf,
    pub language: Language,
    pub hunk_id: usize,
    pub mutator: MutatorId,
    pub tier: PriorityTier,
    /// Deterministic bonus for early-exit guards (`+100`) or auth/security context (`+50`).
    pub guard_bonus: u16,
    pub edit_start: usize,
    pub edit_end: usize,
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub original: String,
    pub replacement: String,
    /// Concise explanation of what the mutant changes and why it matters.
    pub rationale: String,
    /// Optional byte span of enclosing `return_statement` used to drop subsumed `RET_NULL` candidates.
    pub enclosing_return: Option<(usize, usize)>,
}

/// A finalized, deterministically selected and numbered mutant ready for execution or reporting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mutant {
    /// Deterministic sequential ID (`M01`, `M02`, ...).
    pub id: String,
    /// Stable 8-char hex SHA-256 fingerprint across `(path, line, col, mutator, original, replacement)`.
    pub fingerprint: String,
    pub file: PathBuf,
    pub language: Language,
    pub hunk_id: usize,
    pub mutator: MutatorId,
    pub category: MutatorCategory,
    pub tier: PriorityTier,
    pub score: u16,
    pub edit_start: usize,
    pub edit_end: usize,
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub original: String,
    pub replacement: String,
    pub rationale: String,
}

/// Compute a deterministic 8-hex-character content fingerprint for a mutant.
pub fn compute_fingerprint(
    file: &Path,
    line: usize,
    column: usize,
    mutator: MutatorId,
    original: &str,
    replacement: &str,
) -> String {
    let mut hasher = Sha256::new();
    // Normalize path separators to `/` for cross-platform determinism.
    let norm_path = file.to_string_lossy().replace('\\', "/");
    hasher.update(norm_path.as_bytes());
    hasher.update(b"\0");
    hasher.update(line.to_string().as_bytes());
    hasher.update(b":");
    hasher.update(column.to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(mutator.code().as_bytes());
    hasher.update(b"\0");
    hasher.update(original.as_bytes());
    hasher.update(b"\0");
    hasher.update(replacement.as_bytes());
    let digest = hasher.finalize();
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

/// Apply a mutant's byte edit to an in-memory buffer without mutating the original slice.
///
/// Strictly verifies bounds and that `source[edit_start..edit_end]` matches `mutant.original`
/// so silent byte-offset drift is impossible.
pub fn apply_mutant_to_bytes(source: &[u8], mutant: &Mutant) -> Result<Vec<u8>, CoreError> {
    if mutant.edit_start > mutant.edit_end || mutant.edit_end > source.len() {
        return Err(CoreError::InvalidSpliceRange {
            path: mutant.file.clone(),
            start: mutant.edit_start,
            end: mutant.edit_end,
            len: source.len(),
        });
    }

    let current = &source[mutant.edit_start..mutant.edit_end];
    if current != mutant.original.as_bytes() {
        return Err(CoreError::SpliceMismatch {
            path: mutant.file.clone(),
            start: mutant.edit_start,
            end: mutant.edit_end,
            expected: mutant.original.clone(),
            actual: String::from_utf8_lossy(current).into_owned(),
        });
    }

    let replacement = mutant.replacement.as_bytes();
    let mut out = Vec::with_capacity(source.len() - current.len() + replacement.len());
    out.extend_from_slice(&source[..mutant.edit_start]);
    out.extend_from_slice(replacement);
    out.extend_from_slice(&source[mutant.edit_end..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mutant() -> Mutant {
        Mutant {
            id: "M01".into(),
            fingerprint: "deadbeef".into(),
            file: PathBuf::from("src/auth.ts"),
            language: Language::TypeScript,
            hunk_id: 0,
            mutator: MutatorId::Boundary,
            category: MutatorCategory::Boundary,
            tier: PriorityTier::P1,
            score: 200,
            edit_start: 10,
            edit_end: 12,
            line: 1,
            column: 11,
            end_line: 1,
            original: ">=".into(),
            replacement: ">".into(),
            rationale: "Flip boundary operator".into(),
        }
    }

    #[test]
    fn applies_valid_byte_splice_and_rejects_mismatch() {
        let src = b"if (score >= 100) {}";
        let m = sample_mutant();
        let mutated = apply_mutant_to_bytes(src, &m).unwrap();
        assert_eq!(mutated, b"if (score > 100) {}");

        let drifted = b"if (score <= 100) {}";
        let err = apply_mutant_to_bytes(drifted, &m).unwrap_err();
        assert!(matches!(err, CoreError::SpliceMismatch { .. }));
    }

    #[test]
    fn fingerprint_is_stable_and_8_hex_chars() {
        let fp1 = compute_fingerprint(
            Path::new("src/a.ts"),
            10,
            5,
            MutatorId::EqFlip,
            "===",
            "!==",
        );
        let fp2 = compute_fingerprint(
            Path::new("src/a.ts"),
            10,
            5,
            MutatorId::EqFlip,
            "===",
            "!==",
        );
        let fp3 = compute_fingerprint(
            Path::new("src/b.ts"),
            10,
            5,
            MutatorId::EqFlip,
            "===",
            "!==",
        );
        assert_eq!(fp1, fp2);
        assert_ne!(fp1, fp3);
        assert_eq!(fp1.len(), 8);
        assert!(fp1.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
