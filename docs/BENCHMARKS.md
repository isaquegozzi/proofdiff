# ProofDiff Empirical Benchmarks

All measurements below are reproducible, 100% deterministic, and executed offline with zero LLM calls. On every run, ProofDiff verified **0 bytes written** to the target repository working tree via pre/post SHA-256 tree hashing (excluding `.git`, `node_modules`, and `.venv`).

## Environment

- **CPU / OS:** AMD Ryzen 5 5600G (12 logical CPUs), Linux x86_64 (`/tmp` on `tmpfs`)
- **Runtimes:** Rust `1.100.1` (`--release`), Node `v26.14.0`, Python `3.13` / `3.14` + `uv 0.13.12`
- **Default Run Policy:** `--workers 4 --max-mutants 24`

---

## 1. Reproducible "Coverage Theater" Suite (`100%` Coverage vs `33.3%` Mutation Score)

The repository ships two self-contained fixtures under [`benchmarks/`](../benchmarks/) modeling realistic AI-generated PRs that achieve **100.0% line and branch coverage** via smoke tests, weak assertions, and silent error handling while leaving critical authorization, billing, and rate-limiting guards unverified.

Reproduce locally:

```bash
cargo build --release -p proofdiff-cli --bin proofdiff
python3 benchmarks/run_coverage_theater.py
```

| Fixture | Stack & Coverage Tool | Line Cov | Branch Cov | **Diff Mutation Score** | Killed / Survived | Surviving P0 Guards | AI Smells (`<100ms`) | Mutation Wall Time | Repo Writes |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| [`coverage-theater-ts`](../benchmarks/coverage-theater-ts) | TypeScript · Vitest (`@vitest/coverage-v8`) | **100.0%** | **100.0%** | **33.3%** | 8 / 16 | **11 / 16** | **3 HIGH** (`16 ms`) | **4.58 s** (`3.64 s` standalone CLI) | **0 bytes** |
| [`coverage-theater-py`](../benchmarks/coverage-theater-py) | Python · Pytest (`pytest-cov`) | **100.0%** | **100.0%** | **33.3%** | 8 / 16 | **10 / 15** | **3 HIGH** (`12 ms`) | **2.17 s** | **0 bytes** |

### What 100% Coverage Missed

In `coverage-theater-ts`, every single line and branch executes during `vitest run --coverage`, yet ProofDiff immediately exposes:

- **3 HIGH-severity AI Test Smells in `12–16 ms`:**
  - `TAUTOLOGICAL_ASSERTION` at `src/authz.test.ts:26` (`expect(true).toBe(true)`)
  - `SILENT_CATCH_BLOCK` at `src/authz.ts:17` (`catch { }`)
  - `ASSERTIONLESS_TEST` at `src/billing.test.ts:14` (`it("smoke runs without throwing", ...)`)
- **11 surviving P0 security/logic guards in `3.6–4.6 s`**, including:
  - `M03` (`src/authz.ts:12`, `CF_TRUE`): `session.role === "admin"` → `true` (every authenticated user granted admin access — tests still pass)
  - `M05` (`src/rateLimit.ts:2`, `CF_TRUE`): `bypass` → `true` (rate limiter completely disabled — tests still pass)
  - `M08` (`src/authz.ts:16`, `EQ_FLIP`): `===` → `!==` (resource ownership check inverted — tests still pass)

---

## 2. Real Open-Source Repositories

To validate speed, signal quality, and workspace isolation outside synthetic fixtures, we ran ProofDiff against real historical feature/bugfix commits in five widely used TypeScript and Python open-source repositories spanning **Vitest**, **Jest**, and **Pytest**.

