use proofdiff_core::{
    ActivePgids, CoreError, DiffTarget, IsolationPolicy, Language, Mutant, MutantStatus,
    MutationEngineConfig, MutationPlan, MutatorCategory, MutatorId, PriorityTier, ShadowRunContext,
    TestRunner, run_mutation_plan,
};
use proofdiff_ts::runner::map_ts_affected_tests;
use proofdiff_ts::{JestRunner, VitestRunner};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

fn write_file(root: &Path, rel: &str, contents: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, contents).unwrap();
}

#[cfg(unix)]
fn write_executable(root: &Path, rel: &str, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    write_file(root, rel, contents);
    let full = root.join(rel);
    let mut perms = fs::metadata(&full).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&full, perms).unwrap();
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let mut entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.path());
        for entry in entries {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_dir() {
                walk(base, &path, out);
            } else if meta.file_type().is_file() {
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

fn make_mutant(
    id: &str,
    file: &str,
    source: &str,
    needle: &str,
    replacement: &str,
    mutator: MutatorId,
) -> Mutant {
    let edit_start = source
        .find(needle)
        .unwrap_or_else(|| panic!("needle '{needle}' not found in '{file}'"));
    let edit_end = edit_start + needle.len();
    let line = source[..edit_start].bytes().filter(|&b| b == b'\n').count() + 1;
    Mutant {
        id: id.into(),
        fingerprint: format!("fp{id}"),
        file: PathBuf::from(file),
        language: Language::JavaScript,
        hunk_id: 0,
        mutator,
        category: mutator.category(),
        tier: mutator.default_tier(),
        score: mutator.default_tier().score(),
        edit_start,
        edit_end,
        line,
        column: 1,
        end_line: line,
        original: needle.into(),
        replacement: replacement.into(),
        rationale: format!("Mutate `{needle}` -> `{replacement}`"),
    }
}

fn make_plan(selected: Vec<Mutant>) -> MutationPlan {
    let total = selected.len();
    MutationPlan {
        selected,
        total_candidates: total,
        subsumed_count: 0,
        filtered_equivalent: 0,
        dropped_by_cap: 0,
        skipped_files: Vec::new(),
        filtered_skips: Vec::new(),
    }
}

#[test]
fn detect_vitest_configs_and_package_json() {
    let vitest = VitestRunner;
    let jest = JestRunner;

    // Empty repository detects neither.
    let empty = TempDir::new().unwrap();
    assert!(!vitest.detect(empty.path()));
    assert!(!jest.detect(empty.path()));

    // All supported Vitest config filenames.
    for cfg in [
        "vitest.config.ts",
        "vitest.config.js",
        "vitest.config.mts",
        "vitest.config.mjs",
        "vitest.config.cts",
        "vitest.config.cjs",
    ] {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), cfg, "export default {};\n");
        assert!(vitest.detect(dir.path()), "expected detect for {cfg}");
        assert!(!jest.detect(dir.path()), "unexpected jest detect for {cfg}");
    }

    // devDependencies.vitest
    let dev_dep = TempDir::new().unwrap();
    write_file(
        dev_dep.path(),
        "package.json",
        r#"{ "name": "app", "devDependencies": { "vitest": "^3.2.0" } }"#,
    );
    assert!(vitest.detect(dev_dep.path()));
    assert!(!jest.detect(dev_dep.path()));

    // dependencies.vitest
    let dep = TempDir::new().unwrap();
    write_file(
        dep.path(),
        "package.json",
        r#"{ "name": "app", "dependencies": { "vitest": "^3.2.0" } }"#,
    );
    assert!(vitest.detect(dep.path()));
    assert!(!jest.detect(dep.path()));

    // scripts.test referencing vitest
    let script_ref = TempDir::new().unwrap();
    write_file(
        script_ref.path(),
        "package.json",
        r#"{ "name": "app", "scripts": { "test": "NODE_ENV=test vitest run" } }"#,
    );
    assert!(vitest.detect(script_ref.path()));
    assert!(!jest.detect(script_ref.path()));

    // Non-vitest script and malformed package.json must not match or panic.
    let other_script = TempDir::new().unwrap();
    write_file(
        other_script.path(),
        "package.json",
        r#"{ "name": "app", "scripts": { "test": "node --test" } }"#,
    );
    assert!(!vitest.detect(other_script.path()));
    assert!(!jest.detect(other_script.path()));

    let broken = TempDir::new().unwrap();
    write_file(broken.path(), "package.json", "{ broken json");
    assert!(!vitest.detect(broken.path()));
    assert!(!jest.detect(broken.path()));
}

