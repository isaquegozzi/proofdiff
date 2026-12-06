//! Vitest and Jest isolated shadow-workspace runners and deterministic
//! TypeScript/JavaScript import-graph affected-test mapper (M2).

use proofdiff_core::{
    CoreError, Language, MutantStatus, ShadowRunContext, TestRunOutcome, TestRunner,
    is_stillborn_output, run_command_isolated,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use tree_sitter::{Node, Parser};

const SKIPPED_WALK_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "dist",
    "build",
    ".next",
    ".turbo",
    "coverage",
    "target",
    ".venv",
    "venv",
    ".vite",
    ".vitest",
    ".jest-cache",
    ".cache",
];

const VITEST_CONFIG_FILES: &[&str] = &[
    "vitest.config.ts",
    "vitest.config.js",
    "vitest.config.mts",
    "vitest.config.mjs",
    "vitest.config.cts",
    "vitest.config.cjs",
];

const JEST_CONFIG_FILES: &[&str] = &[
    "jest.config.ts",
    "jest.config.js",
    "jest.config.mts",
    "jest.config.mjs",
    "jest.config.cts",
    "jest.config.cjs",
    "jest.config.json",
];

const TS_JS_EXTENSIONS: &[&str] = &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];
const TEST_ROOT_DIRS: &[&str] = &["tests", "test", "__tests__", "spec", "specs"];
const SOURCE_ROOT_DIRS: &[&str] = &["src", "lib", "app"];
const MAX_WALK_DEPTH: usize = 32;
const MAX_REVERSE_GRAPH_HOPS: usize = 2;
const MAX_BARREL_REEXPORT_CHAIN: usize = 3;
const MAX_SUMMARY_CHARS: usize = 240;

/// Isolated shadow-workspace runner for Vitest.
#[derive(Debug, Default, Clone, Copy)]
pub struct VitestRunner;

impl TestRunner for VitestRunner {
    fn name(&self) -> &'static str {
        "vitest"
    }

    fn supports(&self, language: Language) -> bool {
        is_ts_js_language(language)
    }

    fn detect(&self, repo_root: &Path) -> bool {
        let configured = VITEST_CONFIG_FILES
            .iter()
            .any(|name| repo_root.join(name).is_file())
            || read_package_json(repo_root).is_some_and(|pkg| {
                has_dependency(&pkg, "vitest")
                    || pkg
                        .get("scripts")
                        .and_then(|s| s.get("test"))
                        .and_then(Value::as_str)
                        .is_some_and(|script| script_references_tool(script, "vitest"))
            });
        if !configured {
            return false;
        }
        // If `node_modules/.bin` exists and vitest binary is absent while jest binary is present,
        // avoid claiming a Jest-only repo that merely has a stale vitest dependency.
        let bin_dir = repo_root.join("node_modules/.bin");
        !(bin_dir.is_dir()
            && !has_local_node_bin(repo_root, "vitest")
            && has_local_node_bin(repo_root, "jest"))
    }

    fn map_affected_tests(
        &self,
        repo_root: &Path,
        changed_files: &[PathBuf],
    ) -> Result<Vec<PathBuf>, CoreError> {
        map_ts_affected_tests(repo_root, changed_files)
    }

    fn run_tests(&self, ctx: &ShadowRunContext<'_>) -> Result<TestRunOutcome, CoreError> {
        if ctx.tests.is_empty() {
            return Ok(TestRunOutcome {
                status: MutantStatus::NoCoverage,
                duration_ms: 0,
                exit_code: None,
                summary: "No affected test files to execute".into(),
            });
        }

        let bin = locate_node_bin(ctx, "vitest", self.name())?;
        let mut cmd = Command::new(&bin);
        cmd.current_dir(ctx.shadow_root)
            .args([
                "run",
                "--pool=threads",
                "--bail=1",
                "--no-file-parallelism",
                "--no-cache",
            ])
            .env("CI", "true")
            .env("NO_COLOR", "1")
            .env("FORCE_COLOR", "0");

        // Vitest <=3.x has a Tinypool deadlock when `--pool=threads`, `--bail=1`, and
        // `--no-file-parallelism` are combined with >=2 test files and an early file fails.
        // Adding `--poolOptions.threads.singleThread` avoids queued-task cancellation hangs
        // while keeping the exact M0 flags and staying compatible with Vitest 4.x+.
        if ctx.tests.len() > 1 && vitest_major_version(ctx).is_some_and(|major| major <= 3) {
            cmd.arg("--poolOptions.threads.singleThread");
        }

        for test in ctx.tests {
            cmd.arg(normalize_cli_path(test));
        }

        let exec =
            run_command_isolated(&mut cmd, ctx.timeout, ctx.kill_grace_ms, ctx.active_pgids)?;
        classify_exec_result(exec)
    }
}

/// Isolated shadow-workspace runner for Jest.
#[derive(Debug, Default, Clone, Copy)]
pub struct JestRunner;

impl TestRunner for JestRunner {
    fn name(&self) -> &'static str {
        "jest"
    }

    fn supports(&self, language: Language) -> bool {
        is_ts_js_language(language)
    }

    fn detect(&self, repo_root: &Path) -> bool {
        let configured = JEST_CONFIG_FILES
            .iter()
            .any(|name| repo_root.join(name).is_file())
            || read_package_json(repo_root).is_some_and(|pkg| {
                pkg.get("jest").is_some_and(|v| !v.is_null()) || has_dependency(&pkg, "jest")
            });
        if !configured {
            return false;
        }
        // In migrated repos with a stale `"jest"` devDependency alongside a working Vitest binary,
        // do not claim the repo if `node_modules/.bin/jest` is missing while `vitest` is installed.
        let bin_dir = repo_root.join("node_modules/.bin");
        !(bin_dir.is_dir()
            && !has_local_node_bin(repo_root, "jest")
            && has_local_node_bin(repo_root, "vitest"))
    }

    fn map_affected_tests(
        &self,
        repo_root: &Path,
        changed_files: &[PathBuf],
    ) -> Result<Vec<PathBuf>, CoreError> {
        map_ts_affected_tests(repo_root, changed_files)
    }

    fn run_tests(&self, ctx: &ShadowRunContext<'_>) -> Result<TestRunOutcome, CoreError> {
        if ctx.tests.is_empty() {
            return Ok(TestRunOutcome {
                status: MutantStatus::NoCoverage,
                duration_ms: 0,
                exit_code: None,
                summary: "No affected test files to execute".into(),
            });
        }

        let bin = locate_node_bin(ctx, "jest", self.name())?;
        let cache_dir = ctx.shadow_root.join(".jest-cache");

        let mut cmd = Command::new(&bin);
        cmd.current_dir(ctx.shadow_root)
            .args([
                "--runInBand",
                "--bail",
                "--watchman=false",
                "--cacheDirectory",
            ])
            .arg(&cache_dir)
            .arg("--runTestsByPath")
            .arg("--")
            .env("CI", "true")
            .env("NO_COLOR", "1")
            .env("FORCE_COLOR", "0");

        for test in ctx.tests {
            cmd.arg(normalize_cli_path(test));
        }

        if package_is_esm(ctx.shadow_root) || package_is_esm(ctx.orig_root) {
            let existing = std::env::var("NODE_OPTIONS").unwrap_or_default();
            if let Some(updated) = ensure_node_option(&existing, "--experimental-vm-modules") {
                cmd.env("NODE_OPTIONS", updated);
            }
        }

        let exec =
            run_command_isolated(&mut cmd, ctx.timeout, ctx.kill_grace_ms, ctx.active_pgids)?;
        classify_exec_result(exec)
    }
}

