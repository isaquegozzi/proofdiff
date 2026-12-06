//! Pytest isolated shadow-workspace runner, `_proofdiff_iso` PEP 660 isolation plugin,
//! and deterministic 2-hop Python import-graph test mapper.

use proofdiff_core::{
    CoreError, Language, MutantStatus, ShadowRunContext, TestRunOutcome, TestRunner,
    assert_within_shadow, is_stillborn_output, run_command_isolated,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use tree_sitter::{Node, Parser};

const SKIPPED_DIRS: &[&str] = &[
    ".git",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    "build",
    "dist",
    "node_modules",
    "target",
    ".tox",
    ".mypy_cache",
    ".ruff_cache",
    ".eggs",
    ".hg",
];

const DETECT_ROOT_MARKERS: &[&str] = &[
    "pytest.ini",
    "pyproject.toml",
    "setup.cfg",
    "setup.py",
    "conftest.py",
];

/// Embedded pytest plugin written into `<shadow_root>/.proofdiff_plugin/_proofdiff_iso.py`.
///
/// Neutralizes `.pth` paths, Setuptools strict `build/__editable__*` symlink trees,
/// PEP 660 `MetaPathFinder` hooks, and pre-loaded `sys.modules` pointing at `orig_root`
/// while keeping virtual-environment `site-packages` and stdlib finders intact.
pub const PROOFDIFF_ISO_PLUGIN_PY: &str = r#""""ProofDiff shadow-workspace isolation plugin for pytest."""

from __future__ import annotations

import importlib
import os
import sys
import types

_PROTECTED_FINDER_MODULES = (
    "_frozen_importlib",
    "_frozen_importlib_external",
    "importlib._bootstrap",
    "importlib._bootstrap_external",
    "builtins",
    "_pytest",
    "pytest",
    "pluggy",
    "_distutils_hack",
    "_proofdiff_iso",
)

_PROTECTED_FINDER_NAMES = frozenset(
    {
        "BuiltinImporter",
        "FrozenImporter",
        "PathFinder",
        "WindowsRegistryFinder",
        "AssertionRewritingHook",
        "DistutilsMetaFinder",
    }
)


def _is_under(path: str, base: str) -> bool:
    if not path or not base:
        return False
    p = os.path.normcase(os.path.normpath(path))
    b = os.path.normcase(os.path.normpath(base))
    if p == b:
        return True
    prefix = b if b.endswith(os.sep) else b + os.sep
    return p.startswith(prefix)


def _collect_roots() -> tuple[tuple[str, ...], str, tuple[str, ...]]:
    raw_orig = os.environ.get("PROOFDIFF_ORIG_ROOT", "")
    raw_shadow = os.environ.get("PROOFDIFF_SHADOW_ROOT", "")
    if not raw_orig or not raw_shadow:
        return (), "", ()

    orig_real = os.path.realpath(raw_orig)
    orig_norm = os.path.normpath(os.path.abspath(raw_orig))
    orig_roots = tuple(dict.fromkeys((orig_real, orig_norm)))
    shadow_real = os.path.realpath(raw_shadow)

    venv_candidates = [
        os.path.join(orig_real, ".venv"),
        os.path.join(orig_real, "venv"),
        os.path.join(orig_norm, ".venv"),
        os.path.join(orig_norm, "venv"),
        sys.prefix,
        sys.exec_prefix,
        os.environ.get("VIRTUAL_ENV", ""),
    ]

    venv_list: list[str] = []
    for cand in venv_candidates:
        if not cand:
            continue
        for variant in (os.path.normpath(os.path.abspath(cand)), os.path.realpath(cand)):
            if not variant:
                continue
            # Never allow a prefix equal to or an ancestor of orig_root to shield orig_root.
            if any(_is_under(r, variant) for r in orig_roots):
                continue
            if variant not in venv_list:
                venv_list.append(variant)

    return orig_roots, shadow_real, tuple(venv_list)


def _is_orig_non_venv(
    candidate: str, orig_roots: tuple[str, ...], venv_dirs: tuple[str, ...]
) -> bool:
    if not candidate or "\x00" in candidate or len(candidate) > 4096:
        return False
    if not os.path.isabs(candidate):
        return False
    norm = os.path.normpath(candidate)
    real = os.path.realpath(candidate)
    for path in (norm, real):
        if any(_is_under(path, r) for r in orig_roots):
            if not any(_is_under(path, v) for v in venv_dirs):
                return True
    return False


def _is_editable_build_path(candidate: str, orig_roots: tuple[str, ...]) -> bool:
    if "__editable__" in candidate:
        return True
    norm = os.path.normpath(candidate)
    real = os.path.realpath(candidate)
    for r in orig_roots:
        build_dir = os.path.join(r, "build")
        if _is_under(norm, build_dir) or _is_under(real, build_dir):
            return True
    return False


def _isolate_sys_path(
    orig_roots: tuple[str, ...], shadow_real: str, venv_dirs: tuple[str, ...]
) -> None:
    new_path: list[str] = []
    seen: set[str] = set()

    def _append(entry: str) -> None:
        key = os.path.normcase(os.path.normpath(entry)) if entry else ""
        if key not in seen:
            seen.add(key)
            new_path.append(entry)

    shadow_src = os.path.join(shadow_real, "src")
    if os.path.isdir(shadow_src):
        _append(shadow_src)
    _append(shadow_real)

    for entry in list(sys.path):
        if entry == "":
            # CWD is shadow_root (already prepended); skip empty entry to avoid orig leaks.
            continue
        if _is_orig_non_venv(entry, orig_roots, venv_dirs):
            if _is_editable_build_path(entry, orig_roots):
                continue
            real_entry = os.path.realpath(entry)
            norm_entry = os.path.normpath(entry)
            rewritten = False
            for r in orig_roots:
                for p in (real_entry, norm_entry):
                    if _is_under(p, r):
                        rel = os.path.relpath(p, r)
                        if rel == ".":
                            _append(shadow_real)
                            rewritten = True
                            break
                        if not rel.startswith(".."):
                            mapped = os.path.normpath(os.path.join(shadow_real, rel))
                            if os.path.isdir(mapped):
                                _append(mapped)
                            rewritten = True
                            break
                if rewritten:
                    break
            continue
        _append(entry)

    sys.path[:] = new_path

    for cached_key in list(sys.path_importer_cache.keys()):
        if isinstance(cached_key, str) and _is_orig_non_venv(cached_key, orig_roots, venv_dirs):
            sys.path_importer_cache.pop(cached_key, None)


def _is_protected_finder(finder: object) -> bool:
    mod_name = getattr(finder, "__module__", "") or ""
    cls_name = finder.__name__ if isinstance(finder, type) else type(finder).__name__
    if cls_name in _PROTECTED_FINDER_NAMES:
        return True
    for prefix in _PROTECTED_FINDER_MODULES:
        if mod_name == prefix or mod_name.startswith(prefix + "."):
            return True
    return False


def _contains_orig_ref(
    value: object,
    orig_roots: tuple[str, ...],
    venv_dirs: tuple[str, ...],
    visited: set[int],
    depth: int = 0,
) -> bool:
    if depth > 4:
        return False
    if isinstance(value, str):
        return _is_orig_non_venv(value, orig_roots, venv_dirs)
    if isinstance(value, os.PathLike):
        try:
            fs_val = os.fspath(value)
        except Exception:
            return False
        return isinstance(fs_val, str) and _is_orig_non_venv(fs_val, orig_roots, venv_dirs)
    if value is os.environ or isinstance(value, types.ModuleType):
        return False

    obj_id = id(value)
    if obj_id in visited:
        return False

    if isinstance(value, dict):
        visited.add(obj_id)
        for k, v in list(value.items()):
            if _contains_orig_ref(k, orig_roots, venv_dirs, visited, depth + 1):
                return True
            if _contains_orig_ref(v, orig_roots, venv_dirs, visited, depth + 1):
                return True
        return False

    if isinstance(value, (list, tuple, set, frozenset)):
        visited.add(obj_id)
        for item in value:
            if _contains_orig_ref(item, orig_roots, venv_dirs, visited, depth + 1):
                return True
        return False

    if (
        depth < 3
        and not isinstance(
            value,
            (
                type,
                types.FunctionType,
                types.MethodType,
                types.BuiltinFunctionType,
            ),
        )
    ):
        obj_dict = getattr(value, "__dict__", None)
        if isinstance(obj_dict, dict):
            visited.add(obj_id)
            for k, v in list(obj_dict.items()):
                if k in ("__builtins__", "__spec__", "__loader__"):
                    continue
                if _contains_orig_ref(v, orig_roots, venv_dirs, visited, depth + 1):
                    return True

    return False


def _finder_targets_orig(
    finder: object, orig_roots: tuple[str, ...], venv_dirs: tuple[str, ...]
) -> bool:
    if _is_protected_finder(finder):
        return False

    visited: set[int] = set()

    def _scan_mapping(mapping: object) -> bool:
        if mapping is None:
            return False
        try:
            items = list(mapping.items())
        except Exception:
            return False
        for k, v in items:
            if k in ("__builtins__", "__spec__", "__loader__"):
                continue
            if _contains_orig_ref(v, orig_roots, venv_dirs, visited, 0):
                return True
        return False

    if _scan_mapping(getattr(finder, "__dict__", None)):
        return True

    if not isinstance(finder, type):
        slots = getattr(type(finder), "__slots__", ())
        if isinstance(slots, str):
            slots = (slots,)
        for slot in slots:
            try:
                slot_val = getattr(finder, slot)
            except Exception:
                continue
            if _contains_orig_ref(slot_val, orig_roots, venv_dirs, visited, 0):
                return True
        if _scan_mapping(getattr(type(finder), "__dict__", None)):
            return True

    find_spec = getattr(finder, "find_spec", None)
    closure = getattr(find_spec, "__closure__", None)
    if closure:
        for cell in closure:
            try:
                cell_val = cell.cell_contents
            except ValueError:
                continue
            if _contains_orig_ref(cell_val, orig_roots, venv_dirs, visited, 0):
                return True

    mod_name = getattr(finder, "__module__", None)
    if isinstance(mod_name, str) and mod_name:
        mod = sys.modules.get(mod_name)
        if mod is not None and _scan_mapping(getattr(mod, "__dict__", None)):
            return True

    return False


def _isolate_meta_path(orig_roots: tuple[str, ...], venv_dirs: tuple[str, ...]) -> None:
    sys.meta_path[:] = [
        finder
        for finder in sys.meta_path
        if not _finder_targets_orig(finder, orig_roots, venv_dirs)
    ]


def _purge_orig_modules(orig_roots: tuple[str, ...], venv_dirs: tuple[str, ...]) -> None:
    for name, mod in list(sys.modules.items()):
        if mod is None or name == "_proofdiff_iso":
            continue
        mod_file = getattr(mod, "__file__", None)
        if isinstance(mod_file, str) and _is_orig_non_venv(mod_file, orig_roots, venv_dirs):
            sys.modules.pop(name, None)
            continue
        if mod_file is None:
            mod_path = getattr(mod, "__path__", None)
            if mod_path is not None:
                try:
                    paths = list(mod_path)
                except Exception:
                    paths = []
                if any(
                    isinstance(p, str) and _is_orig_non_venv(p, orig_roots, venv_dirs)
                    for p in paths
                ):
                    sys.modules.pop(name, None)


def _apply_isolation() -> None:
    orig_roots, shadow_real, venv_dirs = _collect_roots()
    if not orig_roots or not shadow_real:
        return
    _isolate_sys_path(orig_roots, shadow_real, venv_dirs)
    _isolate_meta_path(orig_roots, venv_dirs)
    _purge_orig_modules(orig_roots, venv_dirs)
    importlib.invalidate_caches()


_apply_isolation()

try:
    import pytest as _pytest

    _hookimpl = _pytest.hookimpl(tryfirst=True)
except Exception:
    def _hookimpl(fn):
        return fn


@_hookimpl
def pytest_load_initial_conftests(early_config, parser, args) -> None:
    _apply_isolation()
"#;

/// Resolved Pytest executable and leading arguments (e.g., `["-m", "pytest"]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PytestInvocation {
    pub program: PathBuf,
    pub prefix_args: Vec<String>,
}