#[test]
fn detect_jest_configs_and_package_json() {
    let vitest = VitestRunner;
    let jest = JestRunner;

    for cfg in [
        "jest.config.ts",
        "jest.config.js",
        "jest.config.mts",
        "jest.config.mjs",
        "jest.config.cts",
        "jest.config.cjs",
        "jest.config.json",
    ] {
        let dir = TempDir::new().unwrap();
        write_file(dir.path(), cfg, "{}\n");
        assert!(jest.detect(dir.path()), "expected detect for {cfg}");
        assert!(
            !vitest.detect(dir.path()),
            "unexpected vitest detect for {cfg}"
        );
    }

    // package.json top-level "jest" config key
    let inline_cfg = TempDir::new().unwrap();
    write_file(
        inline_cfg.path(),
        "package.json",
        r#"{ "name": "app", "jest": { "testEnvironment": "node" } }"#,
    );
    assert!(jest.detect(inline_cfg.path()));
    assert!(!vitest.detect(inline_cfg.path()));

    // devDependencies.jest
    let dev_dep = TempDir::new().unwrap();
    write_file(
        dev_dep.path(),
        "package.json",
        r#"{ "name": "app", "devDependencies": { "jest": "^30.0.0" } }"#,
    );
    assert!(jest.detect(dev_dep.path()));
    assert!(!vitest.detect(dev_dep.path()));

    // dependencies.jest
    let dep = TempDir::new().unwrap();
    write_file(
        dep.path(),
        "package.json",
        r#"{ "name": "app", "dependencies": { "jest": "^30.0.0" } }"#,
    );
    assert!(jest.detect(dep.path()));
    assert!(!vitest.detect(dep.path()));
}