/// Deterministically map changed TS/JS source files to affected test files using:
/// 1. Tree-sitter static import/export/`require`/`import()` extraction,
/// 2. Relative + ESM (`.js` -> `.ts`) + directory index + `tsconfig.json` `paths` resolution,
/// 3. Up to 2-hop reverse import-graph traversal (`test -> helper -> changed_source`), and
/// 4. Naming-convention matching (`auth.ts` -> `auth.test.ts`, `__tests__/auth.test.ts`, `tests/auth.test.ts`).
pub fn map_ts_affected_tests(
    repo_root: &Path,
    changed_files: &[PathBuf],
) -> Result<Vec<PathBuf>, CoreError> {
    if changed_files.is_empty() {
        return Ok(Vec::new());
    }

    let canonical_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());

    let mut normalized_changed: BTreeSet<PathBuf> = BTreeSet::new();
    for changed in changed_files {
        if let Some(rel) = normalize_repo_rel_path(repo_root, &canonical_root, changed) {
            normalized_changed.insert(rel);
        }
    }
    if normalized_changed.is_empty() {
        return Ok(Vec::new());
    }

    // 1. Walk repository deterministically and classify TS/JS test vs non-test files.
    let mut all_ts_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut test_files: BTreeSet<PathBuf> = BTreeSet::new();
    walk_ts_files(
        &canonical_root,
        &canonical_root,
        0,
        &mut all_ts_files,
        &mut test_files,
    )?;

    if test_files.is_empty() {
        return Ok(Vec::new());
    }

    // 2. Load tsconfig.json (or jsconfig.json) path aliases.
    let tsconfig = TsConfigResolver::load(&canonical_root);

    // 3. Parse static imports/re-exports via Tree-sitter and build reverse adjacency graph.
    let mut parsers = TsParsers::new()?;
    let mut reverse_graph: BTreeMap<PathBuf, BTreeMap<PathBuf, bool>> = BTreeMap::new();

    for rel_path in &all_ts_files {
        let Some(lang) = Language::from_path(rel_path) else {
            continue;
        };
        let full_path = canonical_root.join(rel_path);
        let Ok(source) = fs::read(&full_path) else {
            continue;
        };
        let specifiers = parsers.extract_specifiers(lang, &source);
        for spec in specifiers {
            if let Some(target) =
                resolve_specifier(rel_path, &spec.specifier, &all_ts_files, &tsconfig)
            {
                let entry = reverse_graph
                    .entry(target)
                    .or_default()
                    .entry(rel_path.clone())
                    .or_insert(false);
                *entry |= spec.is_reexport;
            }
        }
    }

    // 4. Traverse up to MAX_REVERSE_GRAPH_HOPS (2 hops) in the reverse import graph.
    //    Consecutive `export ... from` barrel re-exports collapse into a single hop
    //    (up to MAX_BARREL_REEXPORT_CHAIN chained barrels) so multi-barrel public entrypoints
    //    such as `test -> src/index.ts -> src/internal.ts -> src/core/proxy.ts` are mapped
    //    without expanding regular multi-hop implementation chains.
    let mut affected: BTreeSet<PathBuf> = BTreeSet::new();
    let mut best: BTreeMap<(PathBuf, bool), (usize, usize)> = BTreeMap::new();
    let mut queue: VecDeque<(PathBuf, usize, bool, usize)> = VecDeque::new();

    for changed in &normalized_changed {
        let key = (changed.clone(), false);
        if best.insert(key, (0, 0)).is_none() {
            queue.push_back((changed.clone(), 0, false, 0));
        }
    }

    while let Some((node, depth, in_reexport_chain, chain_len)) = queue.pop_front() {
        if let Some(&recorded) = best.get(&(node.clone(), in_reexport_chain))
            && (depth, chain_len) > recorded
        {
            continue;
        }
        if test_files.contains(&node) {
            affected.insert(node.clone());
        }
        if let Some(importers) = reverse_graph.get(&node) {
            for (importer, &is_reexport) in importers {
                let (next_depth, next_in_chain, next_chain_len, zero_cost) =
                    if is_reexport && in_reexport_chain && chain_len < MAX_BARREL_REEXPORT_CHAIN {
                        (depth, true, chain_len + 1, true)
                    } else if is_reexport {
                        (depth + 1, true, 1, false)
                    } else {
                        (depth + 1, false, 0, false)
                    };
                if next_depth > MAX_REVERSE_GRAPH_HOPS {
                    continue;
                }
                let key = (importer.clone(), next_in_chain);
                let next_cost = (next_depth, next_chain_len);
                let should_push = match best.get(&key) {
                    Some(&prev) => next_cost < prev,
                    None => true,
                };
                if should_push {
                    best.insert(key, next_cost);
                    if zero_cost {
                        queue.push_front((
                            importer.clone(),
                            next_depth,
                            next_in_chain,
                            next_chain_len,
                        ));
                    } else {
                        queue.push_back((
                            importer.clone(),
                            next_depth,
                            next_in_chain,
                            next_chain_len,
                        ));
                    }
                }
            }
        }
    }

    // 5. Add naming-convention matches for each changed non-test file.
    for changed in &normalized_changed {
        if test_files.contains(changed) {
            continue;
        }
        add_naming_convention_matches(changed, &test_files, &mut affected);
    }

    Ok(affected.into_iter().collect())
}

