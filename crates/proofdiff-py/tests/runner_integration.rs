//! Real integration tests for `PytestRunner`, `_proofdiff_iso` PEP 660 isolation plugin,
//! and the deterministic 2-hop Python import-graph test mapper.

use proofdiff_core::{
    ActivePgids, ChangedByteSpan, CoreError, DiffTarget, FileMutationContext, IsolationPolicy,
    Language, LanguageAdapter, LineIndex, Mutant, MutantStatus, MutationEngineConfig, MutationPlan,
    MutatorId, SelectionConfig, ShadowPool, ShadowRunContext, TestRunner, compute_fingerprint,
    run_mutation_plan, select_mutants,
};
use proofdiff_py::{PytestRunner, PythonAdapter};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

/// Recursively snapshot all files under `root` outside `.venv` to prove zero writes to `orig_root`.
fn snapshot_non_venv_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == ".venv" || name == "venv" {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let rel = path.strip_prefix(base).unwrap().to_path_buf();
            if meta.file_type().is_dir() {
                walk(base, &path, out);
            } else if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(rel, target.to_string_lossy().as_bytes().to_vec());
            } else if meta.file_type().is_file() {
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

/// Set up a real `.venv` with `pytest` installed inside `repo_root/.venv` using `uv`
/// (or falling back to system pytest only if `uv` is unavailable).
/// Returns `Some(site_packages_dir)` on success, or `None` only if neither `uv` nor `pytest` exists.
fn setup_real_pytest_venv(repo_root: &Path) -> Option<PathBuf> {
    let venv_dir = repo_root.join(".venv");

    let uv_ok = Command::new("uv")
        .arg("venv")
        .arg(&venv_dir)
        .output()
        .is_ok_and(|o| o.status.success());

    if uv_ok {
        let venv_python = venv_dir.join("bin/python");
        let pip_ok = Command::new("uv")
            .args(["pip", "install", "--python"])
            .arg(&venv_python)
            .arg("pytest")
            .output()
            .is_ok_and(|o| o.status.success());
        if pip_ok && let Some(sp) = find_site_packages(&venv_python) {
            return Some(sp);
        }
    }

    // Fallback: if system python3 already has pytest, create a venv with system-site-packages.
    let sys_has_pytest = Command::new("python3")
        .args(["-m", "pytest", "--version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if sys_has_pytest {
        let _ = fs::remove_dir_all(&venv_dir);
        let venv_ok = Command::new("python3")
            .args(["-m", "venv", "--system-site-packages"])
            .arg(&venv_dir)
            .output()
            .is_ok_and(|o| o.status.success());
        if venv_ok {
            let venv_python = venv_dir.join("bin/python");
            if let Some(sp) = find_site_packages(&venv_python) {
                return Some(sp);
            }
        }
    }

    None
}

fn find_site_packages(venv_python: &Path) -> Option<PathBuf> {
    let out = Command::new(venv_python)
        .args([
            "-c",
            "import sysconfig; print(sysconfig.get_paths()['purelib'])",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if path_str.is_empty() {
        return None;
    }
    let sp = PathBuf::from(path_str);
    sp.is_dir().then_some(sp)
}

fn make_manual_mutant(
    id: &str,
    file: &str,
    source: &str,
    needle: &str,
    replacement: &str,
    mutator: MutatorId,
) -> Mutant {
    let edit_start = source
        .find(needle)
        .unwrap_or_else(|| panic!("needle '{needle}' not found in {file}"));
    let edit_end = edit_start + needle.len();
    let idx = LineIndex::new(source.as_bytes());
    let (line, column) = idx.offset_to_line_col(source.as_bytes(), edit_start);
    let (end_line, _) = idx.offset_to_line_col(source.as_bytes(), edit_end.saturating_sub(1));
    let rel = PathBuf::from(file);
    Mutant {
        id: id.into(),
        fingerprint: compute_fingerprint(&rel, line, column, mutator, needle, replacement),
        file: rel,
        language: Language::Python,
        hunk_id: 0,
        mutator,
        category: mutator.category(),
        tier: mutator.default_tier(),
        score: mutator.default_tier().score(),
        edit_start,
        edit_end,
        line,
        column,
        end_line,
        original: needle.into(),
        replacement: replacement.into(),
        rationale: format!("test mutant {id}"),
    }
}

#[test]
fn detect_recognizes_pytest_markers_and_ignores_non_python_or_venv_dirs() {
    let runner = PytestRunner;
    assert_eq!(runner.name(), "pytest");
    assert!(runner.supports(Language::Python));
    assert!(!runner.supports(Language::TypeScript));

    // Empty dir -> false
    let empty = TempDir::new().unwrap();
    assert!(!runner.detect(empty.path()));

    // JS/TS-only repo + fake tests hidden inside skipped dirs -> false
    let non_py = TempDir::new().unwrap();
    write_file(non_py.path(), "package.json", r#"{"name": "app"}"#);
    write_file(non_py.path(), "src/app.ts", "export const x = 1;\n");
    write_file(
        non_py.path(),
        ".venv/lib/test_fake.py",
        "def test_x(): pass\n",
    );
    write_file(non_py.path(), "build/test_build.py", "def test_x(): pass\n");
    write_file(
        non_py.path(),
        "__pycache__/test_c.py",
        "def test_x(): pass\n",
    );
    assert!(!runner.detect(non_py.path()));

    // Root markers
    for marker in [
        "pytest.ini",
        "pyproject.toml",
        "setup.cfg",
        "setup.py",
        "conftest.py",
    ] {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), marker, "");
        assert!(
            runner.detect(dir.path()),
            "expected detect() == true for marker {marker}"
        );
    }

    // Nested conftest.py / test_*.py / *_test.py without config files
    for test_rel in [
        "tests/conftest.py",
        "tests/test_billing.py",
        "pkg/billing_test.py",
    ] {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), test_rel, "");
        assert!(
            runner.detect(dir.path()),
            "expected detect() == true for {test_rel}"
        );
    }
}

#[test]
fn map_affected_tests_handles_src_flat_two_hop_relative_naming_and_anti_false_positives() {
    let runner = PytestRunner;

    // 1. `src/` layout with direct, short-name, 2-hop transitive (relative & nested), naming fallback,
    //    conftest exclusion, and unrelated-test exclusion.
    let src_repo = TempDir::new().unwrap();
    let r = src_repo.path();
    write_file(r, "src/billing/__init__.py", "");
    write_file(r, "src/billing/pricing.py", "def calc(x): return x\n");
    write_file(r, "src/billing/other.py", "def noop(): return 0\n");
    write_file(r, "src/auth/login.py", "def check(): return True\n");
    write_file(r, "tests/conftest.py", "from billing.pricing import calc\n");
    write_file(
        r,
        "tests/helpers.py",
        "from billing.pricing import calc\ndef make_invoice(v): return calc(v)\n",
    );
    write_file(
        r,
        "tests/test_pricing_direct.py",
        "from billing.pricing import calc\ndef test_a(): assert calc(1) == 1\n",
    );
    write_file(
        r,
        "tests/test_pricing_short.py",
        "import pricing\ndef test_b(): assert pricing.calc(1) == 1\n",
    );
    write_file(
        r,
        "tests/test_checkout_transitive.py",
        "from .helpers import make_invoice\ndef test_c(): assert make_invoice(2) == 2\n",
    );
    write_file(
        r,
        "tests/unit/test_nested_transitive.py",
        "from ..helpers import make_invoice\ndef test_d(): assert make_invoice(3) == 3\n",
    );
    write_file(
        r,
        "tests/test_pricing.py",
        "def test_naming_prefix(): assert True\n",
    );
    write_file(
        r,
        "tests/pricing_test.py",
        "def test_naming_suffix(): assert True\n",
    );
    // Unrelated tests that MUST NOT be selected:
    write_file(
        r,
        "tests/test_auth.py",
        "from auth.login import check\ndef test_auth(): assert check()\n",
    );
    write_file(
        r,
        "tests/test_other_sibling.py",
        "from billing.other import noop\ndef test_other(): assert noop() == 0\n",
    );
    // Ignored dir trap:
    write_file(
        r,
        ".venv/lib/test_pricing.py",
        "from billing.pricing import calc\n",
    );

    let mapped = runner
        .map_affected_tests(r, &[PathBuf::from("src/billing/pricing.py")])
        .unwrap();

    assert_eq!(
        mapped,
        vec![
            PathBuf::from("tests/pricing_test.py"),
            PathBuf::from("tests/test_checkout_transitive.py"),
            PathBuf::from("tests/test_pricing.py"),
            PathBuf::from("tests/test_pricing_direct.py"),
            PathBuf::from("tests/test_pricing_short.py"),
            PathBuf::from("tests/unit/test_nested_transitive.py"),
        ]
    );
    assert!(!mapped.contains(&PathBuf::from("tests/conftest.py")));
    assert!(!mapped.contains(&PathBuf::from("tests/test_auth.py")));
    assert!(!mapped.contains(&PathBuf::from("tests/test_other_sibling.py")));

    // 2. Flat layout + barrel `__init__.py` anti-false-positive verification.
    let flat_repo = TempDir::new().unwrap();
    let f = flat_repo.path();
    write_file(f, "acme/__init__.py", "from .tax import compute_tax\n");
    write_file(f, "acme/tax.py", "def compute_tax(x): return x * 0.1\n");
    write_file(f, "acme/shipping.py", "def ship(): return 'ok'\n");
    write_file(
        f,
        "tests/test_barrel_user.py",
        "from acme import compute_tax\ndef test_t(): assert compute_tax(10) == 1.0\n",
    );
    write_file(
        f,
        "tests/test_shipping.py",
        "from acme.shipping import ship\ndef test_s(): assert ship() == 'ok'\n",
    );

    // Changing `acme/tax.py` maps `test_barrel_user.py` via 2-hop through `acme/__init__.py`,
    // while EXCLUDING `test_shipping.py` (which only imports sibling `acme.shipping`).
    let tax_mapped = runner
        .map_affected_tests(f, &[PathBuf::from("acme/tax.py")])
        .unwrap();
    assert_eq!(tax_mapped, vec![PathBuf::from("tests/test_barrel_user.py")]);

    // Changing `acme/__init__.py` itself maps BOTH tests because importing `acme.shipping` executes `acme/__init__.py`.
    let init_mapped = runner
        .map_affected_tests(f, &[PathBuf::from("acme/__init__.py")])
        .unwrap();
    assert_eq!(
        init_mapped,
        vec![
            PathBuf::from("tests/test_barrel_user.py"),
            PathBuf::from("tests/test_shipping.py"),
        ]
    );

    // 3. Deterministic order independence.
    let order_a = runner
        .map_affected_tests(
            f,
            &[
                PathBuf::from("acme/tax.py"),
                PathBuf::from("acme/shipping.py"),
            ],
        )
        .unwrap();
    let order_b = runner
        .map_affected_tests(
            f,
            &[
                PathBuf::from("acme/shipping.py"),
                PathBuf::from("acme/tax.py"),
            ],
        )
        .unwrap();
    assert_eq!(order_a, order_b);
}

#[test]
fn real_pytest_defeats_pep660_meta_path_finder_pth_and_editable_build_escape_traps() {
    let repo = TempDir::new().unwrap();
    let orig = repo.path().canonicalize().unwrap();

    // Hostile `addopts` verifies `-o addopts=` neutralizes incompatible repo pytest options.
    write_file(
        &orig,
        "pyproject.toml",
        r#"[tool.pytest.ini_options]
addopts = "--nonexistent-flag-must-be-cleared"
"#,
    );

    let pricing_src = "\
import third_party_dep


def calculate_total(subtotal: int, threshold: int) -> int:
    if subtotal >= threshold:
        return subtotal - third_party_dep.DISCOUNT
    return subtotal
";
    write_file(&orig, "src/acme/__init__.py", "");
    write_file(&orig, "src/acme/pricing.py", pricing_src);
    write_file(
        &orig,
        "tests/test_pricing.py",
        "\
import sys
from acme.pricing import calculate_total


def test_threshold_boundary_and_std_finders_preserved():
    finder_names = {
        f.__name__ if isinstance(f, type) else type(f).__name__
        for f in sys.meta_path
    }
    assert 'BuiltinImporter' in finder_names
    assert 'FrozenImporter' in finder_names
    assert 'PathFinder' in finder_names
    assert '_EditableClassFinder' not in finder_names
    assert '_EditableInstanceFinder' not in finder_names
    assert calculate_total(100, 100) == 90
    assert calculate_total(99, 100) == 99
",
    );

    let Some(site_packages) = setup_real_pytest_venv(&orig) else {
        eprintln!("SKIPPING real pytest PEP 660 test: neither uv nor pytest available");
        return;
    };

    // Install a third-party package inside `.venv` site-packages to prove site-packages stays intact!
    fs::write(site_packages.join("third_party_dep.py"), "DISCOUNT = 10\n").unwrap();

    // Create Setuptools-strict `<orig>/build/__editable__.acme-0.1.0-py3-none-any/acme/pricing.py` symlink tree.
    let editable_build_dir = orig.join("build/__editable__.acme-0.1.0-py3-none-any");
    fs::create_dir_all(editable_build_dir.join("acme")).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            orig.join("src/acme/__init__.py"),
            editable_build_dir.join("acme/__init__.py"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            orig.join("src/acme/pricing.py"),
            editable_build_dir.join("acme/pricing.py"),
        )
        .unwrap();
    }

    // Install BOTH a Setuptools-style class-based PEP 660 MetaPathFinder (with module-global MAPPING)
    // AND an instance-based MetaPathFinder pointing to `<orig>/src`, inserted at `sys.meta_path[0]`
    // so they take priority over standard `PathFinder` unless `_proofdiff_iso` strips them!
    let orig_src_str = orig.join("src").to_string_lossy().replace('\\', "\\\\");
    let orig_pkg_str = orig
        .join("src/acme")
        .to_string_lossy()
        .replace('\\', "\\\\");
    let finder_module_py = format!(
        r#"import importlib.abc
import importlib.util
import os
import sys

MAPPING = {{"acme": "{orig_pkg_str}"}}


class _EditableClassFinder(importlib.abc.MetaPathFinder):
    @classmethod
    def find_spec(cls, fullname, path=None, target=None):
        top = fullname.split(".")[0]
        if top not in MAPPING:
            return None
        parts = fullname.split(".")
        base = os.path.join(MAPPING[top], *parts[1:])
        if os.path.isdir(base):
            init_py = os.path.join(base, "__init__.py")
            if os.path.isfile(init_py):
                return importlib.util.spec_from_file_location(
                    fullname, init_py, submodule_search_locations=[base]
                )
        mod_py = base + ".py"
        if os.path.isfile(mod_py):
            return importlib.util.spec_from_file_location(fullname, mod_py)
        return None


class _EditableInstanceFinder(importlib.abc.MetaPathFinder):
    def __init__(self, src_root):
        self.src_root = src_root

    def find_spec(self, fullname, path=None, target=None):
        return _EditableClassFinder.find_spec(fullname, path, target)


def install():
    sys.meta_path.insert(0, _EditableClassFinder)
    sys.meta_path.insert(0, _EditableInstanceFinder("{orig_src_str}"))
"#
    );
    fs::write(
        site_packages.join("__editable___acme_0_1_0_finder.py"),
        finder_module_py,
    )
    .unwrap();

    // Install `.pth` that injects `<orig>/src`, `<orig>/build/__editable__*`, installs the PEP 660
    // finders, AND eagerly pre-imports `acme.pricing` into `sys.modules` during interpreter startup!
    let pth_content = format!(
        "{}\n{}\nimport __editable___acme_0_1_0_finder; __editable___acme_0_1_0_finder.install(); import acme.pricing\n",
        orig.join("src").display(),
        editable_build_dir.display(),
    );
    fs::write(
        site_packages.join("__editable__.acme-0.1.0.pth"),
        pth_content,
    )
    .unwrap();

    // Sanity-check: prove the PEP 660 trap is genuinely active WITHOUT `_proofdiff_iso`!
    let trap_check = Command::new(orig.join(".venv/bin/python"))
        .args(["-c", "import acme.pricing; print(acme.pricing.__file__)"])
        .output()
        .unwrap();
    assert!(trap_check.status.success());
    let loaded_file = String::from_utf8_lossy(&trap_check.stdout)
        .trim()
        .to_string();
    assert!(
        loaded_file.starts_with(&orig.to_string_lossy().to_string()),
        "sanity check failed: expected editable trap to load from orig_root, got {loaded_file}"
    );

    // Snapshot `orig` before running mutation engine.
    let before_snapshot = snapshot_non_venv_tree(&orig);

    // Generate real Python AST mutants on `src/acme/pricing.py`.
    let rel_file = PathBuf::from("src/acme/pricing.py");
    let line_index = LineIndex::new(pricing_src.as_bytes());
    let changed_spans = vec![ChangedByteSpan {
        hunk_id: 0,
        start: 0,
        end: pricing_src.len(),
    }];
    let generated = PythonAdapter
        .generate_mutants(&FileMutationContext {
            path: &rel_file,
            language: Language::Python,
            source: pricing_src.as_bytes(),
            line_index: &line_index,
            changed_spans: &changed_spans,
        })
        .unwrap();
    let plan = select_mutants(
        generated.candidates,
        &SelectionConfig::default(),
        Vec::new(),
        generated.filtered_skips,
    );
    assert!(
        !plan.selected.is_empty(),
        "expected PythonAdapter to emit mutants for src/acme/pricing.py"
    );

    let mut overlays = BTreeMap::new();
    overlays.insert(rel_file.clone(), pricing_src.as_bytes().to_vec());

    let runner = PytestRunner;
    let config = MutationEngineConfig {
        isolation: IsolationPolicy {
            max_workers: 2,
            min_timeout_ms: 5_000,
            kill_grace_ms: 250,
            ..IsolationPolicy::default()
        },
        ..MutationEngineConfig::default()
    };

    let report = run_mutation_plan(
        &orig,
        &DiffTarget::WorkingTree,
        plan,
        &overlays,
        &[&runner],
        &config,
    )
    .unwrap();

    assert_eq!(report.runners_used, vec!["pytest"]);
    assert!(
        report.killed >= 1,
        "expected mutants to be KILLED inside shadow despite PEP 660 MetaPathFinder; got report: {report:#?}"
    );
    assert_eq!(
        report.survived, 0,
        "zero false survivors allowed when tests assert exact boundary behavior; results: {:#?}",
        report.results
    );
    assert_eq!(report.diff_mutation_score_pct, Some(100.0));

    // Prove `<orig>` remained byte-for-byte untouched (zero writes, no __pycache__ or .pytest_cache).
    let after_snapshot = snapshot_non_venv_tree(&orig);
    assert_eq!(
        before_snapshot, after_snapshot,
        "orig_root must remain strictly read-only"
    );
    assert!(!orig.join(".proofdiff_plugin").exists());
    assert!(!orig.join(".pytest_cache").exists());
}