/// Resolve the best Pytest command for `orig_root` without ever copying `.venv` into shadow.
///
/// Priority order:
/// 1. `<orig_root>/.venv/bin/python -m pytest` (or `<orig_root>/.venv/bin/pytest`)
/// 2. `<orig_root>/venv/bin/python -m pytest` (or `<orig_root>/venv/bin/pytest`)
/// 3. `$VIRTUAL_ENV/bin/python -m pytest` (or `$VIRTUAL_ENV/bin/pytest`)
/// 4. `pytest` on `PATH`
/// 5. `python3` on `PATH` running `-m pytest`
pub fn resolve_pytest_program(orig_root: &Path) -> PytestInvocation {
    let virtual_env = std::env::var_os("VIRTUAL_ENV").map(PathBuf::from);
    let path_env = std::env::var_os("PATH");
    resolve_pytest_program_with_env(orig_root, virtual_env.as_deref(), path_env.as_deref())
}

fn resolve_pytest_program_with_env(
    orig_root: &Path,
    virtual_env: Option<&Path>,
    path_env: Option<&OsStr>,
) -> PytestInvocation {
    if let Some(inv) = venv_invocation(&orig_root.join(".venv")) {
        return inv;
    }
    if let Some(inv) = venv_invocation(&orig_root.join("venv")) {
        return inv;
    }
    if let Some(venv) = virtual_env
        && !venv.as_os_str().is_empty()
        && let Some(inv) = venv_invocation(venv)
    {
        return inv;
    }
    if let Some(pytest_bin) = find_in_path("pytest", path_env) {
        return PytestInvocation {
            program: pytest_bin,
            prefix_args: Vec::new(),
        };
    }
    if let Some(py3_bin) = find_in_path("python3", path_env) {
        return PytestInvocation {
            program: py3_bin,
            prefix_args: vec!["-m".into(), "pytest".into()],
        };
    }
    PytestInvocation {
        program: PathBuf::from("python3"),
        prefix_args: vec!["-m".into(), "pytest".into()],
    }
}