fn is_ts_js_language(language: Language) -> bool {
    matches!(
        language,
        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx
    )
}

fn is_runnable_ts_test_file(rel_path: &Path) -> bool {
    if !Language::is_test_file(rel_path) {
        return false;
    }
    // Exclude Jest manual mock directories (`__mocks__`), which are never runnable test suites.
    !rel_path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("__mocks__"))
    })
}

fn read_package_json(repo_root: &Path) -> Option<Value> {
    let raw = fs::read_to_string(repo_root.join("package.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

fn has_dependency(pkg: &Value, name: &str) -> bool {
    for field in ["devDependencies", "dependencies"] {
        if pkg
            .get(field)
            .and_then(Value::as_object)
            .is_some_and(|obj| obj.contains_key(name))
        {
            return true;
        }
    }
    false
}

fn package_is_esm(root: &Path) -> bool {
    read_package_json(root)
        .and_then(|pkg| pkg.get("type").and_then(Value::as_str).map(str::to_owned))
        .is_some_and(|ty| ty == "module")
}

fn vitest_major_version(ctx: &ShadowRunContext<'_>) -> Option<u32> {
    for root in [ctx.shadow_root, ctx.orig_root] {
        let pkg_path = root.join("node_modules/vitest/package.json");
        let Ok(raw) = fs::read_to_string(&pkg_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(ver) = val.get("version").and_then(Value::as_str)
            && let Some(major) = ver.split('.').next().and_then(|s| s.parse::<u32>().ok())
        {
            return Some(major);
        }
    }
    None
}

fn script_references_tool(script: &str, tool: &str) -> bool {
    script
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .any(|tok| tok.eq_ignore_ascii_case(tool))
}

fn ensure_node_option(existing: &str, flag: &str) -> Option<String> {
    if existing.split_whitespace().any(|tok| tok == flag) {
        return None;
    }
    let trimmed = existing.trim();
    if trimmed.is_empty() {
        Some(flag.to_string())
    } else {
        Some(format!("{trimmed} {flag}"))
    }
}

fn locate_node_bin(
    ctx: &ShadowRunContext<'_>,
    bin_name: &str,
    runner_name: &str,
) -> Result<PathBuf, CoreError> {
    let mut candidates = Vec::with_capacity(4);
    #[cfg(windows)]
    {
        candidates.push(
            ctx.shadow_root
                .join("node_modules/.bin")
                .join(format!("{bin_name}.cmd")),
        );
        candidates.push(ctx.shadow_root.join("node_modules/.bin").join(bin_name));
        candidates.push(
            ctx.orig_root
                .join("node_modules/.bin")
                .join(format!("{bin_name}.cmd")),
        );
        candidates.push(ctx.orig_root.join("node_modules/.bin").join(bin_name));
    }
    #[cfg(not(windows))]
    {
        candidates.push(ctx.shadow_root.join("node_modules/.bin").join(bin_name));
        candidates.push(ctx.orig_root.join("node_modules/.bin").join(bin_name));
    }

    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    Err(CoreError::RunnerError {
        runner: runner_name.to_string(),
        reason: format!(
            "could not locate 'node_modules/.bin/{bin_name}' in shadow workspace or repository root"
        ),
    })
}

fn has_local_node_bin(repo_root: &Path, bin_name: &str) -> bool {
    let bin_dir = repo_root.join("node_modules/.bin");
    #[cfg(windows)]
    {
        bin_dir.join(format!("{bin_name}.cmd")).is_file() || bin_dir.join(bin_name).is_file()
    }
    #[cfg(not(windows))]
    {
        bin_dir.join(bin_name).is_file()
    }
}

/// Normalize a relative test path for CLI passing while preventing leading-`-` option injection
/// (e.g. `--config=evil.test.js` -> `./--config=evil.test.js`).
fn normalize_cli_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let stripped = raw.strip_prefix("./").unwrap_or(&raw);
    if stripped.starts_with('-') {
        format!("./{stripped}")
    } else {
        stripped.to_string()
    }
}

fn classify_exec_result(
    exec: proofdiff_core::IsolatedExecResult,
) -> Result<TestRunOutcome, CoreError> {
    if exec.cancelled {
        return Err(CoreError::Cancelled);
    }
    if exec.timed_out {
        return Ok(TestRunOutcome {
            status: MutantStatus::Timeout,
            duration_ms: exec.duration_ms,
            exit_code: exec.exit_code,
            summary: format!("Test execution timed out after {}ms", exec.duration_ms),
        });
    }
    if exec.exit_code == Some(0) {
        return Ok(TestRunOutcome {
            status: MutantStatus::Survived,
            duration_ms: exec.duration_ms,
            exit_code: Some(0),
            summary: "All targeted tests passed".into(),
        });
    }

    let clean_stdout = strip_ansi(&exec.stdout);
    let clean_stderr = strip_ansi(&exec.stderr);
    let summary = extract_failure_summary(&clean_stdout, &clean_stderr, exec.exit_code);
    let status = if is_stillborn_output(&clean_stdout, &clean_stderr)
        || is_ts_stillborn_output(&clean_stdout, &clean_stderr)
    {
        MutantStatus::CompileError
    } else {
        MutantStatus::Killed
    };

    Ok(TestRunOutcome {
        status,
        duration_ms: exec.duration_ms,
        exit_code: exec.exit_code,
        summary,
    })
}

/// Additional TS/JS transpiler-specific stillborn markers (SWC / `@swc/jest` and `ts-jest`)
/// that complement `proofdiff_core::is_stillborn_output`.
fn is_ts_stillborn_output(stdout: &str, stderr: &str) -> bool {
    for text in [stdout, stderr] {
        // `ts-jest` compilation errors
        if text.contains("Unable to compile TypeScript") || text.contains("TSError:") {
            return true;
        }
        // SWC (`@swc/jest`, `@swc/core`) syntax errors emit `Syntax Error` (with a space)
        // alongside `Caused by:`, `transformSync`, or `@swc/` frames.
        if text.contains("Syntax Error")
            && (text.contains("Caused by:")
                || text.contains("transformSync")
                || text.contains("@swc/")
                || text.contains("Test suite failed to run"))
        {
            return true;
        }
    }
    false
}

/// Strip ANSI CSI / OSC / simple ESC control sequences cleanly without regexes.
fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1B {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                // CSI: ESC [ ... final_byte (0x40..=0x7E)
                b'[' => {
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                // OSC: ESC ] ... (BEL or ST = ESC \)
                b']' => {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1B && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                // Single-byte ESC sequence
                _ => {
                    i += 1;
                }
            }
        } else {
            let Some(ch) = input[i..].chars().next() else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    out
}

/// Extract 1-2 concise, high-signal failure lines from stripped stdout/stderr.
fn extract_failure_summary(stdout: &str, stderr: &str, exit_code: Option<i32>) -> String {
    let mut headers: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut fallbacks: Vec<String> = Vec::new();

    for stream in [stderr, stdout] {
        for raw_line in stream.lines() {
            let line = raw_line.trim();
            if line.is_empty() || is_noise_line(line) {
                continue;
            }
            if is_error_detail_line(line) {
                push_unique(&mut errors, line, 2);
            } else if is_failure_header_line(line) {
                push_unique(&mut headers, line, 2);
            } else {
                push_unique(&mut fallbacks, line, 2);
            }
        }
    }

    let chosen: Vec<String> = match (headers.first(), errors.first()) {
        (Some(h), Some(e)) => {
            if h == e {
                vec![h.clone()]
            } else {
                vec![h.clone(), e.clone()]
            }
        }
        (None, Some(_)) => errors.into_iter().take(2).collect(),
        (Some(_), None) => headers.into_iter().take(2).collect(),
        (None, None) => fallbacks.into_iter().take(2).collect(),
    };

    if chosen.is_empty() {
        return match exit_code {
            Some(code) => format!("Test runner exited with status {code}"),
            None => "Test runner terminated by signal".into(),
        };
    }

    truncate_utf8(&chosen.join(" | "), MAX_SUMMARY_CHARS)
}

fn push_unique(target: &mut Vec<String>, line: &str, limit: usize) {
    if target.len() < limit && !target.iter().any(|existing| existing == line) {
        target.push(line.to_string());
    }
}

fn is_noise_line(line: &str) -> bool {
    if line
        .chars()
        .all(|c| matches!(c, '-' | '=' | '_' | '─' | '═' | '⎯' | '·' | '*' | ' '))
    {
        return true;
    }
    line.contains("ExperimentalWarning:")
        || line.contains("--trace-warnings")
        || line.starts_with("RUN ")
        || line.starts_with("RUN\t")
        || line.starts_with("PASS ")
        || line.starts_with("✓ ")
        || line.starts_with("✔ ")
        || line.starts_with("at ")
        || line.starts_with("Node.js v")
}

fn is_error_detail_line(line: &str) -> bool {
    const ERROR_MARKERS: &[&str] = &[
        "SyntaxError",
        "Syntax Error",
        "TypeError",
        "ReferenceError",
        "AssertionError",
        "RangeError",
        "TSError:",
        "Unable to compile TypeScript",
        "Transform failed with",
        "Failed to parse",
        "Expression expected",
        "error TS",
        "Expected:",
        "Received:",
        "expect(",
        "Error:",
    ];
    ERROR_MARKERS.iter().any(|m| line.contains(m))
}

fn is_failure_header_line(line: &str) -> bool {
    line.starts_with("FAIL ")
        || line.starts_with("FAIL\t")
        || line.starts_with("FAIL:")
        || line.starts_with("● ")
        || line.starts_with("× ")
        || line.starts_with("✕ ")
        || line.starts_with("✗ ")
}

fn truncate_utf8(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max_chars.saturating_sub(3)).collect();
    format!("{prefix}...")
}

fn walk_ts_files(
    repo_root: &Path,
    dir: &Path,
    depth: usize,
    all_ts_files: &mut BTreeSet<PathBuf>,
    test_files: &mut BTreeSet<PathBuf>,
) -> Result<(), CoreError> {
    if depth > MAX_WALK_DEPTH {
        return Ok(());
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Ok(());
    };

    let mut entries: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
    entries.sort();

    for path in entries {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if SKIPPED_WALK_DIRS.contains(&name) {
                continue;
            }
            walk_ts_files(repo_root, &path, depth + 1, all_ts_files, test_files)?;
        } else if ft.is_file() {
            let Ok(rel) = path.strip_prefix(repo_root) else {
                continue;
            };
            let Some(lang) = Language::from_path(rel) else {
                continue;
            };
            if !is_ts_js_language(lang) || Language::is_type_stub(rel) {
                continue;
            }
            let rel_buf = normalize_lexical_rel(rel).unwrap_or_else(|| rel.to_path_buf());
            all_ts_files.insert(rel_buf.clone());
            if is_runnable_ts_test_file(&rel_buf) {
                test_files.insert(rel_buf);
            }
        }
    }

    Ok(())
}

fn normalize_repo_rel_path(
    repo_root: &Path,
    canonical_root: &Path,
    path: &Path,
) -> Option<PathBuf> {
    let raw_rel = if path.is_absolute() {
        if let Ok(r) = path.strip_prefix(canonical_root) {
            r.to_path_buf()
        } else if let Ok(r) = path.strip_prefix(repo_root) {
            r.to_path_buf()
        } else if let Ok(canon_p) = path.canonicalize()
            && let Ok(r) = canon_p.strip_prefix(canonical_root)
        {
            r.to_path_buf()
        } else {
            return None;
        }
    } else {
        path.to_path_buf()
    };
    normalize_lexical_rel(&raw_rel)
}

fn normalize_lexical_rel(path: &Path) -> Option<PathBuf> {
    let normalized_str = path.to_string_lossy().replace('\\', "/");
    let normalized_path = Path::new(&normalized_str);
    let mut stack: Vec<String> = Vec::new();

    for comp in normalized_path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => stack.push(seg.to_string_lossy().into_owned()),
            Component::ParentDir => {
                stack.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    if stack.is_empty() {
        return None;
    }

    let mut out = PathBuf::new();
    for seg in stack {
        out.push(seg);
    }
    Some(out)
}

struct TsParsers {
    ts: Parser,
    tsx: Parser,
    js: Parser,
}

impl TsParsers {
    fn new() -> Result<Self, CoreError> {
        let mut ts = Parser::new();
        ts.set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .map_err(|e| CoreError::ParseError {
                path: PathBuf::from("<typescript>"),
                reason: e.to_string(),
            })?;

        let mut tsx = Parser::new();
        tsx.set_language(&tree_sitter_typescript::LANGUAGE_TSX.into())
            .map_err(|e| CoreError::ParseError {
                path: PathBuf::from("<tsx>"),
                reason: e.to_string(),
            })?;

        let mut js = Parser::new();
        js.set_language(&tree_sitter_javascript::LANGUAGE.into())
            .map_err(|e| CoreError::ParseError {
                path: PathBuf::from("<javascript>"),
                reason: e.to_string(),
            })?;

        Ok(Self { ts, tsx, js })
    }

    fn extract_specifiers(&mut self, language: Language, source: &[u8]) -> Vec<ExtractedSpecifier> {
        let parser = match language {
            Language::TypeScript => &mut self.ts,
            Language::Tsx => &mut self.tsx,
            Language::JavaScript | Language::Jsx => &mut self.js,
            Language::Python => return Vec::new(),
        };

        let Some(tree) = parser.parse(source, None) else {
            return Vec::new();
        };

        let mut specs = Vec::new();
        collect_specifiers_iterative(tree.root_node(), source, &mut specs);
        specs
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ExtractedSpecifier {
    specifier: String,
    is_reexport: bool,
}

fn collect_specifiers_iterative(root: Node<'_>, source: &[u8], out: &mut Vec<ExtractedSpecifier>) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        match node.kind() {
            "import_statement" | "import_require_clause" => {
                if let Some(src_node) = node.child_by_field_name("source")
                    && let Some(val) = extract_static_string_literal(src_node, source)
                {
                    out.push(ExtractedSpecifier {
                        specifier: val,
                        is_reexport: false,
                    });
                }
            }
            "export_statement" => {
                if let Some(src_node) = node.child_by_field_name("source")
                    && let Some(val) = extract_static_string_literal(src_node, source)
                {
                    out.push(ExtractedSpecifier {
                        specifier: val,
                        is_reexport: true,
                    });
                }
            }
            "call_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    let is_require =
                        func.kind() == "identifier" && node_text(func, source) == Some("require");
                    let is_dynamic_import = func.kind() == "import";
                    if (is_require || is_dynamic_import)
                        && let Some(args) = node.child_by_field_name("arguments")
                        && let Some(first_arg) = first_named_arg(args)
                        && let Some(val) = extract_static_string_literal(first_arg, source)
                    {
                        out.push(ExtractedSpecifier {
                            specifier: val,
                            is_reexport: false,
                        });
                    }
                }
            }
            _ => {}
        }

        // Push children in reverse order so traversal remains left-to-right deterministic.
        let count = node.child_count();
        for idx in (0..count).rev() {
            if let Some(child) = node.child(idx) {
                stack.push(child);
            }
        }
    }
}

fn first_named_arg(args_node: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = args_node.walk();
    args_node
        .named_children(&mut cursor)
        .find(|child| child.kind() != "comment")
}

fn node_text<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    std::str::from_utf8(source.get(node.start_byte()..node.end_byte())?).ok()
}

