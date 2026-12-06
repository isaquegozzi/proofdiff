use proofdiff_cli::{PlanReport, plan_diff_mutations};
use proofdiff_core::{DiffTarget, Language, MutatorId, SelectionConfig, apply_mutant_to_bytes};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;
use tree_sitter::Parser;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git must be available");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_fixture_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    git(tmp.path(), &["init", "-b", "main"]);
    git(tmp.path(), &["config", "user.email", "ci@proofdiff.dev"]);
    git(tmp.path(), &["config", "user.name", "ProofDiff Fixture"]);
    tmp
}

/// Snapshot SHA-256 of every non-`.git` file + `git status --porcelain` to prove 0 working-tree writes.
fn snapshot_repo_state(root: &Path) -> (BTreeMap<PathBuf, Vec<u8>>, String) {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_name() == ".git" {
                continue;
            }
            if path.is_dir() {
                walk(base, &path, out);
            } else if path.is_file() {
                let rel = path.strip_prefix(base).unwrap().to_path_buf();
                let bytes = fs::read(&path).unwrap();
                let digest = Sha256::digest(&bytes).to_vec();
                out.insert(rel, digest);
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(root, root, &mut files);
    let status = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    (files, String::from_utf8_lossy(&status.stdout).into_owned())
}

fn assert_parses_cleanly(lang: Language, bytes: &[u8], context: &str) {
    let mut parser = Parser::new();
    let ts_lang = match lang {
        Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        Language::JavaScript | Language::Jsx => tree_sitter_javascript::LANGUAGE.into(),
        Language::Python => tree_sitter_python::LANGUAGE.into(),
    };
    parser.set_language(&ts_lang).unwrap();
    let tree = parser.parse(bytes, None).expect("parser must return tree");
    assert!(
        !tree.root_node().has_error(),
        "mutated code must remain syntactically valid ({context}):\n{}",
        String::from_utf8_lossy(bytes)
    );
}

#[test]
fn ts_pr_fixture_end_to_end_accuracy_and_zero_write_invariants() {
    let tmp = init_fixture_repo();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("types")).unwrap();

    // Base commit on `main`.
    fs::write(
        root.join("src/auth.ts"),
        r#"export interface User {
  role: string;
  active: boolean;
  profile?: { verified?: boolean };
}

export function unchangedHelper(x: number): boolean {
  return x > 10 && x < 20;
}

export async function canAccess(user: User | null, fetchRole: () => Promise<string>): Promise<boolean> {
  return user !== null;
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/pricing.ts"),
        "export function calcTotal(subtotal: number, items: number[]): number {\n  return subtotal;\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/legacy.ts"),
        "export const legacy = (n: number) => n > 0;\n",
    )
    .unwrap();
    fs::write(
        root.join("src/auth.test.ts"),
        "export const testCase = () => 1 === 1;\n",
    )
    .unwrap();
    fs::write(
        root.join("types/env.d.ts"),
        "declare const VERSION: string;\n",
    )
    .unwrap();

    git(root, &["add", "."]);
    git(root, &["commit", "-m", "base"]);
    git(root, &["checkout", "-b", "feat/pr-guards"]);

    // PR commit: realistic auth + pricing edits + pure rename + test/stub edits.
    fs::write(
        root.join("src/auth.ts"),
        r#"export interface User {
  role: string;
  active: boolean;
  profile?: { verified?: boolean };
}

export function unchangedHelper(x: number): boolean {
  return x > 10 && x < 20;
}

export async function canAccess(user: User | null, fetchRole: () => Promise<string>): Promise<boolean> {
  if (!user || user.role !== "admin") {
    return false;
  }
  const verified = user?.profile?.verified ?? true;
  if (!verified) {
    return false;
  }
  try {
    const role = await fetchRole();
    return role === "admin" && user.active;
  } catch {
    return false;
  }
}