#[test]
fn real_pytest_e2e_matrix_killed_survived_timeout_compile_error_no_coverage_and_zero_writes() {
    let repo = TempDir::new().unwrap();
    let orig = repo.path().canonicalize().unwrap();

    let core_src = "\
def apply_discount(price: int) -> int:
    if price >= 100:
        return price - 10
    return price


def coverage_theater_flag(amount: int) -> bool:
    if amount >= 50:
        return True
    return False


def countdown(n: int) -> int:
    steps = 0
    while n > 0:
        n = n - 1
        steps += 1
    return steps
";
    let orphan_src = "\
def unused_helper(x: int) -> int:
    return x + 1
";
    let test_src = "\
from billing.core import apply_discount, countdown, coverage_theater_flag


def test_apply_discount_boundary():
    assert apply_discount(100) == 90
    assert apply_discount(99) == 99


def test_coverage_theater_only_checks_not_none():
    assert coverage_theater_flag(100) is not None
    assert coverage_theater_flag(10) is not None


def test_countdown():
    assert countdown(5) == 5
";

    write_file(&orig, "pyproject.toml", "[project]\nname = \"billing\"\n");
    write_file(&orig, "src/billing/__init__.py", "");
    write_file(&orig, "src/billing/core.py", core_src);
    write_file(&orig, "src/billing/orphan.py", orphan_src);
    write_file(&orig, "tests/test_core.py", test_src);

    let Some(_site_packages) = setup_real_pytest_venv(&orig) else {
        eprintln!("SKIPPING real pytest E2E matrix test: neither uv nor pytest available");
        return;
    };

    let before_snapshot = snapshot_non_venv_tree(&orig);

    let m_killed = make_manual_mutant(
        "M01",
        "src/billing/core.py",
        core_src,
        "price >= 100",
        "price > 100",
        MutatorId::Boundary,
    );
    let m_survived = make_manual_mutant(
        "M02",
        "src/billing/core.py",
        core_src,
        "amount >= 50",
        "amount > 50",
        MutatorId::Boundary,
    );
    let m_timeout = make_manual_mutant(
        "M03",
        "src/billing/core.py",
        core_src,
        "n - 1",
        "n + 1",
        MutatorId::ArithFlip,
    );
    let m_compile_error = make_manual_mutant(
        "M04",
        "src/billing/core.py",
        core_src,
        "if price >= 100:",
        "if price === 100:",
        MutatorId::EqFlip,
    );
    let m_no_coverage = make_manual_mutant(
        "M05",
        "src/billing/orphan.py",
        orphan_src,
        "x + 1",
        "x - 1",
        MutatorId::ArithFlip,
    );

    let plan = MutationPlan {
        selected: vec![
            m_killed,
            m_survived,
            m_timeout,
            m_compile_error,
            m_no_coverage,
        ],
        total_candidates: 5,
        subsumed_count: 0,
        filtered_equivalent: 0,
        dropped_by_cap: 0,
        skipped_files: Vec::new(),
        filtered_skips: Vec::new(),
    };

    let mut overlays = BTreeMap::new();
    overlays.insert(
        PathBuf::from("src/billing/core.py"),
        core_src.as_bytes().to_vec(),
    );
    overlays.insert(
        PathBuf::from("src/billing/orphan.py"),
        orphan_src.as_bytes().to_vec(),
    );

    let runner = PytestRunner;
    let config = MutationEngineConfig {
        isolation: IsolationPolicy {
            max_workers: 2,
            min_timeout_ms: 1_500,
            kill_grace_ms: 200,
            ..IsolationPolicy::default()
        },
        ..MutationEngineConfig::default()
    };

    let report = run_mutation_plan(
        &orig,
        &DiffTarget::WorkingTree,
        plan,
        &overlays,
        &[&runner],
        &config,
    )
    .unwrap();

    assert_eq!(report.runners_used, vec!["pytest"]);
    assert_eq!(report.killed, 1, "results: {:#?}", report.results);
    assert_eq!(report.survived, 1, "results: {:#?}", report.results);
    assert_eq!(report.timeout, 1, "results: {:#?}", report.results);
    assert_eq!(report.compile_error, 1, "results: {:#?}", report.results);
    assert_eq!(report.no_coverage, 1, "results: {:#?}", report.results);
    // Score = (killed + timeout) / (killed + survived + timeout) = (1 + 1) / 3 = 66.7%.
    // CompileError and NoCoverage MUST be excluded from denominator!
    assert_eq!(report.diff_mutation_score_pct, Some(66.7));

    assert_eq!(report.results[0].status, MutantStatus::Killed);
    assert!(!report.results[0].detail.is_empty());
    assert_eq!(report.results[1].status, MutantStatus::Survived);
    assert_eq!(report.results[2].status, MutantStatus::Timeout);
    assert_eq!(report.results[3].status, MutantStatus::CompileError);
    assert!(
        report.results[3].detail.contains("SyntaxError"),
        "expected SyntaxError detail, got: {}",
        report.results[3].detail
    );
    assert_eq!(report.results[4].status, MutantStatus::NoCoverage);

    // Verify ZERO writes to `orig_root`.
    let after_snapshot = snapshot_non_venv_tree(&orig);
    assert_eq!(before_snapshot, after_snapshot);
}