| Repository | Lang / Runner | Commit (PR) | Mapped Tests | Mutants | Killed / Survived / Timeout | **Diff Mutation Score** | Elapsed Time | Repo Writes |
| :--- | :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| [`unjs/ufo`](https://github.com/unjs/ufo) | TS · Vitest | [`eb29945`](https://github.com/unjs/ufo/commit/eb29945470c8629309764f026a36e7f477a9a1ff) (#313) | 13 | 15 / 15 | 15 / 0 / 0 | **100.0%** | **6.06 s** (`1.54 s` base) | **0** |
| [`vercel/ms`](https://github.com/vercel/ms) | TS · Jest | [`3ba274e`](https://github.com/vercel/ms/commit/3ba274e015722cbe1cdaa40f14f8c2954d8df0f3) (#251) | 4 | 21 / 21 | 19 / 2 / 0 | **90.5%** | **7.53 s** (`1.25 s` base) | **0** |
| [`immerjs/immer`](https://github.com/immerjs/immer) | TS · Vitest | [`f1c5885`](https://github.com/immerjs/immer/commit/f1c58856aa8f2a3cf5b7cb1456840627da8836ce) | 26 | 19 / 19 | 15 / 4 / 0 | **78.9%** | **10.41 s** (`1.72 s` base) | **0** |
| [`jd/tenacity`](https://github.com/jd/tenacity) | Py · Pytest | [`389aab8`](https://github.com/jd/tenacity/commit/389aab8b2688f7a1df41c2dd7797eeb18c8baff9) (#694) | 6 | 13 / 13 | 12 / 1 / 0 | **92.3%** | **5.97 s** (`2.42 s` base) | **0** |
| [`pydantic/pydantic-settings`](https://github.com/pydantic/pydantic-settings) | Py · Pytest | [`fead37e`](https://github.com/pydantic/pydantic-settings/commit/fead37e6dadb22b3e48d6f8c7de6f1b079e41211) (#1189) | 4 | 24 / 27 | 20 / 3 / 1 | **87.5%** | **36.46 s** (`4.34 s` base) | **0** |

*Note:* `0` AI test smells and `0` compile errors were emitted across all five OSS commits. `pydantic/pydantic-settings` elapsed time includes one adaptive timeout kill at `13.0s` (`3 × 4.34s` baseline) on a mutant that intentionally wedged a FIFO test (details below).

### Real-World Surviving Mutants Caught by ProofDiff

1. **`vercel/ms` (`3ba274e`, PR #251 — *add support for months*) — Real Off-by-One Under 100% Jest Coverage:**
   - Despite **100% Statements, Branches, Functions, and Lines** coverage across all 163 Jest tests, ProofDiff caught **2 real boundary bugs** in `7.53 s`:
     - `M09` (`src/index.ts:165`, `BOUNDARY` in `fmtShort`): `if (msAbs >= y)` → `if (msAbs > y)`
     - `M11` (`src/index.ts:191`, `BOUNDARY` in `fmtLong`): `if (msAbs >= y)` → `if (msAbs > y)`
   - **Why it survived:** `src/format.test.ts:81-100` tested `y + 1` rather than exact `y`, so formatting an exact 1-year duration silently falls back to `"12mo"` / `"12 months"` under the mutated code while Jest reports 100% green.

2. **`jd/tenacity` (`389aab8`, PR #694 — *restore support for falsy wait values*) — Real P0 Async Backoff Gap:**
   - In `5.97 s`, ProofDiff flagged `M07` (`tenacity/asyncio/__init__.py:152`, `CF_TRUE`): `not self.wait` → `True`.
   - **Why it matters:** This unconditionally forces `retry_state.upcoming_sleep = 0.0`, disabling all async retry backoff while all 179 tests still pass because `tests/test_asyncio.py:611-621` asserts `mock_sleep.await_count == 2` without asserting the awaited sleep duration.

3. **`pydantic/pydantic-settings` (`fead37e`, PR #1189 — *Harden secrets directory loading*) — Real P0 Security Gap + Live Timeout Kill:**
   - **Surviving P0 Guard:** `M09` (`pydantic_settings/sources/providers/nested_secrets.py:234`, `CF_TRUE`): `remaining is None` → `True` converts bounded secret reads (`remaining + 1`) into unbounded reads (`-1`), defeating PR #1189's OOM cap while small fixture tests pass.
   - **Verified Timeout & Process-Group Cleanup:** `M20` (`pydantic_settings/sources/providers/secrets.py:177`, `EQ_FLIP`: `in` → `not in`) dropped `O_NONBLOCK` and wedged the FIFO-swap test; ProofDiff's adaptive timeout (`13,014 ms`) sent `SIGTERM` → `SIGKILL` to the isolated process group (`killpg`), classified `M20` as `timeout` (killed), and left **0 orphan processes**.

4. **`immerjs/immer` (`f1c5885` — *Speed up proxy traps*) — Fast-Path Guard Transparency:**
   - Mapped 26 test files across Immer's barrel architecture and killed 15/19 semantic mutants in `10.41 s`. The 4 survivors (`M07`, `M09`, `M11`, `M13` in `src/core/proxy.ts`) sit on performance fast-path branches (e.g. `hasOwn.call(source, prop)` before fallback), illustrating where a behavioral test suite verifies output equivalence rather than micro-optimization branch paths.

### Reproduction Commands

Assuming `proofdiff` is on your `PATH` (`cargo install --path crates/proofdiff-cli`):

```bash
# TypeScript / Vitest — unjs/ufo
git clone --filter=blob:none https://github.com/unjs/ufo.git /tmp/bench-ufo && cd /tmp/bench-ufo
git checkout eb29945470c8629309764f026a36e7f477a9a1ff && npm install --ignore-scripts --no-audit --no-fund
proofdiff run --base HEAD~1 --workers 4 --max-mutants 24

# TypeScript / Jest — vercel/ms
git clone --filter=blob:none https://github.com/vercel/ms.git /tmp/bench-ms && cd /tmp/bench-ms
git checkout 3ba274e015722cbe1cdaa40f14f8c2954d8df0f3 && npm install --ignore-scripts --no-audit --no-fund
proofdiff run --base HEAD~1 --workers 4 --max-mutants 24

# TypeScript / Vitest — immerjs/immer
git clone --filter=blob:none https://github.com/immerjs/immer.git /tmp/bench-immer && cd /tmp/bench-immer
git checkout f1c58856aa8f2a3cf5b7cb1456840627da8836ce && npm install --ignore-scripts --legacy-peer-deps --no-audit --no-fund
proofdiff run --base HEAD~1 --workers 4 --max-mutants 24

# Python / Pytest — jd/tenacity
git clone --filter=blob:none https://github.com/jd/tenacity.git /tmp/bench-tenacity && cd /tmp/bench-tenacity
git checkout 389aab8b2688f7a1df41c2dd7797eeb18c8baff9 && uv venv && uv pip install --python .venv/bin/python -e . pytest
proofdiff run --base HEAD~1 --workers 4 --max-mutants 24

# Python / Pytest — pydantic/pydantic-settings
git clone --filter=blob:none https://github.com/pydantic/pydantic-settings.git /tmp/bench-ps && cd /tmp/bench-ps
git checkout fead37e6dadb22b3e48d6f8c7de6f1b079e41211 && uv venv && uv pip install --python .venv/bin/python -e . pytest pytest-mock pytest-examples
proofdiff run --base HEAD~1 --workers 4 --max-mutants 24
```

---

## 3. Real-World Edge Cases Discovered & Fixed During Benchmarking

Benchmarking real OSS repos uncovered three production edge cases that we fixed directly in v0.1:

1. **Chained Barrel Re-Exports (`immerjs/immer`):** Immer routes tests through two consecutive barrel files (`__tests__/*.js` → `src/immer.ts` → `src/internal.ts` → `src/core/proxy.ts`). A flat 2-hop reverse import cap mapped only `3` test files (`68.4%`). Collapsing consecutive `export ... from` barrel edges via 0-1 BFS (while keeping regular implementation hops capped at 2) raised mapped tests from **3 → 26** and Diff Mutation Score from **68.4% → 78.9%** without expanding unrelated 3-hop tests.
2. **Pytest `--import-mode=importlib` Module Naming (`pallets/click` @ `8c73ff13`):** Forcing `--import-mode=importlib` altered test module `__name__` from `test_options` to `tests.test_options`, breaking Click's baseline test (`test_custom_type_flag_value_dual_options`). Because ProofDiff's embedded `_proofdiff_iso` plugin already neutralizes `.pth`, Setuptools strict trees, and PEP 660 `MetaPathFinder` hooks, removing `--import-mode=importlib` fixed `test_options.py` 100% while preserving full PEP 660 isolation. *(Note: Click's `tests/test_stream_lifecycle.py` runs 10,000+ parametrized stress iterations when mapped through `click/__init__.py`, exceeding the default 30 s baseline cap — motivating function-level test selection in v0.2.)*
3. **Missing `.gitignore` Protection (`proofdiff-git`):** In repositories lacking a `.gitignore` file, `git ls-files --others --exclude-standard` surfaced untracked `node_modules/` and `.venv/` files during working-tree scans. `proofdiff-git` now defensively excludes vendor, build, and virtual-environment directories from untracked diff collection.

---

## 4. Isolation Strategy Micro-Benchmarks (M0)

See [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md#5-workspace-isolation-architecture--m0-empirical-benchmarks) for the full M0 comparison of **Strategy A (Per-Worker `/tmp` tmpfs Shadow Pool)** vs Mutant Schemata and `git worktree` (16 mutants in **2.43 s** TS / **0.84 s** Python with **0** working-tree writes).
