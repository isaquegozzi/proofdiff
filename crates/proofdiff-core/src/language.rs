use serde::{Deserialize, Serialize};
use std::path::Path;

/// Programming languages supported by ProofDiff adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Python,
}

impl Language {
    /// Detect language from file extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "ts" | "mts" | "cts" => Some(Self::TypeScript),
            "tsx" => Some(Self::Tsx),
            "js" | "mjs" | "cjs" => Some(Self::JavaScript),
            "jsx" => Some(Self::Jsx),
            "py" | "pyi" => Some(Self::Python),
            _ => None,
        }
    }

    /// Returns `true` if `path` is a TypeScript declaration file (`.d.ts`, `.d.mts`, `.d.cts`)
    /// or Python type stub (`.pyi`) that contains no executable runtime logic.
    pub fn is_type_stub(path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let lower = name.to_ascii_lowercase();
        lower.ends_with(".d.ts")
            || lower.ends_with(".d.mts")
            || lower.ends_with(".d.cts")
            || lower.ends_with(".pyi")
    }

    /// Deterministic heuristic classifying whether a file is a test file.
    ///
    /// Test files are skipped as *mutation* targets (we mutate production code and run tests),
    /// while the M1 AI Test Smell Scanner specifically targets them.
    pub fn is_test_file(path: &Path) -> bool {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();

        if file_name == "conftest.py" {
            return true;
        }

        // JS/TS patterns: *.test.*, *.spec.*
        if file_name.contains(".test.") || file_name.contains(".spec.") {
            return true;
        }

        // Python patterns: test_*.py, *_test.py
        if (file_name.starts_with("test_") || file_name.ends_with("_test.py"))
            && file_name.ends_with(".py")
        {
            return true;
        }

        // Directory segment checks: __tests__, tests, test, spec, __mocks__
        for component in path.components() {
            if let Some(seg) = component.as_os_str().to_str() {
                let lower = seg.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "__tests__" | "__mocks__" | "tests" | "test" | "spec" | "specs"
                ) {
                    return true;
                }
            }
        }

        false
    }

    /// Stable short display tag for CLI/JSON reports.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TypeScript => "ts",
            Self::Tsx => "tsx",
            Self::JavaScript => "js",
            Self::Jsx => "jsx",
            Self::Python => "py",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_languages_and_stubs() {
        assert_eq!(
            Language::from_path(Path::new("src/auth.ts")),
            Some(Language::TypeScript)
        );
        assert_eq!(
            Language::from_path(Path::new("src/Button.tsx")),
            Some(Language::Tsx)
        );
        assert_eq!(
            Language::from_path(Path::new("scripts/util.mjs")),
            Some(Language::JavaScript)
        );
        assert_eq!(
            Language::from_path(Path::new("app/billing.py")),
            Some(Language::Python)
        );
        assert_eq!(Language::from_path(Path::new("README.md")), None);
        assert!(Language::is_type_stub(Path::new("types/global.d.ts")));
        assert!(Language::is_type_stub(Path::new("pkg/mod.pyi")));
        assert!(!Language::is_type_stub(Path::new("src/mod.ts")));
    }

    #[test]
    fn classifies_test_files_deterministically() {
        assert!(Language::is_test_file(Path::new("src/auth.test.ts")));
        assert!(Language::is_test_file(Path::new("src/auth.spec.tsx")));
        assert!(Language::is_test_file(Path::new("src/__tests__/auth.ts")));
        assert!(Language::is_test_file(Path::new("tests/test_billing.py")));
        assert!(Language::is_test_file(Path::new("pkg/billing_test.py")));
        assert!(Language::is_test_file(Path::new("conftest.py")));

        assert!(!Language::is_test_file(Path::new("src/auth.ts")));
        assert!(!Language::is_test_file(Path::new("src/contest.py")));
        assert!(!Language::is_test_file(Path::new("src/attestation.ts")));
    }
}
