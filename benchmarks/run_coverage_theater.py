#!/usr/bin/env python3
"""Reproducible Coverage Theater benchmark runner for ProofDiff (TS/Vitest + Python/Pytest).

Creates ephemeral git repositories from `benchmarks/coverage-theater-{ts,py}/`, measures
REAL line coverage (V8 via `@vitest/coverage-v8` and `pytest-cov`), runs the compiled
`proofdiff` binary (`scan` + `run`), verifies zero working-tree writes via SHA-256, and
prints exact empirical results.
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent


def find_proofdiff_bin() -> Path:
    for rel in ("target/release/proofdiff", "target/debug/proofdiff"):
        candidate = REPO_ROOT / rel
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(
        "proofdiff binary not found; build first with `cargo build --release -p proofdiff-cli --bin proofdiff`"
    )


def run_cmd(cmd: list[str], cwd: Path, check: bool = True) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"Command failed ({proc.returncode}): {' '.join(cmd)}\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )
    return proc


def snapshot_tree(root: Path) -> dict[str, str]:
    skip = {".git", "node_modules", ".venv", "__pycache__", ".pytest_cache", "coverage"}
    out: dict[str, str] = {}
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = sorted(d for d in dirnames if d not in skip)
        for fn in sorted(filenames):
            if fn in (".coverage", "coverage.json"):
                continue
            p = Path(dirpath) / fn
            if p.is_symlink() or not p.is_file():
                continue
            rel = p.relative_to(root).as_posix()
            out[rel] = hashlib.sha256(p.read_bytes()).hexdigest()
    return out


def init_pr_repo(fixture_dir: Path, dest: Path, gitignore: str) -> None:
    shutil.copytree(fixture_dir / "base", dest)
    (dest / ".gitignore").write_text(gitignore, encoding="utf-8")
    run_cmd(["git", "init", "-b", "main"], cwd=dest)
    run_cmd(["git", "config", "user.email", "bench@proofdiff.dev"], cwd=dest)
    run_cmd(["git", "config", "user.name", "ProofDiff Bench"], cwd=dest)
    run_cmd(["git", "add", "."], cwd=dest)
    run_cmd(["git", "commit", "-m", "base"], cwd=dest)

    # Overlay PR files and commit on a feature branch.
    run_cmd(["git", "checkout", "-b", "feat/coverage-theater"], cwd=dest)
    pr_dir = fixture_dir / "pr"
    for src_file in pr_dir.rglob("*"):
        if src_file.is_file():
            rel = src_file.relative_to(pr_dir)
            target = dest / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src_file, target)
    run_cmd(["git", "add", "."], cwd=dest)
    run_cmd(["git", "commit", "-m", "feat: add authz, billing, and quota checks"], cwd=dest)


def bench_ts(proofdiff_bin: Path, tmp_root: Path) -> dict:
    repo = tmp_root / "ts-theater"
    init_pr_repo(
        REPO_ROOT / "benchmarks/coverage-theater-ts",
        repo,
        "node_modules/\ncoverage/\n",
    )
    run_cmd(["npm", "install", "--no-audit", "--no-fund", "--silent"], cwd=repo)

    # 1. Measure REAL V8 line coverage via Vitest.
    run_cmd(["npx", "--no-install", "vitest", "run", "--coverage"], cwd=repo)
    cov_summary = json.loads((repo / "coverage/coverage-summary.json").read_text(encoding="utf-8"))
    line_cov_pct = float(cov_summary["total"]["lines"]["pct"])
    branch_cov_pct = float(cov_summary["total"]["branches"]["pct"])
    shutil.rmtree(repo / "coverage", ignore_errors=True)

    # 2. Run ProofDiff `scan` + `run` and verify 0 working-tree writes.
    before = snapshot_tree(repo)
    scan_proc = run_cmd(
        [str(proofdiff_bin), "scan", "--repo", str(repo), "--base", "main", "--json"],
        cwd=repo,
    )
    scan_json = json.loads(scan_proc.stdout)

    run_proc = run_cmd(
        [
            str(proofdiff_bin),
            "run",
            "--repo",
            str(repo),
            "--base",
            "main",
            "--max-mutants",
            "24",
            "--json",
        ],
        cwd=repo,
    )
    run_json = json.loads(run_proc.stdout)
    after = snapshot_tree(repo)
    assert before == after, "ProofDiff modified TS benchmark repository!"

    return {
        "fixture": "coverage-theater-ts",
        "language": "TypeScript",
        "runner": "vitest",
        "line_coverage_pct": round(line_cov_pct, 1),
        "branch_coverage_pct": round(branch_cov_pct, 1),
        "diff_mutation_score_pct": run_json["diff_mutation_score_pct"],
        "killed": run_json["killed"],
        "survived": run_json["survived"],
        "timeout": run_json["timeout"],
        "compile_error": run_json["compile_error"],
        "no_coverage": run_json["no_coverage"],
        "p0_guard_mutants": run_json["blast_radius"]["p0_guard_mutants"],
        "surviving_p0_mutants": run_json["blast_radius"]["surviving_p0_mutants"],
        "smells_count": len(scan_json["findings"]),
        "smell_kinds": sorted({f["kind"] for f in scan_json["findings"]}),
        "scan_elapsed_ms": scan_json["elapsed_ms"],
        "run_elapsed_ms": run_json["elapsed_ms"],
        "zero_writes_verified": True,
    }


def bench_py(proofdiff_bin: Path, tmp_root: Path) -> dict:
    repo = tmp_root / "py-theater"
    init_pr_repo(
        REPO_ROOT / "benchmarks/coverage-theater-py",
        repo,
        ".venv/\n__pycache__/\n.pytest_cache/\n.coverage\ncoverage.json\n",
    )
    run_cmd(["uv", "venv", ".venv", "--quiet"], cwd=repo)
    run_cmd(["uv", "pip", "install", "--quiet", "pytest", "pytest-cov"], cwd=repo)

    # 1. Measure REAL Python line & branch coverage via pytest-cov.
    venv_py = repo / ".venv/bin/python"
    run_cmd(
        [
            str(venv_py),
            "-m",
            "pytest",
            "-q",
            "--cov=saas_guard",
            "--cov-branch",
            "--cov-report=json:coverage.json",
        ],
        cwd=repo,
    )
    cov_data = json.loads((repo / "coverage.json").read_text(encoding="utf-8"))
    totals = cov_data["totals"]
    line_cov_pct = (totals["covered_lines"] / totals["num_statements"]) * 100.0
    branch_cov_pct = (
        (totals["covered_branches"] / totals["num_branches"]) * 100.0
        if totals.get("num_branches", 0) > 0
        else 100.0
    )
    (repo / "coverage.json").unlink(missing_ok=True)
    (repo / ".coverage").unlink(missing_ok=True)

    # 2. Run ProofDiff `scan` + `run` and verify 0 working-tree writes.
    before = snapshot_tree(repo)
    scan_proc = run_cmd(
        [str(proofdiff_bin), "scan", "--repo", str(repo), "--base", "main", "--json"],
        cwd=repo,
    )
    scan_json = json.loads(scan_proc.stdout)

    run_proc = run_cmd(
        [
            str(proofdiff_bin),
            "run",
            "--repo",
            str(repo),
            "--base",
            "main",
            "--max-mutants",
            "24",
            "--json",
        ],
        cwd=repo,
    )
    run_json = json.loads(run_proc.stdout)
    after = snapshot_tree(repo)
    assert before == after, "ProofDiff modified Python benchmark repository!"

    return {
        "fixture": "coverage-theater-py",
        "language": "Python",
        "runner": "pytest",
        "line_coverage_pct": round(line_cov_pct, 1),
        "branch_coverage_pct": round(branch_cov_pct, 1),
        "diff_mutation_score_pct": run_json["diff_mutation_score_pct"],
        "killed": run_json["killed"],
        "survived": run_json["survived"],
        "timeout": run_json["timeout"],
        "compile_error": run_json["compile_error"],
        "no_coverage": run_json["no_coverage"],
        "p0_guard_mutants": run_json["blast_radius"]["p0_guard_mutants"],
        "surviving_p0_mutants": run_json["blast_radius"]["surviving_p0_mutants"],
        "smells_count": len(scan_json["findings"]),
        "smell_kinds": sorted({f["kind"] for f in scan_json["findings"]}),
        "scan_elapsed_ms": scan_json["elapsed_ms"],
        "run_elapsed_ms": run_json["elapsed_ms"],
        "zero_writes_verified": True,
    }


def main() -> int:
    proofdiff_bin = find_proofdiff_bin()
    tmp_root = Path(tempfile.mkdtemp(prefix="proofdiff-theater-bench-"))
    try:
        results = [
            bench_ts(proofdiff_bin, tmp_root),
            bench_py(proofdiff_bin, tmp_root),
        ]
        print(json.dumps(results, indent=2))
        return 0
    finally:
        shutil.rmtree(tmp_root, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