#[test]
fn run_tests_classifies_empty_test_list_and_exit_code_5_as_no_coverage() {
    let repo = TempDir::new().unwrap();
    let orig = repo.path().canonicalize().unwrap();
    write_file(
        &orig,
        "tests/test_empty.py",
        "# Valid python module with zero pytest test functions.\nX = 1\n",
    );

    let Some(_site_packages) = setup_real_pytest_venv(&orig) else {
        eprintln!("SKIPPING pytest exit-code-5 test: neither uv nor pytest available");
        return;
    };

    let pool = ShadowPool::create(&orig, &BTreeMap::new(), 1, &IsolationPolicy::default()).unwrap();
    let runner = PytestRunner;
    let pgids = ActivePgids::new();

    // 1. Empty test slice returns NoCoverage immediately without spawning pytest.
    let empty_outcome = runner
        .run_tests(&ShadowRunContext {
            orig_root: &orig,
            shadow_root: pool.workers()[0].path(),
            tests: &[],
            timeout: Duration::from_secs(5),
            kill_grace_ms: 200,
            active_pgids: &pgids,
        })
        .unwrap();
    assert_eq!(empty_outcome.status, MutantStatus::NoCoverage);

    // 2. Test file with 0 collected tests makes pytest exit with code 5 -> NoCoverage.
    let no_collect_outcome = runner
        .run_tests(&ShadowRunContext {
            orig_root: &orig,
            shadow_root: pool.workers()[0].path(),
            tests: &[PathBuf::from("tests/test_empty.py")],
            timeout: Duration::from_secs(10),
            kill_grace_ms: 200,
            active_pgids: &pgids,
        })
        .unwrap();
    assert_eq!(no_collect_outcome.status, MutantStatus::NoCoverage);
    assert_eq!(no_collect_outcome.exit_code, Some(5));

    // 3. Cancelled ActivePgids must return CoreError::Cancelled cleanly.
    pgids.cancel();
    let cancelled = runner.run_tests(&ShadowRunContext {
        orig_root: &orig,
        shadow_root: pool.workers()[0].path(),
        tests: &[PathBuf::from("tests/test_empty.py")],
        timeout: Duration::from_secs(5),
        kill_grace_ms: 200,
        active_pgids: &pgids,
    });
    assert!(matches!(cancelled, Err(CoreError::Cancelled)));
}