export async function passthrough(p: Promise<number>): Promise<number> {
  return await p;
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/pricing.ts"),
        r#"export function calcTotal(subtotal: number, items: number[]): number {
  const clamped = subtotal < 0 ? 0 : subtotal;
  let extra = 0;
  for (let i = 0; i < items.length; i = i + 1) {
    console.log(items.length >= 0 ? "ok" : "err");
    extra = extra + items[i];
  }
  if (clamped >= 100) {
    return clamped - 10 + extra;
  }
  return clamped + extra;
}
"#,
    )
    .unwrap();
    fs::write(
        root.join("src/auth.test.ts"),
        "export const testCase = () => 2 === 2;\n",
    )
    .unwrap();
    fs::write(
        root.join("types/env.d.ts"),
        "declare const VERSION: string;\ndeclare const BUILD: number;\n",
    )
    .unwrap();
    git(root, &["mv", "src/legacy.ts", "src/renamed.ts"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "add auth and pricing logic"]);

    // Add an unstaged untracked file to prove `--base main` reads `HEAD` cleanly without drift.
    fs::write(
        root.join("src/untracked.ts"),
        "export const rateOk = (n: number) => n <= 50;\n",
    )
    .unwrap();

    let before = snapshot_repo_state(root);

    let report1 = plan_diff_mutations(
        root,
        &DiffTarget::BaseRef {
            base: "main".into(),
        },
        &SelectionConfig::default(),
    )
    .unwrap();
    let report2 = plan_diff_mutations(
        root,
        &DiffTarget::BaseRef {
            base: "main".into(),
        },
        &SelectionConfig::default(),
    )
    .unwrap();

    let after = snapshot_repo_state(root);
    assert_eq!(before, after, "ProofDiff must NEVER modify user repo");
    assert_eq!(
        report1.plan, report2.plan,
        "mutation plan must be bit-for-bit deterministic"
    );

    let selected = &report1.plan.selected;
    assert!(!selected.is_empty());
    assert!(selected.len() <= 24);

    // Untouched helper on lines 7-9 of src/auth.ts must NEVER be mutated.
    assert!(
        !selected
            .iter()
            .any(|m| m.file == Path::new("src/auth.ts") && m.line <= 10),
        "untouched lines in src/auth.ts must never mutate"
    );

    // Test files, .d.ts stubs, and pure 100% renames must NEVER emit mutants.
    for forbidden in ["src/auth.test.ts", "types/env.d.ts", "src/renamed.ts"] {
        assert!(
            !selected.iter().any(|m| m.file == Path::new(forbidden)),
            "{forbidden} must not be mutated"
        );
    }

    // Clamp equivalent (`subtotal < 0 ? 0 : subtotal`) and canonical for-loop must be filtered.
    assert!(
        !selected
            .iter()
            .any(|m| m.file == Path::new("src/pricing.ts")
                && m.line == 2
                && m.mutator == MutatorId::Boundary),
        "clamp equivalent must be filtered"
    );
    assert!(
        !selected
            .iter()
            .any(|m| m.file == Path::new("src/pricing.ts") && m.line == 4),
        "canonical for-loop must be filtered"
    );
    // `return await p` outside try (line 28) must be filtered; `await fetchRole()` inside try kept!
    assert!(
        !selected.iter().any(|m| m.file == Path::new("src/auth.ts")
            && m.line >= 27
            && m.mutator == MutatorId::AwaitDrop),
        "return await outside try must be filtered"
    );

    // Every single selected mutant must splice cleanly AND re-parse with 0 syntax errors!
    for m in selected {
        let src = fs::read(root.join(&m.file)).unwrap();
        let mutated = apply_mutant_to_bytes(&src, m).unwrap();
        assert_parses_cleanly(
            m.language,
            &mutated,
            &format!("{} {}", m.id, m.mutator.code()),
        );
    }

    // Working-tree diff must pick up untracked `src/untracked.ts` too!
    let wt_report =
        plan_diff_mutations(root, &DiffTarget::WorkingTree, &SelectionConfig::default()).unwrap();
    assert!(
        wt_report
            .plan
            .selected
            .iter()
            .any(|m| m.file == Path::new("src/untracked.ts") && m.mutator == MutatorId::Boundary),
        "WorkingTree mode must detect newly added untracked AI files"
    );
}