#[test]
fn map_affected_tests_covers_direct_esm_two_hop_alias_naming_and_blocks_false_positives() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();

    write_file(
        root,
        "tsconfig.json",
        r#"{
          // Path alias configuration with JSONC comments and trailing commas
          "compilerOptions": {
            "baseUrl": ".",
            "paths": {
              "@/*": ["src/*"],
            },
          },
        }"#,
    );

    // Core source files
    write_file(
        root,
        "src/auth.ts",
        "export function login(ok: boolean) { return ok; }\n",
    );
    // 1-hop helper using ESM `.js` -> `.ts` re-export
    write_file(
        root,
        "src/service.ts",
        "export { login } from './auth.js';\n",
    );
    // 2-hop helper (tests importing this are 3 hops away from `src/auth.ts`)
    write_file(
        root,
        "src/controller.ts",
        "import { login } from './service';\nexport const run = () => login(true);\n",
    );
    // Unrelated source
    write_file(root, "src/billing.ts", "export const charge = () => 1;\n");
    // Directory index barrel
    write_file(
        root,
        "src/utils/index.ts",
        "export const slug = (s: string) => s;\n",
    );
    // Type stub (must never be treated as test)
    write_file(root, "src/auth.test.d.ts", "export type T = string;\n");

    // Affected tests via import graph:
    // 1. Direct relative import
    write_file(
        root,
        "tests/direct.test.ts",
        "import { login } from '../src/auth';\nconsole.log(login(true));\n",
    );
    // 2. Direct ESM `.js` -> `.ts` import
    write_file(
        root,
        "tests/esm_ext.test.ts",
        "import { login } from '../src/auth.js';\nconsole.log(login(true));\n",
    );
    // 3. `tsconfig.json` `@/*` alias import
    write_file(
        root,
        "tests/alias.test.ts",
        "import { login } from '@/auth';\nconsole.log(login(true));\n",
    );
    // 4. 2-hop transitive import (`tests/two_hop.test.ts` -> `src/service.ts` -> `src/auth.ts`)
    write_file(
        root,
        "tests/two_hop.test.ts",
        "import { login } from '../src/service';\nconsole.log(login(true));\n",
    );
    // 5. CommonJS `require()`
    write_file(
        root,
        "tests/cjs_require.test.js",
        "const { login } = require('../src/auth');\nconsole.log(login(true));\n",
    );
    // 6. Dynamic `import()`
    write_file(
        root,
        "tests/dynamic_import.test.mjs",
        "export async function t() { const m = await import('../src/auth.js'); return m.login(true); }\n",
    );

    // Affected tests via naming-convention fallback (no imports):
    write_file(root, "src/auth.spec.ts", "export {};\n");
    write_file(root, "src/__tests__/auth.test.ts", "export {};\n");
    write_file(root, "tests/auth.test.ts", "export {};\n");

    // Anti-false-positive tests that MUST NOT be mapped for `src/auth.ts`:
    // - 3-hop test (`three_hop` -> `controller` -> `service` -> `auth`)
    write_file(
        root,
        "tests/three_hop.test.ts",
        "import { run } from '../src/controller';\nconsole.log(run());\n",
    );
    // - Unrelated test importing `billing.ts`
    write_file(
        root,
        "tests/billing.test.ts",
        "import { charge } from '../src/billing';\nconsole.log(charge());\n",
    );
    // - Similar filename prefix without dot boundary (`authorization.test.ts` vs `auth.ts`)
    write_file(root, "tests/authorization.test.ts", "export {};\n");
    // - Directory barrel test (only affects `src/utils/index.ts`, not `src/auth.ts`)
    write_file(
        root,
        "tests/utils_barrel.test.ts",
        "import { slug } from '../src/utils';\nconsole.log(slug('x'));\n",
    );
    // - Ignored directories (`node_modules`, `dist`, `build`)
    write_file(
        root,
        "node_modules/pkg/auth.test.ts",
        "import { login } from '../../src/auth';\n",
    );
    write_file(
        root,
        "dist/auth.test.ts",
        "import { login } from '../src/auth';\n",
    );

    let expected = vec![
        PathBuf::from("src/__tests__/auth.test.ts"),
        PathBuf::from("src/auth.spec.ts"),
        PathBuf::from("tests/alias.test.ts"),
        PathBuf::from("tests/auth.test.ts"),
        PathBuf::from("tests/cjs_require.test.js"),
        PathBuf::from("tests/direct.test.ts"),
        PathBuf::from("tests/dynamic_import.test.mjs"),
        PathBuf::from("tests/esm_ext.test.ts"),
        PathBuf::from("tests/two_hop.test.ts"),
    ];

    let mapped_fn = map_ts_affected_tests(root, &[PathBuf::from("src/auth.ts")]).unwrap();
    let mapped_vitest = VitestRunner
        .map_affected_tests(root, &[PathBuf::from("src/auth.ts")])
        .unwrap();
    let mapped_jest = JestRunner
        .map_affected_tests(root, &[PathBuf::from("src/auth.ts")])
        .unwrap();

    assert_eq!(mapped_fn, expected);
    assert_eq!(mapped_vitest, expected);
    assert_eq!(mapped_jest, expected);

    // Verify directory index resolution (`../src/utils` -> `src/utils/index.ts`).
    let mapped_utils = map_ts_affected_tests(root, &[PathBuf::from("src/utils/index.ts")]).unwrap();
    assert_eq!(
        mapped_utils,
        vec![PathBuf::from("tests/utils_barrel.test.ts")]
    );
}

#[cfg(unix)]
#[test]
fn vitest_runner_e2e_hermetic_kill_survive_timeout_compile_error_and_zero_writes() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();

    write_file(root, "vitest.config.ts", "export default {};\n");
    write_file(
        root,
        "package.json",
        r#"{ "name": "hermetic-vitest", "type": "module", "devDependencies": { "vitest": "^3.2.0" } }"#,
    );
    // Sentinel inside `orig_root/node_modules/.vite` to prove ShadowPool prevents cache leaks!
    write_file(root, "node_modules/.vite/sentinel.txt", "untouched-orig");

    let policy_src = r#"export function evaluateAccess(role, attempts) {
  if (role === 'admin' && attempts < 5) {
    return true;
  }
  return false;
}

export function coveredTheater(score) {
  if (score > 10) {
    return 'high';
  }
  return 'low';
}