fn venv_invocation(venv_dir: &Path) -> Option<PytestInvocation> {
    #[cfg(windows)]
    let (bin_dir, py_names, pytest_name) = ("Scripts", ["python.exe", "python3.exe"], "pytest.exe");
    #[cfg(not(windows))]
    let (bin_dir, py_names, pytest_name) = ("bin", ["python", "python3"], "pytest");

    let bin = venv_dir.join(bin_dir);
    for py in py_names {
        let candidate = bin.join(py);
        // Preserve symlink path (do NOT canonicalize) so Python detects `pyvenv.cfg`.
        if candidate.is_file() {
            return Some(PytestInvocation {
                program: candidate,
                prefix_args: vec!["-m".into(), "pytest".into()],
            });
        }
    }
    let pytest_bin = bin.join(pytest_name);
    if pytest_bin.is_file() {
        return Some(PytestInvocation {
            program: pytest_bin,
            prefix_args: Vec::new(),
        });
    }
    None
}

fn find_in_path(binary: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_env?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe_candidate = dir.join(format!("{binary}.exe"));
            if is_executable_file(&exe_candidate) {
                return Some(exe_candidate);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Isolated Pytest runner for Python repositories.
#[derive(Debug, Default, Clone, Copy)]
pub struct PytestRunner;

impl TestRunner for PytestRunner {
    fn name(&self) -> &'static str {
        "pytest"
    }

    fn supports(&self, language: Language) -> bool {
        language == Language::Python
    }

    fn detect(&self, repo_root: &Path) -> bool {
        if !repo_root.is_dir() {
            return false;
        }
        for marker in DETECT_ROOT_MARKERS {
            if repo_root.join(marker).is_file() {
                return true;
            }
        }
        has_pytest_files_recursive(repo_root)
    }

    fn map_affected_tests(
        &self,
        repo_root: &Path,
        changed_files: &[PathBuf],
    ) -> Result<Vec<PathBuf>, CoreError> {
        map_python_affected_tests(repo_root, changed_files)
    }

    fn run_tests(&self, ctx: &ShadowRunContext<'_>) -> Result<TestRunOutcome, CoreError> {
        if ctx.tests.is_empty() {
            return Ok(TestRunOutcome {
                status: MutantStatus::NoCoverage,
                duration_ms: 0,
                exit_code: None,
                summary: "No affected tests to execute".into(),
            });
        }

        let canon_orig = ctx
            .orig_root
            .canonicalize()
            .unwrap_or_else(|_| ctx.orig_root.to_path_buf());
        let canon_shadow = ctx
            .shadow_root
            .canonicalize()
            .unwrap_or_else(|_| ctx.shadow_root.to_path_buf());

        // Write `_proofdiff_iso.py` strictly inside `<shadow_root>/.proofdiff_plugin/`.
        let plugin_dir =
            assert_within_shadow(&canon_shadow, &canon_shadow.join(".proofdiff_plugin"))?;
        let plugin_file =
            assert_within_shadow(&canon_shadow, &plugin_dir.join("_proofdiff_iso.py"))?;
        fs::create_dir_all(&plugin_dir)?;
        if fs::read(&plugin_file).ok().as_deref() != Some(PROOFDIFF_ISO_PLUGIN_PY.as_bytes()) {
            fs::write(&plugin_file, PROOFDIFF_ISO_PLUGIN_PY)?;
        }

        // Build PYTHONPATH=<plugin_dir>:<shadow>/src:<shadow>[:<existing_PYTHONPATH>]
        let mut pythonpath_entries = Vec::new();
        pythonpath_entries.push(plugin_dir);
        let shadow_src = canon_shadow.join("src");
        if shadow_src.is_dir() {
            pythonpath_entries.push(shadow_src);
        }
        pythonpath_entries.push(canon_shadow.clone());
        if let Some(existing) = std::env::var_os("PYTHONPATH") {
            for p in std::env::split_paths(&existing) {
                if !p.as_os_str().is_empty() {
                    pythonpath_entries.push(p);
                }
            }
        }
        let pythonpath =
            std::env::join_paths(&pythonpath_entries).map_err(|e| CoreError::RunnerError {
                runner: self.name().into(),
                reason: format!("failed to construct PYTHONPATH: {e}"),
            })?;

        let invocation = resolve_pytest_program(&canon_orig);
        let mut cmd = Command::new(&invocation.program);
        cmd.current_dir(&canon_shadow);
        for arg in &invocation.prefix_args {
            cmd.arg(arg);
        }
        cmd.args([
            "-q",
            "--no-header",
            "--tb=short",
            "-x",
            "-p",
            "_proofdiff_iso",
            "-p",
            "no:cacheprovider",
            "-o",
            "addopts=",
            "--",
        ]);
        for test in ctx.tests {
            cmd.arg(safe_pytest_path_arg(test));
        }

        cmd.env("PYTHONDONTWRITEBYTECODE", "1");
        cmd.env("PROOFDIFF_ORIG_ROOT", &canon_orig);
        cmd.env("PROOFDIFF_SHADOW_ROOT", &canon_shadow);
        cmd.env("PYTHONPATH", &pythonpath);

        let res = run_command_isolated(&mut cmd, ctx.timeout, ctx.kill_grace_ms, ctx.active_pgids)?;

        if res.cancelled {
            return Err(CoreError::Cancelled);
        }
        if res.timed_out {
            return Ok(TestRunOutcome {
                status: MutantStatus::Timeout,
                duration_ms: res.duration_ms,
                exit_code: res.exit_code,
                summary: extract_pytest_summary(&res.stdout, &res.stderr, MutantStatus::Timeout),
            });
        }

        match res.exit_code {
            Some(0) => Ok(TestRunOutcome {
                status: MutantStatus::Survived,
                duration_ms: res.duration_ms,
                exit_code: Some(0),
                summary: extract_pytest_summary(&res.stdout, &res.stderr, MutantStatus::Survived),
            }),
            Some(5) => Ok(TestRunOutcome {
                status: MutantStatus::NoCoverage,
                duration_ms: res.duration_ms,
                exit_code: Some(5),
                summary: extract_pytest_summary(&res.stdout, &res.stderr, MutantStatus::NoCoverage),
            }),
            other => {
                if res.stderr.contains("No module named pytest") {
                    return Err(CoreError::RunnerError {
                        runner: self.name().into(),
                        reason: "pytest is not installed in the resolved Python environment".into(),
                    });
                }
                let status = if is_stillborn_output(&res.stdout, &res.stderr) {
                    MutantStatus::CompileError
                } else {
                    MutantStatus::Killed
                };
                Ok(TestRunOutcome {
                    status,
                    duration_ms: res.duration_ms,
                    exit_code: other,
                    summary: extract_pytest_summary(&res.stdout, &res.stderr, status),
                })
            }
        }
    }
}

fn should_skip_dir_name(name: &str) -> bool {
    SKIPPED_DIRS.contains(&name) || name.ends_with(".egg-info")
}

fn is_python_test_file_name(name: &str) -> bool {
    name != "conftest.py"
        && name.ends_with(".py")
        && (name.starts_with("test_") || name.ends_with("_test.py"))
}

fn is_python_test_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_python_test_file_name)
}