fn extract_static_string_literal(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "string" => {
            let raw = node_text(node, source)?;
            unquote_js_string(raw)
        }
        "template_string" => {
            let mut cursor = node.walk();
            let has_substitution = node
                .named_children(&mut cursor)
                .any(|c| c.kind() == "template_substitution");
            if has_substitution {
                return None;
            }
            let raw = node_text(node, source)?;
            unquote_js_string(raw)
        }
        _ => None,
    }
}

fn unquote_js_string(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    if !matches!((first, last), (b'\'', b'\'') | (b'"', b'"') | (b'`', b'`')) {
        return None;
    }
    let inner = &raw[1..raw.len() - 1];
    if !inner.contains('\\') {
        return Some(inner.to_string());
    }
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    Some(out)
}

#[derive(Debug, Clone)]
struct PathAliasRule {
    prefix: String,
    suffix: String,
    has_wildcard: bool,
    targets: Vec<String>,
}

#[derive(Debug, Default)]
struct TsConfigResolver {
    base_url: Option<PathBuf>,
    rules: Vec<PathAliasRule>,
}

impl TsConfigResolver {
    fn load(repo_root: &Path) -> Self {
        let Ok(canon_repo) = repo_root.canonicalize() else {
            return Self::default();
        };
        let config_path = if canon_repo.join("tsconfig.json").is_file() {
            canon_repo.join("tsconfig.json")
        } else if canon_repo.join("jsconfig.json").is_file() {
            canon_repo.join("jsconfig.json")
        } else {
            return Self::default();
        };

        let mut merged_base_url: Option<PathBuf> = None;
        let mut merged_paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut visited: BTreeSet<PathBuf> = BTreeSet::new();

        load_tsconfig_chain(
            &canon_repo,
            &config_path,
            0,
            &mut visited,
            &mut merged_base_url,
            &mut merged_paths,
        );

        let mut rules: Vec<PathAliasRule> = merged_paths
            .into_iter()
            .filter_map(|(pattern, targets)| {
                if targets.is_empty() {
                    return None;
                }
                if let Some((prefix, suffix)) = pattern.split_once('*') {
                    // Standard TS `paths` supports at most one wildcard `*`.
                    if suffix.contains('*') {
                        return None;
                    }
                    Some(PathAliasRule {
                        prefix: prefix.to_string(),
                        suffix: suffix.to_string(),
                        has_wildcard: true,
                        targets,
                    })
                } else {
                    Some(PathAliasRule {
                        prefix: pattern,
                        suffix: String::new(),
                        has_wildcard: false,
                        targets,
                    })
                }
            })
            .collect();

        // Deterministic specificity order: exact matches first, then longest prefix, then suffix.
        rules.sort_by(|a, b| {
            a.has_wildcard
                .cmp(&b.has_wildcard)
                .then_with(|| b.prefix.len().cmp(&a.prefix.len()))
                .then_with(|| b.suffix.len().cmp(&a.suffix.len()))
                .then_with(|| a.prefix.cmp(&b.prefix))
                .then_with(|| a.suffix.cmp(&b.suffix))
        });

        Self {
            base_url: merged_base_url,
            rules,
        }
    }

