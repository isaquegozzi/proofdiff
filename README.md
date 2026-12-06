# ProofDiff

[![CI](https://github.com/isaquegozzi/proofdiff/actions/workflows/ci.yml/badge.svg)](https://github.com/isaquegozzi/proofdiff/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](./LICENSE)
[![Rust 2024](https://img.shields.io/badge/Rust-2024%20Edition-orange.svg)](https://www.rust-lang.org/)

**Deterministic Rust + Tree-sitter Diff-Scoped Mutation Testing CLI, MCP Server, and GitHub Action.**

AI coding agents routinely open PRs with **100% line coverage** whose tests pass even if you delete the authorization check, invert the boundary condition, or disable the rate limiter. ProofDiff unmasks *"Coverage Theater"* and *"AI Slop"* in **5–15 seconds per PR** — 100% offline, zero LLM API calls, zero writes to your working tree — and feeds exact surviving-mutant feedback directly back to **Claude Code, Codex, Cursor, and Antigravity** over MCP.

---

## Why Line Coverage Lies (Empirical Proof)

Line coverage only proves code was *executed*, not that your tests would fail if the logic broke.

| Suite | Line Coverage | Branch Coverage | **ProofDiff Mutation Score** | Surviving P0 Guards | AI Test Smells (`<100ms`) | Wall Time |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **TypeScript + Vitest** ([`coverage-theater-ts`](./benchmarks/coverage-theater-ts)) | `100.0%` | `100.0%` | **`33.3%`** (`8` killed / `16` survived) | **11 / 16** | **3 HIGH** (`16 ms`) | **4.58 s** |
| **Python + Pytest** ([`coverage-theater-py`](./benchmarks/coverage-theater-py)) | `100.0%` | `100.0%` | **`33.3%`** (`8` killed / `16` survived) | **10 / 15** | **3 HIGH** (`12 ms`) | **2.17 s** |

Reproduce both benchmarks locally in seconds:

```bash
cargo build --release -p proofdiff-cli --bin proofdiff
python3 benchmarks/run_coverage_theater.py
```

### Real Open-Source Commits Benchmarked

Running ProofDiff (`--workers 4 --max-mutants 24`, verified **0 bytes written** to every repo) on real merged PRs across **Vitest**, **Jest**, and **Pytest**:

| Repository | Stack | Commit | Score | Time | Real Gap Caught by ProofDiff |
| :--- | :--- | :---: | :---: | :---: | :--- |
| [**`vercel/ms`**](https://github.com/vercel/ms) | TS · Jest | [`3ba274e`](https://github.com/vercel/ms/commit/3ba274e015722cbe1cdaa40f14f8c2954d8df0f3) | **90.5%** (`19/21`) | **7.53 s** | Despite **100% Jest coverage**, caught 2 off-by-one boundary bugs (`msAbs >= y` → `>`) where exact 1-year inputs format as `"12mo"` / `"12 months"` |
| [**`jd/tenacity`**](https://github.com/jd/tenacity) | Py · Pytest | [`389aab8`](https://github.com/jd/tenacity/commit/389aab8b2688f7a1df41c2dd7797eeb18c8baff9) | **92.3%** (`12/13`) | **5.97 s** | Caught P0 guard (`not self.wait` → `True`) disabling all async retry backoff while all 179 tests pass |
| [**`pydantic/pydantic-settings`**](https://github.com/pydantic/pydantic-settings) | Py · Pytest | [`fead37e`](https://github.com/pydantic/pydantic-settings/commit/fead37e6dadb22b3e48d6f8c7de6f1b079e41211) | **87.5%** (`20/24`) | **36.46 s*** | Caught P0 OOM-protection bypass (`remaining is None` → `True` → unbounded read) + live adaptive timeout kill on wedged FIFO test |
| [**`unjs/ufo`**](https://github.com/unjs/ufo) | TS · Vitest | [`eb29945`](https://github.com/unjs/ufo/commit/eb29945470c8629309764f026a36e7f477a9a1ff) | **100.0%** (`15/15`) | **6.06 s** | Strong regression suite — all 15 diff-scoped mutants killed across 13 mapped test files |
| [**`immerjs/immer`**](https://github.com/immerjs/immer) | TS · Vitest | [`f1c5885`](https://github.com/immerjs/immer/commit/f1c58856aa8f2a3cf5b7cb1456840627da8836ce) | **78.9%** (`15/19`) | **10.41 s** | 26 test files mapped through chained barrel re-exports (`src/immer.ts` → `src/internal.ts` → `src/core/proxy.ts`) |

*\*Includes one `13.0 s` adaptive timeout kill (`killpg`) on a mutant that intentionally wedged a FIFO test.* Full methodology, commit links, and reproduction commands in **[`docs/BENCHMARKS.md`](./docs/BENCHMARKS.md)**.

---

## What It Looks Like

### 1. Instant AI Test Smell Scan (`<100 ms`)

```text
$ proofdiff scan
ProofDiff AI Test Smell & Slop Scan (12 ms, 6 files scanned)
Findings: 3

  [HIGH] TAUTOLOGICAL_ASSERTION   src/authz.test.ts:26:5
      Tautological assertion compares identical or constant operands with `.toBe()`
      expect(true).toBe(true)
  [HIGH] SILENT_CATCH_BLOCK       src/authz.ts:17:5
      Empty `catch` block silently swallows exceptions
      catch { }
  [HIGH] ASSERTIONLESS_TEST       src/billing.test.ts:14:3
      Test `smoke runs without throwing` executes without any assertions
      it("smoke runs without throwing", () => { calculateInvoice(150, 10, { discountPct: 5 }); })
```

### 2. Diff-Scoped Mutation Run (`3.6 s`)

```text
$ proofdiff run --spec-ref "#42"
ProofDiff Diff-Scoped Mutation Report (3636 ms | runners: vitest)
Diff Mutation Score: 33.3%  |  8 killed, 16 survived, 0 timeout, 0 compile_err, 0 no_cov
Blast Radius: 3 source file(s), 3 affected test file(s), 16 P0 guard(s) (11 surviving)

Surviving Mutants (Actionable Regression Gaps) (16):
  M03 [P0] CF_TRUE    src/authz.ts:12  `session.role === "admin"` -> `true` (511 ms)
      Why: Force branch condition to always true
  M05 [P0] CF_TRUE    src/rateLimit.ts:2  `bypass` -> `true` (511 ms)
      Why: Force branch condition to always true
  M08 [P0] EQ_FLIP    src/authz.ts:16  `===` -> `!==` (511 ms)
      Why: Invert equality operator `===` -> `!==`
  ...
```

### 3. PR Proof Card (`--proof-card` / GitHub Action)

<details>
<summary>Preview rendered PR Proof Card posted on Pull Requests</summary>

> ## ProofDiff — PR Proof Card
>
> **Target:** `base(origin/main...HEAD)` · **Diff Mutation Score:** **33.3%**
>
> | Metric | Value |
> | --- | --- |
> | Diff Mutation Score | **33.3%** |
> | Killed / Survived / Timeout | 8 / 16 / 0 |
> | Runners | `vitest` |
> | Elapsed Time | 4.0s |
>
> > [!WARNING]
> > **11 surviving P0 guard mutants detected.** Critical control-flow or equality guards in this diff were not caught by the targeted test suite.
>
> | ID | Tier | Location | Mutator | Diff | Rationale |
> | --- | --- | --- | --- | --- | --- |
> | `M03` | P0 | `src/authz.ts:12` | `CF_TRUE` | `session.role === "admin"` → `true` | Force branch condition to always true |
> | `M05` | P0 | `src/rateLimit.ts:2` | `CF_TRUE` | `bypass` → `true` | Force branch condition to always true |
> | `M08` | P0 | `src/authz.ts:16` | `EQ_FLIP` | `===` → `!==` | Invert equality operator `===` -> `!==` |
>
> > [!NOTE]
> > **Scope of Mutation Score:** Diff Mutation Score measures the regression-detection strength of your test suite against the code as written — it does NOT prove that the implementation satisfies product requirements or specifications. Verify behavioral intent against the Issue/Spec criteria separately.

</details>

---

## Quickstart

### Install from Source

```bash
cargo install --git https://github.com/isaquegozzi/proofdiff proofdiff-cli
```

### Everyday CLI Workflow

```bash
# 1. Instant <100ms check for AI test smells in your working tree (or --staged / --base origin/main)
proofdiff scan

# 2. Preview surgical AST mutants selected for your diff without running tests
proofdiff plan --base origin/main

# 3. Run diff-scoped mutation testing in isolated /tmp shadow workspaces
proofdiff run --base origin/main --max-mutants 24 --workers 4

# 4. Enforce a PR gate or emit a Markdown PR Proof Card
proofdiff run --base origin/main --fail-under 80 --proof-card --spec-ref "#42"
```

---

## MCP Server (Closed-Loop Agent Self-Verification)

Point your coding agent (**Claude Code**, **Codex**, **Cursor**, **Antigravity**) at `proofdiff mcp` so the agent detects test smells and kills its own surviving mutants **before** opening a PR.

```json
{
  "mcpServers": {
    "proofdiff": {
      "command": "proofdiff",
      "args": ["mcp"]
    }
  }
}
```

Exposed JSON-RPC 2.0 stdio tools:

- **`scan_diff_smells`**: `<100 ms` deterministic AST scan for 6 AI test smell classes:
  - `ASSERTIONLESS_TEST`, `TAUTOLOGICAL_ASSERTION`, `SELF_MOCKING_UNDER_TEST`, `SILENT_CATCH_BLOCK`, `REMOVED_ASSERTION_IN_REFACTOR`, `UNVALIDATED_ROUTE_HANDLER`
- **`mutate_diff`**: Runs isolated diff-scoped mutation testing (Vitest, Jest, Pytest) and returns structured surviving mutants (`file`, `line`, `mutator`, `tier`, `original → replacement`, `rationale`) plus a rendered PR Proof Card.

---

## GitHub Action

Drop ProofDiff into any TypeScript/JavaScript or Python PR workflow to upsert a clean **PR Proof Card** comment:

```yaml
name: ProofDiff PR Gate

on:
  pull_request:

permissions:
  contents: read
  pull-requests: write

jobs:
  proofdiff:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0

      # Install your project's JS/Python test dependencies (npm ci / uv pip install ...)
      - name: Run ProofDiff
        uses: isaquegozzi/proofdiff/.github/actions/proofdiff@main
        with:
          base-ref: ${{ github.event.pull_request.base.sha }}
          max-mutants: "24"
          fail-under: "80"
          spec-ref: "#${{ github.event.pull_request.number }}"
```

---

## Engineering Principles & Architecture

1. **Signal Over Volume (15–30 Surgical Mutants, Not 300):** Tree-sitter maps only changed `git diff` hunks to 12 curated high-signal mutators ranked across `P0` (control flow, equality, `await` removal, guard returns), `P1` (boundary `<`/`<=`, `&&`/`||`, boolean returns, optional chaining), and `P2` (arithmetic/numeric). Equivalent-mutant AST guards reject logger calls, `type`/TS type annotations, string concatenation `+`, and loop-bound noise.
2. **Structural Zero-Write Isolation:** Mutants execute in parallel inside ephemeral `/tmp` `tmpfs` shadow worker pools with a shallow `node_modules` symlink farm (blocking Vitest `.vite` cache leaks), an embedded `_proofdiff_iso` pytest plugin (blocking `.pth`, Setuptools strict, and PEP 660 `MetaPathFinder` escapes), path-traversal guards, process-group `killpg` termination, and `SIGINT`/`SIGTERM` + orphan-directory cleanup. **Your working tree is never touched, even on `Ctrl+C` or `SIGKILL`.**
3. **Zero `unsafe` Rust:** `#![forbid(unsafe_code)]` across the entire 6-crate workspace (`proofdiff-core`, `proofdiff-git`, `proofdiff-ts`, `proofdiff-py`, `proofdiff-mcp`, `proofdiff-cli`).

```mermaid
flowchart LR
  Diff["git diff (hunks + deleted lines)"] --> Scanner["M1: AST Test Smell Scanner (<100ms)"]
  Diff --> Planner["Tree-sitter Hunk-to-AST Planner (12 mutators, P0-P2 cap)"]
  Planner --> Mapper["Affected-Test Graph (Vitest / Jest / Pytest)"]
  Mapper --> Pool["Parallel /tmp Shadow Pool (zero repo writes, killpg)"]
  Pool --> Outputs["Terminal / JSON / MCP Server / PR Proof Card"]
  Scanner --> Outputs
```

Deep dive into the AST mapping algorithm, mutator catalog, and isolation benchmarks: **[`docs/ARCHITECTURE.md`](./docs/ARCHITECTURE.md)**.

---

## Technical Honesty (Anti-Misguidance Effect)

**Diff Mutation Score is not a proof of correctness.**

Mutation testing measures the *regression-detection strength* of your test suite against the code as written — if both the implementation and the tests misunderstand a product requirement, a PR can achieve **100% Diff Mutation Score** and still be wrong. Every ProofDiff CLI report, MCP response, and PR Proof Card explicitly surfaces this limitation alongside an optional `--spec-ref` verification checklist against your Issue/Spec.

---

## Roadmap

- **v0.1 (Shipped):** Rust + Tree-sitter core, `<100ms` AI Test Smell scanner (6 rules), Diff-Scoped Mutation Engine for **TypeScript/JavaScript (Vitest, Jest)** and **Python (Pytest)**, MCP stdio server, GitHub Action PR Proof Card, Coverage Theater & OSS benchmarks.
- **v0.2 (Planned):** `LanguageAdapter` + `TestRunner` implementations for **Rust (`cargo nextest` / `cargo test`)** and **Go (`go test`)**, plus function-level test selection to skip oversized stress tests on massive repos.

## License

[MIT](./LICENSE) © 2026 Isaque Gozzi