const MAX_WALK_DEPTH: usize = 32;

fn safe_pytest_path_arg(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if raw.starts_with('-') {
        PathBuf::from(format!("./{raw}"))
    } else {
        path.to_path_buf()
    }
}

fn has_pytest_files_recursive(dir: &Path) -> bool {
    fn walk(dir: &Path, depth: usize) -> bool {
        if depth > MAX_WALK_DEPTH {
            return false;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        let mut subdirs = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                if !should_skip_dir_name(name_str) {
                    subdirs.push(path);
                }
            } else if meta.file_type().is_file()
                && (name_str == "conftest.py" || is_python_test_file_name(name_str))
            {
                return true;
            }
        }
        subdirs.sort();
        for sub in subdirs {
            if walk(&sub, depth + 1) {
                return true;
            }
        }
        false
    }
    walk(dir, 0)
}

fn collect_python_files(repo_root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    fn walk(base: &Path, dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > MAX_WALK_DEPTH {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut child_dirs = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                if !should_skip_dir_name(name_str) {
                    child_dirs.push(path);
                }
            } else if meta.file_type().is_file()
                && name_str.ends_with(".py")
                && let Ok(rel) = path.strip_prefix(base)
            {
                out.push(rel.to_path_buf());
            }
        }
        child_dirs.sort();
        for sub in child_dirs {
            walk(base, &sub, depth + 1, out);
        }
    }
    walk(repo_root, repo_root, 0, &mut files);
    files.sort();
    files
}