    fn resolve(&self, specifier: &str, known_files: &BTreeSet<PathBuf>) -> Option<PathBuf> {
        let base_prefix = self.base_url.as_deref().unwrap_or_else(|| Path::new(""));

        for rule in &self.rules {
            let matched = if rule.has_wildcard {
                if specifier.starts_with(&rule.prefix)
                    && specifier.ends_with(&rule.suffix)
                    && specifier.len() >= rule.prefix.len() + rule.suffix.len()
                {
                    Some(&specifier[rule.prefix.len()..specifier.len() - rule.suffix.len()])
                } else {
                    None
                }
            } else if specifier == rule.prefix {
                Some("")
            } else {
                None
            };

            let Some(capture) = matched else {
                continue;
            };

            for target in &rule.targets {
                let substituted = if rule.has_wildcard {
                    target.replacen('*', capture, 1)
                } else {
                    target.clone()
                };
                let joined = if base_prefix.as_os_str().is_empty() {
                    PathBuf::from(&substituted)
                } else {
                    base_prefix.join(&substituted)
                };
                if let Some(norm) = normalize_lexical_rel(&joined)
                    && let Some(found) = resolve_ts_candidate(&norm, known_files)
                {
                    return Some(found);
                }
            }
        }

        // Fallback to explicit `baseUrl` resolution when configured.
        if let Some(ref base) = self.base_url {
            let joined = if base.as_os_str().is_empty() {
                PathBuf::from(specifier)
            } else {
                base.join(specifier)
            };
            if let Some(norm) = normalize_lexical_rel(&joined)
                && let Some(found) = resolve_ts_candidate(&norm, known_files)
            {
                return Some(found);
            }
        }

        None
    }
}

