use proofdiff_core::{MutationRunReport, SmellKind, SmellScanReport};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    git(tmp.path(), &["init", "-b", "main"]);
    git(tmp.path(), &["config", "user.email", "ci@proofdiff.dev"]);
    git(tmp.path(), &["config", "user.name", "ProofDiff E2E"]);
    tmp
}

fn snapshot_repo_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_name() == ".git" || entry.file_name() == ".venv" {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_dir() {
                walk(base, &path, out);
            } else if meta.file_type().is_file() {
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                let bytes = fs::read(&path).unwrap();
                out.insert(rel, Sha256::digest(&bytes).to_vec());
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

#[test]
fn cli_scan_run_proof_card_and_mcp_stdio_end_to_end_ts_coverage_theater() {
    let tmp = init_repo();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("node_modules/.bin")).unwrap();

    fs::write(
        root.join("package.json"),
        r#"{"name":"theater-demo","type":"module","devDependencies":{"vitest":"^3.2.0"}}"#,
    )
    .unwrap();
    fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();

    // Hermetic Node-based vitest shim that actually imports and runs the mutated JS inside shadow_root!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let shim = root.join("node_modules/.bin/vitest");
        fs::write(
            &shim,
            r#"#!/usr/bin/env node
import path from "node:path";
import { pathToFileURL } from "node:url";

const args = process.argv.slice(2);
const testFiles = args.filter((a) => !a.startsWith("-") && a !== "run");
for (const tf of testFiles) {
  const mod = await import(pathToFileURL(path.resolve(process.cwd(), tf)).href);
  if (typeof mod.runTests === "function") {
    await mod.runTests();
  }
}
"#,
        )
        .unwrap();
        let mut perms = fs::metadata(&shim).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&shim, perms).unwrap();
    }

    fs::write(
        root.join("src/discount.js"),
        "export function applyDiscount(amount) {\n  return amount;\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/discount.test.js"),
        "import assert from 'node:assert/strict';\nimport { applyDiscount } from './discount.js';\nexport function runTests() {\n  assert.equal(applyDiscount(50), 50);\n}\n",
    )
    .unwrap();

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "base"]);

    // Simulate an AI PR with "Coverage Theater" (executes the `amount >= 100` branch for 150,
    // never tests the boundary `100`, AND includes a tautological test + silent catch!).
    fs::write(
        root.join("src/discount.js"),
        r#"export function applyDiscount(amount) {
  try {
    if (amount >= 100) {
      return amount - 20;
    }
    return amount;
  } catch (e) {}
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/discount.test.js"),
        r#"import assert from 'node:assert/strict';
import { applyDiscount } from './discount.js';
export function runTests() {
  assert.equal(applyDiscount(50), 50);
  assert.equal(applyDiscount(150), 130);
}
function it(_name, fn) { fn(); }
function expect(v) { return { toBe(o) { assert.equal(v, o); } }; }
it("tautology slop", () => {
  expect(true).toBe(true);
});
"#,
    )
    .unwrap();

    let before = snapshot_repo_files(root);
    let bin = env!("CARGO_BIN_EXE_proofdiff");

    // 1. `proofdiff scan --json` (<100ms AI Smell Scanner)
    let scan_out = Command::new(bin)
        .args(["scan", "--repo", root.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert!(
        scan_out.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&scan_out.stderr)
    );
    let scan_report: SmellScanReport = serde_json::from_slice(&scan_out.stdout).unwrap();
    assert!(
        scan_report
            .findings
            .iter()
            .any(|f| f.kind == SmellKind::SilentCatchBlock),
        "must detect silent catch block in discount.js"
    );
    assert!(
        scan_report
            .findings
            .iter()
            .any(|f| f.kind == SmellKind::TautologicalAssertion),
        "must detect expect(true).toBe(true) in discount.test.js"
    );

    // 2. `proofdiff run --json-out ... --proof-card-out ...`
    let out_dir = TempDir::new().unwrap();
    let json_path = out_dir.path().join("report.json");
    let card_path = out_dir.path().join("card.md");

    let run_out = Command::new(bin)
        .args([
            "run",
            "--repo",
            root.to_str().unwrap(),
            "--max-mutants",
            "15",
            "--spec-ref",
            "ISSUE-42",
            "--json-out",
            json_path.to_str().unwrap(),
            "--proof-card-out",
            card_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "run failed: {}\n{}",
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );

    let run_report: MutationRunReport =
        serde_json::from_slice(&fs::read(&json_path).unwrap()).unwrap();
    assert_eq!(run_report.runners_used, vec!["vitest"]);
    assert!(run_report.killed >= 2, "must kill real logic mutations");
    assert!(
        run_report.survived >= 1,
        "boundary `>=` -> `>` must SURVIVE because 100 was never tested (Coverage Theater!)"
    );
    assert!(
        run_report.results.iter().any(|r| r.mutant.original == ">="
            && r.mutant.replacement == ">"
            && r.status == proofdiff_core::MutantStatus::Survived),
        "exact boundary survivor >= -> > must be surfaced"
    );

    let card_md = fs::read_to_string(&card_path).unwrap();
    assert!(card_md.contains("<!-- proofdiff-pr-proof-card -->"));
    assert!(card_md.contains("ISSUE-42"));
    assert!(card_md.contains("Diff Mutation Score"));
    assert!(
        card_md.contains("SILENT_CATCH_BLOCK")
            || card_md.contains("SilentCatchBlock")
            || card_md.contains("silent_catch_block")
    );

    // 3. `proofdiff mcp` live JSON-RPC 2.0 stdio subprocess round-trip!
    let mut child = Command::new(bin)
        .args(["mcp", "--repo", root.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2024-11-05"}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
        )
        .unwrap();
        writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list"}}"#).unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{{"name":"scan_diff_smells","arguments":{{"mode":"working_tree"}}}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{{"name":"mutate_diff","arguments":{{"mode":"working_tree","max_mutants":15}}}}}}"#
        )
        .unwrap();
    }
    let mcp_out = child.wait_with_output().unwrap();
    assert!(
        mcp_out.status.success(),
        "mcp stderr: {}",
        String::from_utf8_lossy(&mcp_out.stderr)
    );
    let stdout_str = String::from_utf8(mcp_out.stdout).unwrap();
    let responses: Vec<serde_json::Value> = stdout_str
        .lines()
        .map(|l| serde_json::from_str(l).expect("each MCP stdout line must be valid JSON"))
        .collect();
    // 4 requests (notification emits 0 responses!)
    assert_eq!(responses.len(), 4);
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "proofdiff");
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[1]["result"]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(responses[2]["id"], 3);
    assert_eq!(responses[2]["result"]["isError"], false);
    assert!(
        !responses[2]["result"]["structuredContent"]["findings"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(responses[3]["id"], 4);
    assert_eq!(responses[3]["result"]["isError"], false);
    assert!(
        responses[3]["result"]["structuredContent"]["survived"]
            .as_u64()
            .unwrap()
            >= 1
    );

    // 4. Zero-write structural guarantee across scan + run + mcp!
    let after = snapshot_repo_files(root);
    assert_eq!(before, after, "user git repo must remain 100% untouched");
}

#[test]
fn cli_end_to_end_python_real_pytest_and_fail_under_gate() {
    // Check `uv` availability for creating a fast cached temp pytest venv.
    if Command::new("uv").arg("--version").output().is_err() {
        return;
    }

    let tmp = init_repo();
    let root = tmp.path();
    fs::create_dir_all(root.join("src/billing")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();
    fs::write(root.join(".gitignore"), ".venv/\n__pycache__/\n").unwrap();
    fs::write(
        root.join("pyproject.toml"),
        "[project]\nname = \"py-e2e\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(root.join("src/billing/__init__.py"), "").unwrap();
    fs::write(
        root.join("src/billing/pricing.py"),
        "def calc_price(total: int) -> int:\n    return total\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/test_pricing.py"),
        "from billing.pricing import calc_price\n\ndef test_basic():\n    assert calc_price(50) == 50\n",
    )
    .unwrap();

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);

    // Create temp `.venv` with pytest via `uv`.
    let venv_ok = Command::new("uv")
        .current_dir(root)
        .args(["venv", ".venv", "--quiet"])
        .status()
        .is_ok_and(|s| s.success());
    if !venv_ok {
        return;
    }
    let pip_ok = Command::new("uv")
        .current_dir(root)
        .args(["pip", "install", "--quiet", "pytest"])
        .status()
        .is_ok_and(|s| s.success());
    if !pip_ok {
        return;
    }

    // Coverage theater Python edit: executes `total >= 100` for 150, never tests boundary 100,
    // plus adds an assertionless test!
    fs::write(
        root.join("src/billing/pricing.py"),
        "def calc_price(total: int) -> int:\n    if total >= 100:\n        return total - 15\n    return total\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/test_pricing.py"),
        "from billing.pricing import calc_price\n\ndef test_basic():\n    assert calc_price(50) == 50\n    assert calc_price(150) == 135\n\ndef test_slop_no_assert():\n    calc_price(10)\n",
    )
    .unwrap();

    let before = snapshot_repo_files(root);
    let bin = env!("CARGO_BIN_EXE_proofdiff");

    // 1. `proofdiff scan --fail-on-smells` must fail due to HIGH AssertionlessTest!
    let scan_out = Command::new(bin)
        .args([
            "scan",
            "--repo",
            root.to_str().unwrap(),
            "--json",
            "--fail-on-smells",
        ])
        .output()
        .unwrap();
    assert!(
        !scan_out.status.success(),
        "--fail-on-smells must fail on HIGH smell"
    );
    let scan_report: SmellScanReport = serde_json::from_slice(&scan_out.stdout).unwrap();
    assert!(
        scan_report
            .findings
            .iter()
            .any(|f| f.kind == SmellKind::AssertionlessTest)
    );

    // 2. `proofdiff run --json --fail-under 95` must fail because boundary `>=` -> `>` survives!
    let run_out = Command::new(bin)
        .args([
            "run",
            "--repo",
            root.to_str().unwrap(),
            "--json",
            "--fail-under",
            "95",
        ])
        .output()
        .unwrap();
    assert!(
        !run_out.status.success(),
        "--fail-under 95 must fail when boundary mutant survives"
    );
    let run_report: MutationRunReport = serde_json::from_slice(&run_out.stdout).unwrap();
    assert_eq!(run_report.runners_used, vec!["pytest"]);
    assert!(run_report.killed >= 2);
    assert!(run_report.survived >= 1);

    let after = snapshot_repo_files(root);
    assert_eq!(before, after, "Python repo must stay 100% untouched");
}