export function boundedLoop(limit) {
  let count = 0;
  while (count < limit) {
    count += 1;
  }
  return count;
}
"#;
    write_file(root, "src/policy.mjs", policy_src);

    // Real test file executed by the hermetic Node stub inside `shadow_root`.
    write_file(
        root,
        "tests/policy.test.mjs",
        r#"import assert from 'node:assert/strict';
import { evaluateAccess, coveredTheater, boundedLoop } from '../src/policy.mjs';

assert.equal(evaluateAccess('admin', 4), true, 'active admin below attempt limit should pass');
assert.equal(evaluateAccess('guest', 1), false, 'guest must be denied');

// Coverage Theater: executes `coveredTheater` without asserting its return value!
coveredTheater(20);

assert.equal(boundedLoop(3), 3, 'bounded loop must count up to limit');
"#,
    );

    // Hermetic executable Vitest stub that verifies exact M0 flags, env vars, writes a `.vite`
    // cache inside shadow cwd, and actually imports/executes the mutated module inside `shadow_root`.
    let vitest_stub = r#"#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const args = process.argv.slice(2);
const expectedPrefix = ['run', '--pool=threads', '--bail=1', '--no-file-parallelism', '--no-cache'];
for (let i = 0; i < expectedPrefix.length; i++) {
  if (args[i] !== expectedPrefix[i]) {
    console.error(`Unexpected vitest arg[${i}]: got ${args[i]}, expected ${expectedPrefix[i]}`);
    process.exit(2);
  }
}
if (process.env.CI !== 'true' || process.env.NO_COLOR !== '1' || process.env.FORCE_COLOR !== '0') {
  console.error('Missing deterministic CI/NO_COLOR/FORCE_COLOR env vars');
  process.exit(2);
}

// Simulate Vitest writing a `.vite` cache artifact relative to cwd (`shadow_root`).
const cacheDir = path.join(process.cwd(), 'node_modules', '.vite', 'vitest');
fs.mkdirSync(cacheDir, { recursive: true });
fs.writeFileSync(path.join(cacheDir, 'run.json'), '{"cached":true}\n');

const testFiles = args.slice(expectedPrefix.length);
if (testFiles.length === 0) {
  console.error('No test files passed to vitest');
  process.exit(2);
}

try {
  for (const rel of testFiles) {
    const abs = path.resolve(process.cwd(), rel);
    await import(pathToFileURL(abs).href);
  }
  console.log('✓ ' + testFiles.join(', '));
  process.exit(0);
} catch (err) {
  const msg = err && err.stack ? err.stack : String(err);
  // Emit ANSI colors intentionally to verify ProofDiff strips ANSI in failure summaries.
  console.error(`\x1b[31mFAIL\x1b[0m ${testFiles[0]}`);
  console.error(`\x1b[31m${msg}\x1b[0m`);
  process.exit(1);
}
"#;
    write_executable(root, "node_modules/.bin/vitest", vitest_stub);

    let orig_snapshot_before = snapshot_tree(root);

    let m_killed = make_mutant(
        "M01",
        "src/policy.mjs",
        policy_src,
        "===",
        "!==",
        MutatorId::EqFlip,
    );
    let m_survived = make_mutant(
        "M02",
        "src/policy.mjs",
        policy_src,
        "score > 10",
        "true",
        MutatorId::CfTrue,
    );
    let m_timeout = make_mutant(
        "M03",
        "src/policy.mjs",
        policy_src,
        "count += 1",
        "count += 0",
        MutatorId::ArithFlip,
    );
    let m_compile_err = make_mutant(
        "M04",
        "src/policy.mjs",
        policy_src,
        "return false;",
        "return false ???;",
        MutatorId::RetBool,
    );

    let plan = make_plan(vec![m_killed, m_survived, m_timeout, m_compile_err]);
    let config = MutationEngineConfig {
        isolation: IsolationPolicy {
            max_workers: 2,
            min_timeout_ms: 450,
            kill_grace_ms: 100,
            ..IsolationPolicy::default()
        },
        ..MutationEngineConfig::default()
    };

    let report = run_mutation_plan(
        root,
        &DiffTarget::WorkingTree,
        plan,
        &BTreeMap::new(),
        &[&VitestRunner],
        &config,
    )
    .expect("run_mutation_plan should succeed");

    assert_eq!(report.runners_used, vec!["vitest"]);
    assert_eq!(report.killed, 1);
    assert_eq!(report.survived, 1);
    assert_eq!(report.timeout, 1);
    assert_eq!(report.compile_error, 1);
    assert_eq!(report.no_coverage, 0);
    // Score excludes `compile_error`: (1 killed + 1 timeout) / (1 + 1 + 1) = 66.7%.
    assert_eq!(report.diff_mutation_score_pct, Some(66.7));

    assert_eq!(report.results.len(), 4);
    assert_eq!(report.results[0].status, MutantStatus::Killed);
    assert!(
        !report.results[0].detail.contains('\x1b'),
        "failure summary must strip ANSI escape codes: {}",
        report.results[0].detail
    );
    assert!(
        report.results[0].detail.contains("FAIL")
            || report.results[0].detail.contains("AssertionError"),
        "expected meaningful failure summary, got: {}",
        report.results[0].detail
    );
    assert_eq!(report.results[1].status, MutantStatus::Survived);
    assert_eq!(report.results[2].status, MutantStatus::Timeout);
    assert_eq!(report.results[3].status, MutantStatus::CompileError);

    // ZERO WRITES invariant: original repository and `orig_root/node_modules/.vite` untouched!
    let orig_snapshot_after = snapshot_tree(root);
    assert_eq!(
        orig_snapshot_before, orig_snapshot_after,
        "orig_root must remain bit-for-bit untouched after shadow mutation execution"
    );
    assert!(!root.join("node_modules/.vite/vitest/run.json").exists());
}