const MAX_TSCONFIG_BYTES: u64 = 1024 * 1024;

fn load_tsconfig_chain(
    canon_repo_root: &Path,
    config_path: &Path,
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    out_base_url: &mut Option<PathBuf>,
    out_paths: &mut BTreeMap<String, Vec<String>>,
) {
    if depth > 4 {
        return;
    }
    // Reject symlinks and oversized files, and strictly confine extends chains inside `canon_repo_root`.
    let Ok(meta) = fs::symlink_metadata(config_path) else {
        return;
    };
    if !meta.file_type().is_file() || meta.len() > MAX_TSCONFIG_BYTES {
        return;
    }
    let Ok(canon) = config_path.canonicalize() else {
        return;
    };
    if !canon.starts_with(canon_repo_root) {
        return;
    }
    if !visited.insert(canon.clone()) {
        return;
    }
    let Ok(raw) = fs::read_to_string(&canon) else {
        return;
    };
    let clean = strip_jsonc(&raw);
    let Ok(val) = serde_json::from_str::<Value>(&clean) else {
        return;
    };

    // Load parent first so child overrides parent.
    if let Some(extends) = val.get("extends").and_then(Value::as_str)
        && (extends.starts_with("./") || extends.starts_with("../"))
        && let Some(parent_dir) = canon.parent()
    {
        let direct = parent_dir.join(extends);
        let parent_cfg = if direct.is_file() {
            Some(direct)
        } else {
            let with_json = PathBuf::from(format!("{}.json", direct.display()));
            with_json.is_file().then_some(with_json)
        };
        if let Some(p) = parent_cfg {
            load_tsconfig_chain(
                canon_repo_root,
                &p,
                depth + 1,
                visited,
                out_base_url,
                out_paths,
            );
        }
    }

    let Some(compiler_options) = val.get("compilerOptions").and_then(Value::as_object) else {
        return;
    };

    let cfg_dir_rel = canon
        .parent()
        .and_then(|p| p.strip_prefix(canon_repo_root).ok())
        .unwrap_or_else(|| Path::new(""));

    if let Some(base_url) = compiler_options.get("baseUrl").and_then(Value::as_str) {
        let joined = if cfg_dir_rel.as_os_str().is_empty() {
            PathBuf::from(base_url)
        } else {
            cfg_dir_rel.join(base_url)
        };
        let norm = normalize_lexical_rel(&joined).unwrap_or_default();
        *out_base_url = Some(norm);
    }

    if let Some(paths_obj) = compiler_options.get("paths").and_then(Value::as_object) {
        for (pattern, targets_val) in paths_obj {
            if let Some(arr) = targets_val.as_array() {
                let targets: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                if !targets.is_empty() {
                    out_paths.insert(pattern.clone(), targets);
                }
            }
        }
    }
}

/// Strip `//` line comments, `/* ... */` block comments, and trailing commas from JSONC (`tsconfig.json`).
fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        if in_string {
            let Some(ch) = input[i..].chars().next() else {
                break;
            };
            no_comments.push(ch);
            if ch == '\\' {
                i += ch.len_utf8();
                if i < bytes.len()
                    && let Some(escaped) = input[i..].chars().next()
                {
                    no_comments.push(escaped);
                    i += escaped.len_utf8();
                }
                continue;
            }
            if ch == '"' {
                in_string = false;
            }
            i += ch.len_utf8();
            continue;
        }

        if bytes[i] == b'"' {
            in_string = true;
            no_comments.push('"');
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }

        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        no_comments.push(ch);
        i += ch.len_utf8();
    }

    // Remove trailing commas before `}` or `]` outside strings.
    let nb = no_comments.as_bytes();
    let mut out = String::with_capacity(no_comments.len());
    let mut j = 0;
    let mut in_str = false;

    while j < nb.len() {
        if in_str {
            let Some(ch) = no_comments[j..].chars().next() else {
                break;
            };
            out.push(ch);
            if ch == '\\' {
                j += ch.len_utf8();
                if j < nb.len()
                    && let Some(escaped) = no_comments[j..].chars().next()
                {
                    out.push(escaped);
                    j += escaped.len_utf8();
                }
                continue;
            }
            if ch == '"' {
                in_str = false;
            }
            j += ch.len_utf8();
            continue;
        }

        if nb[j] == b'"' {
            in_str = true;
            out.push('"');
            j += 1;
            continue;
        }
        if nb[j] == b',' {
            let mut k = j + 1;
            while k < nb.len() && nb[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < nb.len() && (nb[k] == b'}' || nb[k] == b']') {
                j += 1;
                continue;
            }
        }

        let Some(ch) = no_comments[j..].chars().next() else {
            break;
        };
        out.push(ch);
        j += ch.len_utf8();
    }

    out
}

fn resolve_specifier(
    from_rel: &Path,
    raw_specifier: &str,
    known_files: &BTreeSet<PathBuf>,
    tsconfig: &TsConfigResolver,
) -> Option<PathBuf> {
    let spec = raw_specifier
        .split_once('?')
        .map_or(raw_specifier, |(head, _)| head)
        .trim();
    if spec.is_empty() {
        return None;
    }

    // 1. Relative specifier (`./...`, `../...`, `.`, `..`).
    if spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../") {
        let base_dir = from_rel.parent().unwrap_or_else(|| Path::new(""));
        let joined = base_dir.join(spec);
        // Special-case `.` / `..` resolving right to repo root (`index.*`).
        if let Some(norm) = normalize_lexical_rel(&joined) {
            return resolve_ts_candidate(&norm, known_files);
        }
        if is_repo_root_relative(&joined) {
            return resolve_dir_index(Path::new(""), known_files);
        }
        return None;
    }

    // 2. tsconfig.json `paths` and `baseUrl` aliases.
    tsconfig.resolve(spec, known_files)
}