#[test]
fn redteam_pytest_blocks_leading_dash_option_injection_in_test_filenames() {
    let repo = TempDir::new().unwrap();
    let orig = repo.path().canonicalize().unwrap();
    write_file(&orig, "pyproject.toml", "[project]\nname = \"optinj\"\n");
    write_file(
        &orig,
        "--junitxml=injected_test.py",
        "def test_fails_when_actually_executed():\n    assert False\n",
    );

    let Some(_site_packages) = setup_real_pytest_venv(&orig) else {
        return;
    };

    let pool = ShadowPool::create(&orig, &BTreeMap::new(), 1, &IsolationPolicy::default()).unwrap();
    let pgids = ActivePgids::new();
    let outcome = PytestRunner
        .run_tests(&ShadowRunContext {
            orig_root: &orig,
            shadow_root: pool.workers()[0].path(),
            tests: &[PathBuf::from("--junitxml=injected_test.py")],
            timeout: Duration::from_secs(10),
            kill_grace_ms: 200,
            active_pgids: &pgids,
        })
        .unwrap();

    // If `--` + `./` was missing, pytest parsed `--junitxml=injected_test.py` as an option and exited 0!
    // With the fix, pytest executes the actual file and sees `assert False` -> Killed, and creates NO injected XML.
    assert_eq!(outcome.status, MutantStatus::Killed);
    assert!(!pool.workers()[0].path().join("injected_test.py").exists());
}