#[cfg(unix)]
#[test]
fn jest_runner_e2e_hermetic_esm_vm_modules_and_cache_isolation() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();

    write_file(root, "jest.config.mjs", "export default {};\n");
    write_file(
        root,
        "package.json",
        r#"{ "name": "hermetic-jest", "type": "module", "devDependencies": { "jest": "^30.0.0" } }"#,
    );

    let math_src = r#"export function addDiscount(price, qty) {
  if (qty >= 10) {
    return price * 0.8;
  }
  return price;
}

export function telemetryTag(x) {
  if (x > 0) {
    return 'pos';
  }
  return 'non-pos';
}
"#;
    write_file(root, "src/math.mjs", math_src);
    write_file(
        root,
        "tests/math.test.mjs",
        r#"import assert from 'node:assert/strict';
import { addDiscount, telemetryTag } from '../src/math.mjs';

assert.equal(addDiscount(100, 10), 80);
assert.equal(addDiscount(100, 9), 100);
telemetryTag(5);
"#,
    );

    let jest_stub = r#"#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const args = process.argv.slice(2);
if (args[0] !== '--runInBand' || args[1] !== '--bail' || args[2] !== '--watchman=false' || args[3] !== '--cacheDirectory') {
  console.error('Unexpected jest flags:', JSON.stringify(args));
  process.exit(2);
}
const cacheDir = args[4];
if (!cacheDir || !cacheDir.startsWith(process.cwd()) || !cacheDir.endsWith('.jest-cache')) {
  console.error('Jest cacheDirectory must reside inside shadow_root/.jest-cache, got:', cacheDir);
  process.exit(2);
}
if (args[5] !== '--runTestsByPath' || args[6] !== '--') {
  console.error('Expected `--runTestsByPath --` before test files, got:', args.slice(5, 7));
  process.exit(2);
}
const nodeOpts = process.env.NODE_OPTIONS || '';
if (!nodeOpts.split(/\s+/).includes('--experimental-vm-modules')) {
  console.error('Expected NODE_OPTIONS to contain --experimental-vm-modules for ESM package, got:', nodeOpts);
  process.exit(2);
}
if (process.env.CI !== 'true' || process.env.NO_COLOR !== '1' || process.env.FORCE_COLOR !== '0') {
  console.error('Missing deterministic CI/NO_COLOR/FORCE_COLOR env vars');
  process.exit(2);
}

// Write into shadow `--cacheDirectory` and emit Node's ESM ExperimentalWarning on stderr.
fs.mkdirSync(cacheDir, { recursive: true });
fs.writeFileSync(path.join(cacheDir, 'cache.json'), '{"ok":true}\n');
console.error('(node:12345) ExperimentalWarning: VM Modules is an experimental feature');