fn is_repo_root_relative(path: &Path) -> bool {
    let normalized_str = path.to_string_lossy().replace('\\', "/");
    let mut depth: isize = 0;
    for comp in Path::new(&normalized_str).components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    depth == 0
}

fn resolve_ts_candidate(candidate: &Path, known_files: &BTreeSet<PathBuf>) -> Option<PathBuf> {
    // 1. Exact path hit (e.g. `./foo.ts` or `./foo.js` when `foo.js` exists).
    if known_files.contains(candidate) {
        return Some(candidate.to_path_buf());
    }

    let cand_str = candidate.to_string_lossy();

    // 2. ESM extension remapping: `.js` -> `.ts`/`.tsx`/`.mts`/`.cts`, `.mjs` -> `.mts`, `.cjs` -> `.cts`, `.jsx` -> `.tsx`.
    if let Some((stem_prefix, remap_exts)) = esm_extension_remap(&cand_str) {
        for ext in remap_exts {
            let mapped = PathBuf::from(format!("{stem_prefix}.{ext}"));
            if known_files.contains(&mapped) {
                return Some(mapped);
            }
        }
    } else {
        // 3. Extensionless or dot-in-stem (e.g. `./auth` or `./auth.service` -> `./auth.service.ts`).
        for ext in TS_JS_EXTENSIONS {
            let with_ext = PathBuf::from(format!("{cand_str}.{ext}"));
            if known_files.contains(&with_ext) {
                return Some(with_ext);
            }
        }
    }

    // 4. Directory index resolution (`./utils` -> `./utils/index.{ts,tsx,mts,cts,js,jsx,mjs,cjs}`).
    resolve_dir_index(candidate, known_files)
}

fn resolve_dir_index(dir: &Path, known_files: &BTreeSet<PathBuf>) -> Option<PathBuf> {
    for ext in TS_JS_EXTENSIONS {
        let idx = if dir.as_os_str().is_empty() {
            PathBuf::from(format!("index.{ext}"))
        } else {
            dir.join(format!("index.{ext}"))
        };
        if known_files.contains(&idx) {
            return Some(idx);
        }
    }
    None
}

fn esm_extension_remap(path_str: &str) -> Option<(&str, &'static [&'static str])> {
    let lower = path_str.to_ascii_lowercase();
    if lower.ends_with(".js") {
        Some((
            &path_str[..path_str.len() - 3],
            &["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"],
        ))
    } else if lower.ends_with(".jsx") {
        Some((&path_str[..path_str.len() - 4], &["tsx", "ts", "jsx", "js"]))
    } else if lower.ends_with(".mjs") {
        Some((&path_str[..path_str.len() - 4], &["mts", "ts", "mjs", "js"]))
    } else if lower.ends_with(".cjs") {
        Some((&path_str[..path_str.len() - 4], &["cts", "ts", "cjs", "js"]))
    } else {
        None
    }
}

fn add_naming_convention_matches(
    changed: &Path,
    test_files: &BTreeSet<PathBuf>,
    affected: &mut BTreeSet<PathBuf>,
) {
    let Some(stem) = changed.file_stem().and_then(|s| s.to_str()) else {
        return;
    };
    let stem_lower = stem.to_ascii_lowercase();
    let parent = changed.parent().unwrap_or_else(|| Path::new(""));

    let mut allowed_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    // Same dir (`src/auth.ts` -> `src/auth.test.ts`, `src/auth.spec.ts`)
    allowed_dirs.insert(parent.to_path_buf());
    // Co-located `__tests__` (`src/__tests__/auth.test.ts`)
    allowed_dirs.insert(parent.join("__tests__"));

    // Mirrored test root dirs (`tests/auth.test.ts`, `tests/billing/tax.test.ts`, `tests/src/auth.test.ts`)
    let stripped_parent = strip_source_root_prefix(parent);
    for test_dir in TEST_ROOT_DIRS {
        let base = Path::new(test_dir);
        if stripped_parent.as_os_str().is_empty() {
            allowed_dirs.insert(base.to_path_buf());
        } else {
            allowed_dirs.insert(base.join(&stripped_parent));
        }
        if !parent.as_os_str().is_empty() {
            allowed_dirs.insert(base.join(parent));
        }
    }

    // Monorepo package-local mirrored tests (`packages/api/src/auth.ts` -> `packages/api/tests/auth.test.ts`).
    if let Some((pkg_prefix, after_src)) = split_monorepo_src(parent) {
        for test_dir in TEST_ROOT_DIRS {
            let pkg_test_base = pkg_prefix.join(test_dir);
            if after_src.as_os_str().is_empty() {
                allowed_dirs.insert(pkg_test_base);
            } else {
                allowed_dirs.insert(pkg_test_base.join(&after_src));
            }
        }
    }

    for test_file in test_files {
        let test_parent = test_file.parent().unwrap_or_else(|| Path::new(""));
        if !allowed_dirs.contains(test_parent) {
            continue;
        }
        if test_file_matches_stem(test_file, &stem_lower) {
            affected.insert(test_file.clone());
        }
    }

    // If the changed file is an `index.*` barrel (e.g. `src/utils/index.ts`),
    // also match tests named after its enclosing folder (`src/utils.test.ts`, `tests/utils.test.ts`).
    if stem_lower == "index"
        && let Some(dir_name) = parent.file_name().and_then(|s| s.to_str())
    {
        let dir_lower = dir_name.to_ascii_lowercase();
        let grandparent = parent.parent().unwrap_or_else(|| Path::new(""));
        let mut dir_allowed: BTreeSet<PathBuf> = BTreeSet::new();
        dir_allowed.insert(grandparent.to_path_buf());
        dir_allowed.insert(grandparent.join("__tests__"));
        dir_allowed.insert(parent.join("__tests__"));

        let stripped_gp = strip_source_root_prefix(grandparent);
        for test_dir in TEST_ROOT_DIRS {
            let base = Path::new(test_dir);
            if stripped_gp.as_os_str().is_empty() {
                dir_allowed.insert(base.to_path_buf());
            } else {
                dir_allowed.insert(base.join(&stripped_gp));
            }
        }

        for test_file in test_files {
            let test_parent = test_file.parent().unwrap_or_else(|| Path::new(""));
            if dir_allowed.contains(test_parent) && test_file_matches_stem(test_file, &dir_lower) {
                affected.insert(test_file.clone());
            }
        }
    }
}