fn normalize_relative_path(repo_root: &Path, path: &Path) -> PathBuf {
    let stripped = if path.is_absolute() {
        if let Ok(rel) = path.strip_prefix(repo_root) {
            rel.to_path_buf()
        } else if let Ok(canon_root) = repo_root.canonicalize()
            && let Ok(rel) = path.strip_prefix(&canon_root)
        {
            rel.to_path_buf()
        } else {
            path.to_path_buf()
        }
    } else {
        path.to_path_buf()
    };

    let mut clean = PathBuf::new();
    for comp in stripped.components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::ParentDir => {
                clean.pop();
            }
            _ => {}
        }
    }
    clean
}

/// Derive canonical module identifiers for a relative Python path.
///
/// Examples:
/// - `src/pkg/mod.py` -> `{"src.pkg.mod", "pkg.mod", "mod"}`
/// - `pkg/mod.py` -> `{"pkg.mod", "mod"}`
/// - `src/pkg/__init__.py` -> `{"src.pkg", "pkg"}`
/// - `pkg/__init__.py` -> `{"pkg"}`
fn derive_canonical_modules(rel_path: &Path) -> BTreeSet<String> {
    let mut modules = BTreeSet::new();
    let parts: Vec<&str> = rel_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let Some((last, dirs)) = parts.split_last() else {
        return modules;
    };
    let Some(stem) = last.strip_suffix(".py") else {
        return modules;
    };

    if stem == "__init__" {
        if !dirs.is_empty() {
            modules.insert(dirs.join("."));
            if dirs.first() == Some(&"src") && dirs.len() >= 2 {
                modules.insert(dirs[1..].join("."));
            }
        }
        return modules;
    }

    let mut full_parts: Vec<&str> = dirs.to_vec();
    full_parts.push(stem);
    modules.insert(full_parts.join("."));

    if full_parts.first() == Some(&"src") && full_parts.len() >= 2 {
        modules.insert(full_parts[1..].join("."));
    }

    if stem != "__main__" {
        modules.insert(stem.to_string());
    }

    modules
}

/// Derive naming-convention stem for fallback matching (`billing.py` -> `"billing"`,
/// `pkg/__init__.py` -> `"pkg"`).
fn naming_convention_stem(rel_path: &Path) -> Option<String> {
    let parts: Vec<&str> = rel_path
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let (last, dirs) = parts.split_last()?;
    let stem = last.strip_suffix(".py")?;
    if stem == "__init__" {
        let pkg = dirs.last().copied()?;
        if pkg != "src" && !pkg.is_empty() {
            return Some(pkg.to_string());
        }
        return None;
    }
    if stem == "__main__" || stem.is_empty() {
        return None;
    }
    Some(stem.to_string())
}

#[derive(Debug, Default)]
struct ParsedImports {
    /// Direct module/symbol imports (used for 1-hop and 2-hop graph traversal).
    direct: BTreeSet<String>,
    /// Ancestor package prefixes (only match when a changed file itself is an `__init__.py`).
    ancestors: BTreeSet<String>,
}

fn push_with_ancestors(target: &mut ParsedImports, module_path: &str) {
    let trimmed = module_path.trim_matches('.');
    if trimmed.is_empty() {
        return;
    }
    target.direct.insert(trimmed.to_string());
    let mut prefix_end = trimmed.len();
    while let Some(dot_idx) = trimmed[..prefix_end].rfind('.') {
        let ancestor = &trimmed[..dot_idx];
        if !ancestor.is_empty() {
            target.ancestors.insert(ancestor.to_string());
        }
        prefix_end = dot_idx;
    }
}

fn compact_dotted(raw: &str) -> String {
    raw.chars().filter(|c| !c.is_whitespace()).collect()
}

fn importer_dir_prefixes(importer_rel: &Path) -> Vec<Vec<String>> {
    let mut dirs: Vec<String> = importer_rel
        .parent()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    Component::Normal(s) => s.to_str().map(String::from),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    let mut prefixes = Vec::with_capacity(2);
    prefixes.push(dirs.clone());
    if dirs.first().is_some_and(|s| s == "src") {
        dirs.remove(0);
        prefixes.push(dirs);
    }
    prefixes
}

fn extract_python_imports(
    parser: &mut Parser,
    importer_rel: &Path,
    source: &[u8],
) -> ParsedImports {
    let mut imports = ParsedImports::default();
    let Some(tree) = parser.parse(source, None) else {
        return imports;
    };

    let dir_prefixes = importer_dir_prefixes(importer_rel);
    walk_imports(tree.root_node(), source, &dir_prefixes, &mut imports);
    imports
}