const testFiles = args.slice(7);
try {
  for (const rel of testFiles) {
    const abs = path.resolve(process.cwd(), rel);
    await import(pathToFileURL(abs).href);
  }
  process.exit(0);
} catch (err) {
  console.error(`FAIL ${testFiles[0]}`);
  console.error(err && err.message ? `AssertionError: ${err.message}` : String(err));
  process.exit(1);
}
"#;
    write_executable(root, "node_modules/.bin/jest", jest_stub);

    let orig_snapshot_before = snapshot_tree(root);

    let m_killed = make_mutant(
        "M01",
        "src/math.mjs",
        math_src,
        ">=",
        ">",
        MutatorId::Boundary,
    );
    let m_survived = make_mutant(
        "M02",
        "src/math.mjs",
        math_src,
        "x > 0",
        "false",
        MutatorId::CfFalse,
    );
    let plan = make_plan(vec![m_killed, m_survived]);
    let config = MutationEngineConfig {
        isolation: IsolationPolicy {
            max_workers: 2,
            min_timeout_ms: 2_000,
            kill_grace_ms: 150,
            ..IsolationPolicy::default()
        },
        ..MutationEngineConfig::default()
    };

    let report = run_mutation_plan(
        root,
        &DiffTarget::WorkingTree,
        plan,
        &BTreeMap::new(),
        &[&JestRunner],
        &config,
    )
    .expect("jest mutation run should succeed");

    assert_eq!(report.runners_used, vec!["jest"]);
    assert_eq!(report.killed, 1);
    assert_eq!(report.survived, 1);
    assert_eq!(report.diff_mutation_score_pct, Some(50.0));
    assert!(!report.results[0].detail.contains("ExperimentalWarning"));

    // Verify ZERO writes to `orig_root` (no `.jest-cache` created in original repo!).
    assert!(!root.join(".jest-cache").exists());
    assert_eq!(orig_snapshot_before, snapshot_tree(root));
}

#[cfg(unix)]
#[test]
fn baseline_failure_returns_baseline_tests_failed_error() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();

    write_file(root, "vitest.config.ts", "export default {};\n");
    write_file(
        root,
        "package.json",
        r#"{ "name": "bad-base", "type": "module" }"#,
    );
    let src = "export const isOk = (x) => x === 1;\n";
    write_file(root, "src/ok.mjs", src);
    write_file(
        root,
        "tests/ok.test.mjs",
        "import assert from 'node:assert/strict';\nimport { isOk } from '../src/ok.mjs';\nassert.equal(isOk(1), false);\n",
    );
    write_executable(
        root,
        "node_modules/.bin/vitest",
        r#"#!/usr/bin/env node
import path from 'node:path';
import { pathToFileURL } from 'node:url';
const testFile = process.argv[process.argv.length - 1];
try {
  await import(pathToFileURL(path.resolve(process.cwd(), testFile)).href);
  process.exit(0);
} catch (err) {
  console.error(`FAIL ${testFile}`);
  console.error(err.message);
  process.exit(1);
}
"#,
    );

    let m = Mutant {
        id: "M01".into(),
        fingerprint: "fp1".into(),
        file: PathBuf::from("src/ok.mjs"),
        language: Language::JavaScript,
        hunk_id: 0,
        mutator: MutatorId::EqFlip,
        category: MutatorCategory::Equality,
        tier: PriorityTier::P0,
        score: 300,
        edit_start: src.find("===").unwrap(),
        edit_end: src.find("===").unwrap() + 3,
        line: 1,
        column: 30,
        end_line: 1,
        original: "===".into(),
        replacement: "!==".into(),
        rationale: "flip".into(),
    };
    let err = run_mutation_plan(
        root,
        &DiffTarget::WorkingTree,
        make_plan(vec![m]),
        &BTreeMap::new(),
        &[&VitestRunner],
        &MutationEngineConfig::default(),
    )
    .expect_err("failing baseline must return BaselineTestsFailed");

    match err {
        CoreError::BaselineTestsFailed { runner, summary } => {
            assert_eq!(runner, "vitest");
            assert!(
                summary.contains("FAIL") || summary.contains("ok.test.mjs"),
                "unexpected baseline failure summary: {summary}"
            );
        }
        other => panic!("expected BaselineTestsFailed, got {other:?}"),
    }
}

#[test]
fn missing_runner_binary_returns_runner_error() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();
    write_file(root, "vitest.config.ts", "export default {};\n");
    write_file(root, "jest.config.js", "module.exports = {};\n");

    let pgids = ActivePgids::new();
    let tests = vec![PathBuf::from("tests/sample.test.ts")];
    let ctx = ShadowRunContext {
        orig_root: root,
        shadow_root: root,
        tests: &tests,
        timeout: Duration::from_secs(5),
        kill_grace_ms: 100,
        active_pgids: &pgids,
    };

    let v_err = VitestRunner.run_tests(&ctx).unwrap_err();
    assert!(matches!(v_err, CoreError::RunnerError { ref runner, .. } if runner == "vitest"));

    let j_err = JestRunner.run_tests(&ctx).unwrap_err();
    assert!(matches!(j_err, CoreError::RunnerError { ref runner, .. } if runner == "jest"));
}