fn strip_source_root_prefix(parent: &Path) -> PathBuf {
    let mut comps = parent.components();
    if let Some(Component::Normal(first)) = comps.next()
        && let Some(s) = first.to_str()
        && SOURCE_ROOT_DIRS
            .iter()
            .any(|src| s.eq_ignore_ascii_case(src))
    {
        return comps.as_path().to_path_buf();
    }
    parent.to_path_buf()
}

fn split_monorepo_src(parent: &Path) -> Option<(PathBuf, PathBuf)> {
    let comps: Vec<_> = parent.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        if idx > 0
            && let Component::Normal(seg) = comp
            && seg.to_str().is_some_and(|s| {
                SOURCE_ROOT_DIRS
                    .iter()
                    .any(|src| s.eq_ignore_ascii_case(src))
            })
        {
            let mut prefix = PathBuf::new();
            for c in &comps[..idx] {
                prefix.push(c.as_os_str());
            }
            let mut suffix = PathBuf::new();
            for c in &comps[idx + 1..] {
                suffix.push(c.as_os_str());
            }
            return Some((prefix, suffix));
        }
    }
    None
}

fn test_file_matches_stem(test_file: &Path, stem_lower: &str) -> bool {
    let Some(file_name) = test_file.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = file_name.to_ascii_lowercase();

    // Check `*.test.<ext>` / `*.spec.<ext>` (allowing secondary qualifiers like `pricing.jest.test.ts`).
    for marker in [".test.", ".spec."] {
        if let Some((prefix, _)) = lower.split_once(marker) {
            return prefix == stem_lower
                || prefix
                    .strip_prefix(stem_lower)
                    .is_some_and(|rest| rest.starts_with('.'));
        }
    }

    // Check bare `<stem>.<ext>` inside a test directory (e.g. `src/__tests__/auth.ts`).
    test_file
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case(stem_lower))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_csi_and_osc_sequences() {
        let raw = "\x1b[31mFAIL\x1b[0m tests/auth.test.ts\n\x1b]0;vitest\x07\x1b[1;33mAssertionError: expected true to be false\x1b[0m";
        let clean = strip_ansi(raw);
        assert_eq!(
            clean,
            "FAIL tests/auth.test.ts\nAssertionError: expected true to be false"
        );
    }

    #[test]
    fn extract_failure_summary_skips_experimental_warning_and_picks_signal() {
        let stderr = "(node:9999) ExperimentalWarning: VM Modules is an experimental feature\n(Use `node --trace-warnings ...` to show where the warning was created)\nFAIL tests/pricing.jest.test.ts\n  Expected: 20\n  Received: 0\n";
        let summary = extract_failure_summary("", stderr, Some(1));
        assert!(summary.contains("FAIL tests/pricing.jest.test.ts"));
        assert!(summary.contains("Expected: 20"));
        assert!(!summary.contains("ExperimentalWarning"));
    }

    #[test]
    fn strip_jsonc_handles_comments_trailing_commas_and_urls_in_strings() {
        let jsonc = r#"{
            // top comment
            "compilerOptions": {
                /* block comment */
                "baseUrl": ".",
                "paths": {
                    "@/*": ["src/*"], // trailing comma
                },
            },
            "note": "http://example.com/*not-a-comment*/",
        }"#;
        let stripped = strip_jsonc(jsonc);
        let parsed: Value = serde_json::from_str(&stripped).expect("valid JSON after strip_jsonc");
        assert_eq!(
            parsed["compilerOptions"]["paths"]["@/*"][0].as_str(),
            Some("src/*")
        );
        assert_eq!(
            parsed["note"].as_str(),
            Some("http://example.com/*not-a-comment*/")
        );
    }

    #[test]
    fn ensure_node_option_appends_only_when_missing() {
        assert_eq!(
            ensure_node_option("", "--experimental-vm-modules"),
            Some("--experimental-vm-modules".into())
        );
        assert_eq!(
            ensure_node_option("--max-old-space-size=4096", "--experimental-vm-modules"),
            Some("--max-old-space-size=4096 --experimental-vm-modules".into())
        );
        assert_eq!(
            ensure_node_option(
                "--max-old-space-size=4096 --experimental-vm-modules",
                "--experimental-vm-modules"
            ),
            None
        );
    }

    #[test]
    fn ts_stillborn_detects_swc_and_ts_jest_without_false_positives() {
        let swc_err = "FAIL tests/pricing.jest.test.ts\n  ● Test suite failed to run\n      x Expression expected\n    Caused by:\n        Syntax Error\n      at Object.process (node_modules/@swc/jest/index.js:87:45)\n";
        assert!(is_ts_stillborn_output("", swc_err));

        let ts_jest_err = "FAIL tests/a.test.ts\n  ● Test suite failed to run\n    TSError: ⨯ Unable to compile TypeScript:\n";
        assert!(is_ts_stillborn_output("", ts_jest_err));

        let normal_assertion_fail =
            "FAIL tests/auth.test.ts\n  AssertionError: expected false to be true\n";
        assert!(!is_ts_stillborn_output("", normal_assertion_fail));
    }

    #[test]
    fn tree_sitter_extracts_all_static_import_forms() {
        let src = br#"
            import { a } from './alpha';
            import type { User } from '@/auth';
            import './side-effect.js';
            export { b } from '../beta.mjs';
            export * from './gamma';
            const c = require('./delta');
            async function load() {
                const d = await import('./epsilon');
                const e = await import(`./zeta`);
                const dynamicIgnored = await import(`./skip/${c}`);
                return [d, e, dynamicIgnored];
            }
        "#;
        let mut parsers = TsParsers::new().unwrap();
        let specs: Vec<(String, bool)> = parsers
            .extract_specifiers(Language::TypeScript, src)
            .into_iter()
            .map(|s| (s.specifier, s.is_reexport))
            .collect();
        assert_eq!(
            specs,
            vec![
                ("./alpha".into(), false),
                ("@/auth".into(), false),
                ("./side-effect.js".into(), false),
                ("../beta.mjs".into(), true),
                ("./gamma".into(), true),
                ("./delta".into(), false),
                ("./epsilon".into(), false),
                ("./zeta".into(), false),
            ]
        );
    }
}