fn node_text<'a>(node: Node<'_>, source: &'a [u8]) -> &'a str {
    std::str::from_utf8(&source[node.start_byte()..node.end_byte()]).unwrap_or("")
}

fn walk_imports(
    node: Node<'_>,
    source: &[u8],
    dir_prefixes: &[Vec<String>],
    out: &mut ParsedImports,
) {
    match node.kind() {
        "import_statement" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                match child.kind() {
                    "dotted_name" => {
                        let name = compact_dotted(node_text(child, source));
                        push_with_ancestors(out, &name);
                    }
                    "aliased_import" => {
                        if let Some(name_node) = child.child_by_field_name("name") {
                            let name = compact_dotted(node_text(name_node, source));
                            push_with_ancestors(out, &name);
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
        "import_from_statement" => {
            handle_import_from(node, source, dir_prefixes, out);
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_imports(child, source, dir_prefixes, out);
    }
}

fn handle_import_from(
    node: Node<'_>,
    source: &[u8],
    dir_prefixes: &[Vec<String>],
    out: &mut ParsedImports,
) {
    let Some(module_node) = node.child_by_field_name("module_name") else {
        return;
    };

    // Collect imported symbol names (e.g. `foo`, `bar` from `from pkg import foo, bar as b`).
    let mut imported_names: Vec<String> = Vec::new();
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if child.id() == module_node.id() {
            continue;
        }
        match child.kind() {
            "dotted_name" => {
                let s = compact_dotted(node_text(child, source));
                if !s.is_empty() {
                    imported_names.push(s);
                }
            }
            "aliased_import" => {
                if let Some(name_node) = child.child_by_field_name("name") {
                    let s = compact_dotted(node_text(name_node, source));
                    if !s.is_empty() {
                        imported_names.push(s);
                    }
                }
            }
            _ => {}
        }
    }

    match module_node.kind() {
        "dotted_name" => {
            let base = compact_dotted(node_text(module_node, source));
            if !base.is_empty() {
                push_with_ancestors(out, &base);
                for sym in &imported_names {
                    out.direct.insert(format!("{base}.{sym}"));
                }
            }
        }
        "relative_import" => {
            let mut dots = 0usize;
            let mut rel_mod: Option<String> = None;
            let mut r_cursor = module_node.walk();
            for child in module_node.named_children(&mut r_cursor) {
                match child.kind() {
                    "import_prefix" => {
                        dots = node_text(child, source)
                            .chars()
                            .filter(|&c| c == '.')
                            .count();
                    }
                    "dotted_name" => {
                        let s = compact_dotted(node_text(child, source));
                        if !s.is_empty() {
                            rel_mod = Some(s);
                        }
                    }
                    _ => {}
                }
            }
            if dots == 0 {
                return;
            }
            let up = dots.saturating_sub(1);
            for prefix in dir_prefixes {
                if up > prefix.len() {
                    continue;
                }
                let mut parts: Vec<String> = prefix[..prefix.len() - up].to_vec();
                if let Some(ref rm) = rel_mod {
                    for seg in rm.split('.').filter(|s| !s.is_empty()) {
                        parts.push(seg.to_string());
                    }
                }
                let base = parts.join(".");
                if !base.is_empty() {
                    push_with_ancestors(out, &base);
                    for sym in &imported_names {
                        out.direct.insert(format!("{base}.{sym}"));
                    }
                } else {
                    for sym in &imported_names {
                        push_with_ancestors(out, sym);
                    }
                }
            }
        }
        _ => {}
    }
}

fn map_python_affected_tests(
    repo_root: &Path,
    changed_files: &[PathBuf],
) -> Result<Vec<PathBuf>, CoreError> {
    if changed_files.is_empty() || !repo_root.is_dir() {
        return Ok(Vec::new());
    }

    let mut changed_py: BTreeSet<PathBuf> = BTreeSet::new();
    let mut changed_modules: BTreeSet<String> = BTreeSet::new();
    let mut changed_init_modules: BTreeSet<String> = BTreeSet::new();
    let mut naming_stems: BTreeSet<String> = BTreeSet::new();

    for cf in changed_files {
        let rel = normalize_relative_path(repo_root, cf);
        let is_py = rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".py"));
        if !is_py {
            continue;
        }
        let mods = derive_canonical_modules(&rel);
        if rel.file_name().and_then(|n| n.to_str()) == Some("__init__.py") {
            for m in &mods {
                changed_init_modules.insert(m.clone());
            }
        }
        for m in mods {
            changed_modules.insert(m);
        }
        if let Some(stem) = naming_convention_stem(&rel) {
            naming_stems.insert(stem);
        }
        changed_py.insert(rel);
    }

    if changed_py.is_empty() {
        return Ok(Vec::new());
    }

    let all_py_files = collect_python_files(repo_root);
    let mut parser = Parser::new();
    let py_lang = tree_sitter_python::LANGUAGE.into();
    parser
        .set_language(&py_lang)
        .map_err(|e| CoreError::ParseError {
            path: repo_root.to_path_buf(),
            reason: e.to_string(),
        })?;

    // Parse imports for every Python file once.
    let mut parsed_by_file: BTreeMap<PathBuf, ParsedImports> = BTreeMap::new();
    for rel in &all_py_files {
        if let Ok(bytes) = fs::read(repo_root.join(rel)) {
            let parsed = extract_python_imports(&mut parser, rel, &bytes);
            parsed_by_file.insert(rel.clone(), parsed);
        }
    }

    let mut affected_tests: BTreeSet<PathBuf> = BTreeSet::new();

    // If a changed file is itself a test file, include it directly.
    for cf in &changed_py {
        if is_python_test_path(cf) && repo_root.join(cf).is_file() {
            affected_tests.insert(cf.clone());
        }
    }

    // Hop 1: files directly importing a changed module (or importing a submodule of a changed __init__.py).
    let mut hop1_files: BTreeSet<PathBuf> = BTreeSet::new();
    for (file, imports) in &parsed_by_file {
        if changed_py.contains(file) {
            continue;
        }
        let direct_hit = imports.direct.iter().any(|m| changed_modules.contains(m));
        let ancestor_init_hit = imports
            .ancestors
            .iter()
            .any(|a| changed_init_modules.contains(a));
        if direct_hit || ancestor_init_hit {
            if is_python_test_path(file) {
                affected_tests.insert(file.clone());
            }
            hop1_files.insert(file.clone());
        }
    }

    // Hop 2: test files directly importing any hop-1 helper/re-export module.
    if !hop1_files.is_empty() {
        let mut hop1_modules: BTreeSet<String> = BTreeSet::new();
        for helper in &hop1_files {
            for m in derive_canonical_modules(helper) {
                hop1_modules.insert(m);
            }
        }
        for (file, imports) in &parsed_by_file {
            if !is_python_test_path(file) || affected_tests.contains(file) {
                continue;
            }
            if imports.direct.iter().any(|m| hop1_modules.contains(m)) {
                affected_tests.insert(file.clone());
            }
        }
    }

    // Naming-convention fallback (`billing.py` -> `test_billing.py`, `billing_test.py`).
    if !naming_stems.is_empty() {
        let expected_names: BTreeSet<String> = naming_stems
            .iter()
            .flat_map(|stem| [format!("test_{stem}.py"), format!("{stem}_test.py")])
            .collect();
        for file in &all_py_files {
            if is_python_test_path(file)
                && let Some(fname) = file.file_name().and_then(|n| n.to_str())
                && expected_names.contains(fname)
            {
                affected_tests.insert(file.clone());
            }
        }
    }

    Ok(affected_tests.into_iter().collect())
}

fn extract_pytest_summary(stdout: &str, stderr: &str, status: MutantStatus) -> String {
    match status {
        MutantStatus::Survived => last_non_empty_line(stdout)
            .or_else(|| last_non_empty_line(stderr))
            .map(|l| truncate_summary(l, 200))
            .unwrap_or_else(|| "pytest passed".into()),
        MutantStatus::Timeout => "pytest timed out".into(),
        MutantStatus::NoCoverage => "pytest collected 0 tests (exit code 5)".into(),
        MutantStatus::CompileError => {
            for stream in [stdout, stderr] {
                for line in stream.lines() {
                    let trimmed = line.trim();
                    if trimmed.contains("SyntaxError:")
                        || trimmed.contains("IndentationError:")
                        || trimmed.contains("TabError:")
                    {
                        let cleaned = trimmed.strip_prefix("E   ").unwrap_or(trimmed).trim();
                        return truncate_summary(cleaned, 220);
                    }
                }
            }
            first_failure_line(stdout, stderr)
                .unwrap_or_else(|| "stillborn syntax/compile error".into())
        }
        MutantStatus::Killed => {
            let headline = first_failure_line(stdout, stderr);
            let assertion = first_assertion_line(stdout).or_else(|| first_assertion_line(stderr));
            match (headline, assertion) {
                (Some(h), Some(a)) if !h.contains(&a) && !h.contains(" - ") => {
                    truncate_summary(&format!("{h} — {a}"), 240)
                }
                (Some(h), _) => truncate_summary(&h, 240),
                (None, Some(a)) => truncate_summary(&a, 240),
                (None, None) => first_non_empty_line(stderr)
                    .or_else(|| last_non_empty_line(stdout))
                    .map(|l| truncate_summary(l, 240))
                    .unwrap_or_else(|| "pytest failed".into()),
            }
        }
    }
}

fn first_failure_line(stdout: &str, stderr: &str) -> Option<String> {
    for stream in [stdout, stderr] {
        for line in stream.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("FAILED ") || trimmed.starts_with("ERROR ") {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn first_assertion_line(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("E   ") {
            let detail = rest.trim();
            if !detail.is_empty() {
                return Some(detail.to_string());
            }
        }
    }
    None
}

fn first_non_empty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|l| !l.is_empty())
}

fn last_non_empty_line(text: &str) -> Option<&str> {
    text.lines().rev().map(str::trim).find(|l| !l.is_empty())
}

fn truncate_summary(input: &str, max_chars: usize) -> String {
    let single_line: String = input.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut iter = single_line.chars();
    let truncated: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use tempfile::TempDir;

    #[test]
    fn canonical_module_derivation_handles_src_flat_and_init_layouts() {
        assert_eq!(
            derive_canonical_modules(Path::new("src/billing/pricing.py")),
            BTreeSet::from([
                "src.billing.pricing".to_string(),
                "billing.pricing".to_string(),
                "pricing".to_string(),
            ])
        );
        assert_eq!(
            derive_canonical_modules(Path::new("billing/pricing.py")),
            BTreeSet::from(["billing.pricing".to_string(), "pricing".to_string()])
        );
        assert_eq!(
            derive_canonical_modules(Path::new("src/billing/__init__.py")),
            BTreeSet::from(["src.billing".to_string(), "billing".to_string()])
        );
        assert_eq!(
            derive_canonical_modules(Path::new("billing/__init__.py")),
            BTreeSet::from(["billing".to_string()])
        );
        assert_eq!(
            derive_canonical_modules(Path::new("standalone.py")),
            BTreeSet::from(["standalone".to_string()])
        );
    }

    #[test]
    fn resolves_pytest_executable_in_exact_priority_order() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let fake_venv = tmp.path().join("external_venv");
        let fake_bin = tmp.path().join("fake_path_bin");

        fs::create_dir_all(root.join(".venv/bin")).unwrap();
        fs::create_dir_all(root.join("venv/bin")).unwrap();
        fs::create_dir_all(fake_venv.join("bin")).unwrap();
        fs::create_dir_all(&fake_bin).unwrap();

        let dot_venv_py = root.join(".venv/bin/python");
        let venv_py = root.join("venv/bin/python");
        let ext_venv_py = fake_venv.join("bin/python");
        let path_pytest = fake_bin.join("pytest");
        let path_py3 = fake_bin.join("python3");

        // Tier 5: python3 on PATH
        fs::write(&path_py3, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path_py3, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path_env = OsString::from(fake_bin.as_os_str());
        let inv5 = resolve_pytest_program_with_env(root, None, Some(&path_env));
        assert_eq!(inv5.program, path_py3);
        assert_eq!(inv5.prefix_args, vec!["-m", "pytest"]);

        // Tier 4: pytest on PATH beats python3
        fs::write(&path_pytest, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path_pytest, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let inv4 = resolve_pytest_program_with_env(root, None, Some(&path_env));
        assert_eq!(inv4.program, path_pytest);
        assert!(inv4.prefix_args.is_empty());

        // Tier 3: $VIRTUAL_ENV/bin/python beats PATH pytest
        fs::write(&ext_venv_py, b"#!/bin/sh\n").unwrap();
        let inv3 = resolve_pytest_program_with_env(root, Some(&fake_venv), Some(&path_env));
        assert_eq!(inv3.program, ext_venv_py);
        assert_eq!(inv3.prefix_args, vec!["-m", "pytest"]);

        // Tier 2: <orig>/venv/bin/python beats $VIRTUAL_ENV
        fs::write(&venv_py, b"#!/bin/sh\n").unwrap();
        let inv2 = resolve_pytest_program_with_env(root, Some(&fake_venv), Some(&path_env));
        assert_eq!(inv2.program, venv_py);
        assert_eq!(inv2.prefix_args, vec!["-m", "pytest"]);

        // Tier 1b: <orig>/.venv/bin/pytest beats <orig>/venv when .venv/bin/python is absent
        let dot_venv_pytest = root.join(".venv/bin/pytest");
        fs::write(&dot_venv_pytest, b"#!/bin/sh\n").unwrap();
        let inv1b = resolve_pytest_program_with_env(root, Some(&fake_venv), Some(&path_env));
        assert_eq!(inv1b.program, dot_venv_pytest);
        assert!(inv1b.prefix_args.is_empty());

        // Tier 1a: <orig>/.venv/bin/python beats <orig>/.venv/bin/pytest
        fs::write(&dot_venv_py, b"#!/bin/sh\n").unwrap();
        let inv1 = resolve_pytest_program_with_env(root, Some(&fake_venv), Some(&path_env));
        assert_eq!(inv1.program, dot_venv_py);
        assert_eq!(inv1.prefix_args, vec!["-m", "pytest"]);
    }

    #[test]
    fn tree_sitter_import_extractor_handles_absolute_aliased_parenthesized_and_relative_imports() {
        let mut parser = Parser::new();
        let py_lang = tree_sitter_python::LANGUAGE.into();
        parser.set_language(&py_lang).unwrap();

        let src = br#"
import billing.pricing as bp, os
from acme.auth import (verify_token as vt, Role)
from .helpers import make_invoice
from ..shared import utils
def test_lazy():
    from . import local_mod
"#;
        let parsed = extract_python_imports(&mut parser, Path::new("tests/unit/test_x.py"), src);
        assert!(parsed.direct.contains("billing.pricing"));
        assert!(parsed.ancestors.contains("billing"));
        assert!(parsed.direct.contains("acme.auth"));
        assert!(parsed.direct.contains("acme.auth.verify_token"));
        assert!(parsed.direct.contains("acme.auth.Role"));
        assert!(parsed.direct.contains("tests.unit.helpers"));
        assert!(parsed.direct.contains("tests.unit.helpers.make_invoice"));
        assert!(parsed.direct.contains("tests.shared"));
        assert!(parsed.direct.contains("tests.shared.utils"));
        assert!(parsed.direct.contains("tests.unit.local_mod"));
    }

    #[test]
    fn extracts_concise_pytest_summaries() {
        let killed_out = "\
F                                                                        [100%]
=================================== FAILURES ===================================
_______________________________ test_discount __________________________________
tests/test_billing.py:12: in test_discount
    assert apply_discount(100) == 90
E   AssertionError: assert 100 == 90
=========================== short test summary info ============================
FAILED tests/test_billing.py::test_discount - AssertionError: assert 100 == 90
1 failed in 0.04s
";
        let summary = extract_pytest_summary(killed_out, "", MutantStatus::Killed);
        assert_eq!(
            summary,
            "FAILED tests/test_billing.py::test_discount - AssertionError: assert 100 == 90"
        );

        let syntax_out = "\
E     File \"/tmp/shadow/src/app.py\", line 2
E       if x === 1:
E              ^
E   SyntaxError: invalid syntax
";
        let ce = extract_pytest_summary(syntax_out, "", MutantStatus::CompileError);
        assert_eq!(ce, "SyntaxError: invalid syntax");
    }
}