#[cfg(unix)]
#[test]
fn vitest_appends_single_thread_workaround_only_for_multi_file_v3() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();

    write_file(root, "vitest.config.ts", "export default {};\n");
    write_file(
        root,
        "node_modules/vitest/package.json",
        r#"{ "name": "vitest", "version": "3.2.7" }"#,
    );
    write_executable(
        root,
        "node_modules/.bin/vitest",
        r#"#!/usr/bin/env node
const args = process.argv.slice(2);
const testCount = args.filter((a) => a.startsWith('tests/')).length;
const hasSingle = args.includes('--poolOptions.threads.singleThread');
if (testCount > 1 && !hasSingle) {
  console.error('Missing --poolOptions.threads.singleThread for multi-file Vitest 3.x');
  process.exit(1);
}
if (testCount === 1 && hasSingle) {
  console.error('Unexpected --poolOptions.threads.singleThread for single-file run');
  process.exit(1);
}
process.exit(0);
"#,
    );

    let pgids = ActivePgids::new();

    // 2+ tests on Vitest 3.x -> must include `--poolOptions.threads.singleThread`.
    let two_tests = vec![
        PathBuf::from("tests/a.test.ts"),
        PathBuf::from("tests/b.test.ts"),
    ];
    let outcome_v3_multi = VitestRunner
        .run_tests(&ShadowRunContext {
            orig_root: root,
            shadow_root: root,
            tests: &two_tests,
            timeout: Duration::from_secs(5),
            kill_grace_ms: 100,
            active_pgids: &pgids,
        })
        .unwrap();
    assert_eq!(outcome_v3_multi.status, MutantStatus::Survived);

    // 1 test on Vitest 3.x -> must NOT append `--poolOptions.threads.singleThread`.
    let one_test = vec![PathBuf::from("tests/a.test.ts")];
    let outcome_v3_single = VitestRunner
        .run_tests(&ShadowRunContext {
            orig_root: root,
            shadow_root: root,
            tests: &one_test,
            timeout: Duration::from_secs(5),
            kill_grace_ms: 100,
            active_pgids: &pgids,
        })
        .unwrap();
    assert_eq!(outcome_v3_single.status, MutantStatus::Survived);

    // 2+ tests on Vitest 4.x -> must NOT append deprecated `--poolOptions.threads.singleThread`.
    write_file(
        root,
        "node_modules/vitest/package.json",
        r#"{ "name": "vitest", "version": "4.0.0" }"#,
    );
    write_executable(
        root,
        "node_modules/.bin/vitest",
        r#"#!/usr/bin/env node
if (process.argv.includes('--poolOptions.threads.singleThread')) {
  console.error('Must not pass deprecated --poolOptions to Vitest 4.x');
  process.exit(1);
}
process.exit(0);
"#,
    );
    let outcome_v4_multi = VitestRunner
        .run_tests(&ShadowRunContext {
            orig_root: root,
            shadow_root: root,
            tests: &two_tests,
            timeout: Duration::from_secs(5),
            kill_grace_ms: 100,
            active_pgids: &pgids,
        })
        .unwrap();
    assert_eq!(outcome_v4_multi.status, MutantStatus::Survived);
}