#[test]
fn py_pr_fixture_end_to_end_crlf_utf8_and_syntax_validity() {
    let tmp = init_fixture_repo();
    let root = tmp.path();
    fs::create_dir_all(root.join("src/billing")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();

    fs::write(
        root.join("src/billing/checkout.py"),
        "def legacy_ok(x: int) -> bool:\r\n    return x > 5\r\n",
    )
    .unwrap();
    fs::write(
        root.join("tests/test_checkout.py"),
        "def test_ok():\n    assert True\n",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial py"]);

    // Edit with CRLF line endings + multibyte UTF-8 comments/strings + pure deletion + guards.
    let updated_py = concat!(
        "from typing import TYPE_CHECKING\r\n",
        "import asyncio\r\n",
        "\r\n",
        "if TYPE_CHECKING:\r\n",
        "    sentinel = 1 < 2\r\n",
        "\r\n",
        "def legacy_ok(x: int) -> bool:\r\n",
        "    return x > 5\r\n",
        "\r\n",
        "# Validação de desconto para João (açúcar UTF-8)\r\n",
        "async def apply_discount(user, subtotal: int, roles: set[str], charge) -> int:\r\n",
        "    if user is None or \"vip\" not in roles:\r\n",
        "        return 0\r\n",
        "    clamped = 0 if subtotal < 0 else subtotal\r\n",
        "    if 10 <= clamped < 100:\r\n",
        "        await asyncio.sleep(0)\r\n",
        "        await charge(clamped)\r\n",
        "        return clamped - 5\r\n",
        "    return clamped\r\n",
    );
    fs::write(root.join("src/billing/checkout.py"), updated_py).unwrap();
    fs::write(
        root.join("tests/test_checkout.py"),
        "def test_ok():\n    assert 1 == 1\n",
    )
    .unwrap();

    let before = snapshot_repo_state(root);
    let report =
        plan_diff_mutations(root, &DiffTarget::WorkingTree, &SelectionConfig::default()).unwrap();
    let after = snapshot_repo_state(root);
    assert_eq!(before, after, "Python fixture repo must stay untouched");

    let selected = &report.plan.selected;
    assert!(!selected.is_empty());

    // Untouched `legacy_ok` (line 8) and `TYPE_CHECKING` (lines 4-5) and `tests/` must NOT mutate.
    assert!(!selected.iter().any(|m| m.line == 5 || m.line == 8));
    assert!(
        !selected
            .iter()
            .any(|m| m.file == Path::new("tests/test_checkout.py"))
    );
    // Clamp on line 14 and asyncio.sleep(0) on line 16 must be filtered.
    assert!(
        !selected
            .iter()
            .any(|m| m.line == 14 && m.mutator == MutatorId::Boundary)
    );
    assert!(
        !selected
            .iter()
            .any(|m| m.line == 16 && m.mutator == MutatorId::AwaitDrop)
    );
    // Chained comparison on line 15 (`<=` and `<`) and real `await charge` on line 17 MUST mutate!
    let line15_boundaries: Vec<_> = selected
        .iter()
        .filter(|m| m.line == 15 && m.mutator == MutatorId::Boundary)
        .collect();
    assert_eq!(line15_boundaries.len(), 2);
    assert!(
        selected
            .iter()
            .any(|m| m.line == 17 && m.mutator == MutatorId::AwaitDrop)
    );

    // Every single selected Python mutant must splice cleanly onto CRLF+UTF-8 bytes & parse validly!
    for m in selected {
        let src = fs::read(root.join(&m.file)).unwrap();
        let mutated = apply_mutant_to_bytes(&src, m).unwrap();
        assert_parses_cleanly(
            Language::Python,
            &mutated,
            &format!("{} {}", m.id, m.mutator.code()),
        );
    }
}

#[test]
fn cli_binary_cap_fairness_mcp_list_and_dogfooding() {
    let tmp = init_fixture_repo();
    let root = tmp.path();
    fs::create_dir_all(root.join("src")).unwrap();

    // Commit an empty placeholder so HEAD exists.
    fs::write(root.join("README.md"), "# fixture\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "init"]);

    // One large file with 40 boundary checks + one tiny 4-line security file.
    let mut huge = String::new();
    for i in 0..40 {
        huge.push_str(&format!(
            "export function check{i}(v: number): boolean {{ return v >= {i}; }}\n"
        ));
    }
    fs::write(root.join("src/aaa_huge.ts"), huge).unwrap();
    fs::write(
        root.join("src/zzz_auth.ts"),
        "export function verifyToken(tok: string): boolean {\n  if (tok !== \"valid\") {\n    return false;\n  }\n  return true;\n}\n",
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_proofdiff");
    let out = Command::new(bin)
        .args([
            "plan",
            "--repo",
            root.to_str().unwrap(),
            "--max-mutants",
            "15",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "proofdiff plan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: PlanReport = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed.plan.selected.len(), 15);
    assert!(parsed.plan.dropped_by_cap > 0);
    // Tiny auth file `src/zzz_auth.ts` must NOT be starved by lexicographically earlier `src/aaa_huge.ts`!
    assert!(
        parsed
            .plan
            .selected
            .iter()
            .any(|m| m.file == Path::new("src/zzz_auth.ts") && m.mutator == MutatorId::CfTrue),
        "security file must receive P0 slots regardless of huge sibling file"
    );
    // Anti-Misguidance disclosure must always be populated.
    assert!(
        parsed
            .disclosure
            .statement
            .contains("does NOT prove that the implementation satisfies")
    );

    // MCP contract listing smoke test.
    let mcp_out = Command::new(bin)
        .args(["mcp", "--list-tools"])
        .output()
        .unwrap();
    assert!(mcp_out.status.success());
    let mcp_json: serde_json::Value = serde_json::from_slice(&mcp_out.stdout).unwrap();
    let arr = mcp_json.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "scan_diff_smells");
    assert_eq!(arr[1]["name"], "mutate_diff");
}