#[cfg(unix)]
#[test]
fn redteam_ts_option_injection_tsconfig_extends_confinement_and_migrated_repo() {
    // 1. H3 + D07: In-repo tsconfig `extends` works, while `../outside.tsconfig.json` is rejected.
    let parent_sandbox = TempDir::new().unwrap();
    let repo_dir = parent_sandbox.path().join("repo");
    fs::create_dir_all(&repo_dir).unwrap();

    // External tsconfig outside repo_dir that MUST NOT be read!
    write_file(
        parent_sandbox.path(),
        "outside.tsconfig.json",
        r#"{ "compilerOptions": { "paths": { "@leaked/*": ["src/*"] } } }"#,
    );
    write_file(
        &repo_dir,
        "tsconfig.base.json",
        r#"{ "compilerOptions": { "paths": { "@base/*": ["src/*"] } } }"#,
    );
    write_file(
        &repo_dir,
        "tsconfig.json",
        r#"{ "extends": "./tsconfig.base.json" }"#,
    );
    write_file(&repo_dir, "src/core.ts", "export const x = 1;\n");
    write_file(
        &repo_dir,
        "tests/inherited_alias_suite.test.ts",
        "import { x } from '@base/core';\nexport const ok = x;\n",
    );
    let mapped_in_repo = VitestRunner
        .map_affected_tests(&repo_dir, &[PathBuf::from("src/core.ts")])
        .unwrap();
    assert_eq!(
        mapped_in_repo,
        vec![PathBuf::from("tests/inherited_alias_suite.test.ts")]
    );

    // Now try extending outside repo_dir -> `@leaked/core` MUST NOT resolve!
    write_file(
        &repo_dir,
        "tsconfig.json",
        r#"{ "extends": "../outside.tsconfig.json" }"#,
    );
    write_file(
        &repo_dir,
        "tests/leaked.test.ts",
        "import { x } from '@leaked/core';\nexport const ok = x;\n",
    );
    let mapped_leaked = VitestRunner
        .map_affected_tests(&repo_dir, &[PathBuf::from("src/core.ts")])
        .unwrap();
    assert!(
        !mapped_leaked.contains(&PathBuf::from("tests/leaked.test.ts")),
        "tsconfig extends outside repo_root must be blocked"
    );

    // 2. C1: Leading-`-` test filename must be prefixed with `./` so Vitest cannot parse it as a flag.
    write_file(&repo_dir, "vitest.config.ts", "export default {};\n");
    write_executable(
        &repo_dir,
        "node_modules/.bin/vitest",
        r#"#!/usr/bin/env node
const last = process.argv[process.argv.length - 1];
if (last !== './--config=evil.test.js') {
  console.error('Expected ./ prefix on leading-dash test file, got:', last);
  process.exit(1);
}
process.exit(0);
"#,
    );
    let pgids = ActivePgids::new();
    let res = VitestRunner
        .run_tests(&ShadowRunContext {
            orig_root: &repo_dir,
            shadow_root: &repo_dir,
            tests: &[PathBuf::from("--config=evil.test.js")],
            timeout: Duration::from_secs(5),
            kill_grace_ms: 100,
            active_pgids: &pgids,
        })
        .unwrap();
    assert_eq!(res.status, MutantStatus::Survived);

    // 3. H2: Migrated repo with stale `"jest"` devDep + installed `vitest` binary -> Vitest detected, Jest skipped.
    write_file(
        &repo_dir,
        "package.json",
        r#"{ "scripts": { "test": "vitest run" }, "devDependencies": { "vitest": "^3.2.0", "jest": "^29.0.0" } }"#,
    );
    assert!(VitestRunner.detect(&repo_dir));
    assert!(!JestRunner.detect(&repo_dir));
}

#[test]
fn map_affected_tests_traverses_chained_barrel_reexports_without_expanding_regular_hops() {
    let repo = TempDir::new().unwrap();
    let root = repo.path();

    // Core implementation module (like `immer/src/core/proxy.ts`)
    write_file(
        root,
        "src/core/proxy.ts",
        "export function createProxy(x: number) { return x > 0 ? x : 0; }\n",
    );
    // Barrel 1: internal re-export hub
    write_file(root, "src/internal.ts", "export * from './core/proxy';\n");
    // Barrel 2: public API entrypoint that both imports and re-exports from `internal.ts`
    write_file(
        root,
        "src/immer.ts",
        "import { createProxy } from './internal';\nexport { createProxy } from './internal';\nexport const produce = (n: number) => createProxy(n);\n",
    );
    // Non-barrel 2-hop implementation chain
    write_file(
        root,
        "src/service.ts",
        "import { createProxy } from './core/proxy';\nexport const runService = () => createProxy(1);\n",
    );
    write_file(
        root,
        "src/controller.ts",
        "import { runService } from './service';\nexport const handle = () => runService();\n",
    );

    // Test importing through chained barrel re-exports (3 edges, 2 chained re-exports + 1 import) -> MUST map!
    write_file(
        root,
        "__tests__/regressions.test.ts",
        "import { produce } from '../src/immer';\nconsole.log(produce(1));\n",
    );
    // Test 3 regular hops away (`test -> controller -> service -> proxy`) -> MUST stay blocked!
    write_file(
        root,
        "__tests__/distant.test.ts",
        "import { handle } from '../src/controller';\nconsole.log(handle());\n",
    );

    let mapped = map_ts_affected_tests(root, &[PathBuf::from("src/core/proxy.ts")]).unwrap();
    assert_eq!(mapped, vec![PathBuf::from("__tests__/regressions.test.ts")]);
}
