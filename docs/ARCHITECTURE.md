# ProofDiff Architecture & Frozen v0.1 Specification (M0)

> **ProofDiff** is a deterministic, zero-API-cost, diff-scoped mutation testing CLI, MCP server, and GitHub Action written in **Rust + Tree-sitter**. It unmasks *"Coverage Theater"* and *"AI Slop"* in Pull Requests in seconds and feeds structured, actionable regression gaps back to coding agents (`Claude Code`, `Codex`, `Cursor`, `Antigravity`).

---

## 1. Non-Negotiable Engineering Principles

1. **100% Deterministic & Zero API Cost:** The core engine never calls an LLM. Given identical repository state and diff target, mutant selection, ordering, IDs (`M01..Mn`), and fingerprints are bit-for-bit reproducible offline.
2. **Signal & Speed Over Volume:** Traditional mutation testing generates 300+ slow, noisy, equivalent mutants. ProofDiff generates **15–30 surgical high-signal mutants** strictly scoped to lines and clauses touched in `git diff`, targeting **5–20 seconds per PR**.
3. **Technical Honesty (Anti-Misguidance Effect):** Diff Mutation Score measures the *regression-detection strength* of a test suite against the code as written — it does **not** verify that the implementation matches product intent or external specifications. Every terminal report, JSON payload, MCP response, and PR Proof Card explicitly surfaces this disclosure alongside an optional **Issue / Spec Verification** section.
4. **Structural Zero-Write Workspace Isolation:** ProofDiff **never** opens any file inside the user's working tree for writing. Even under `Ctrl+C`, panic, infinite-loop timeout, or `SIGKILL`, the user's working tree and `.git` metadata remain byte-for-byte untouched.
5. **Trait-Based Extensibility:** v0.1 ships full TS/JS (Vitest/Jest) and Python (Pytest) support behind clean `LanguageAdapter` and `TestRunner` traits so Rust (`cargo test`) and Go (`go test`) drop in cleanly in v0.2.

---

## 2. Workspace Architecture (6 Crates)

```mermaid
flowchart TD
    CLI["proofdiff-cli (CLI binary & orchestration)"]
    MCP["proofdiff-mcp (MCP tool contracts & stdio server)"]
    GIT["proofdiff-git (git diff runner & unified hunk parser)"]
    TS["proofdiff-ts (Tree-sitter TS/TSX/JS/JSX adapter)"]
    PY["proofdiff-py (Tree-sitter Python adapter)"]
    CORE["proofdiff-core (domain model, LineIndex, selection, traits, isolation guard)"]

    CLI --> CORE
    CLI --> GIT
    CLI --> TS
    CLI --> PY
    CLI --> MCP
    MCP --> CORE
    GIT --> CORE
    TS --> CORE
    PY --> CORE
```

| Crate | Responsibility | Milestone Scope |
| :--- | :--- | :--- |
| `proofdiff-core` | Domain types (`Language`, `DiffTarget`, `LineIndex`, `MutatorId`, `PriorityTier`, `Mutant`), deterministic deduplication/subsumption/round-robin `select_mutants`, bounds-checked `apply_mutant_to_bytes`, `assert_within_shadow` isolation guard, `ReportDisclosure` & `SpecCheckSection`, `LanguageAdapter` and `TestRunner` traits | Frozen in M0 |
| `proofdiff-git` | Invokes `git -c core.quotepath=false diff --unified=0`, parses unified hunks (`AMCR`, renames, pure deletions with `deleted_lines`, binary/submodule filtering, untracked files), and reads target-consistent file bytes (`disk` / `git show :<path>` / `git show HEAD:<path>`) | Core in M0 |
| `proofdiff-ts` | Tree-sitter TS/TSX/JS/JSX diff-scoped mutant generator with anti-equivalent guards (M0), static test-smell scanner (M1), Vitest & Jest `TestRunner` adapters (M2) | M0 → M2 |
| `proofdiff-py` | Tree-sitter Python diff-scoped mutant generator with anti-equivalent guards (M0), static test-smell scanner (M1), Pytest `TestRunner` + `_proofdiff_iso` plugin (M2) | M0 → M2 |
| `proofdiff-mcp` | Typed MCP contracts for `scan_diff_smells` and `mutate_diff` (M0), stdio MCP server wired for coding agents (M3) | M0 → M3 |
| `proofdiff-cli` | User-facing `proofdiff` binary (`plan` in M0; `scan` in M1; `run` in M2; `mcp` in M3) with colored terminal + machine-readable JSON output | M0 → M3 |

Workspace safety invariant: `#![forbid(unsafe_code)]` is enforced globally via `[workspace.lints.rust]`.

---

## 3. `git diff` → Tree-sitter AST Mapping Algorithm

### 3.1 Diff Ingestion & Buffer Consistency
ProofDiff queries Git with:
```text
git -c core.quotepath=false diff --unified=0 --no-color --no-ext-diff --diff-filter=AMCR --find-renames=50% <target>
```
- **Working Tree (default):** diffs against `HEAD` (or Git's empty tree `4b825dc642cb6eb9a060e54bf8d69288fbee4904` on unborn repositories) **plus** untracked non-ignored files from `git ls-files --others --exclude-standard -z` (treated as `[1..=line_count]`). Source bytes are read from disk.
- **Staged (`--staged`):** diffs `--cached`. Source bytes are read from `git show :<path>` (the Git index blob) so unstaged local edits can **never** shift line/byte offsets.
- **PR / CI (`--base <ref>`):** validates `<ref>` via `git rev-parse --verify --end-of-options <ref>^{commit}` (preventing Git CLI option injection such as `--base --output=...`), diffs `<base_oid>...HEAD --`, and reads source bytes from `git show HEAD:<path>`.
- **Hunk Semantics (`@@ -a[,b] +c[,d] @@`):**
  - Omitted `d` defaults to `1`.
  - `d == 0` (pure deletion) emits **0** new-file mutation spans, while retaining `deleted_lines` for M1's *Removed Assertion in Refactor* smell detector.
  - `d > 0` emits 1-based inclusive `[c, c + d - 1]`.
  - Pure 100% renames, binary files, gitlink submodules (`mode 160000`), tracked symlinks (`mode 120000`), declaration stubs (`.d.ts`, `.pyi`), and test files are excluded from mutation planning (test files are routed to the M1 smell scanner).
  - C-quoted Git paths (including octal UTF-8 escapes), paths containing ` b/` or trailing spaces, and user `diff.mnemonicPrefix`/`diff.noprefix` settings are normalized deterministically.

### 3.2 Lossless UTF-8 / CRLF / BOM `LineIndex`
A single `O(N)` byte scan records every line start offset (`0` and each `b'\n' + 1`, plus trailing sentinel `src.len()` without creating phantom trailing lines). Line spans convert directly to half-open raw byte intervals `[start, end)` on `&[u8]`. All Tree-sitter edits splice raw bytes after verifying `&source[edit_start..edit_end] == mutant.original.as_bytes()`, preserving LF, CRLF, UTF-8 BOM, and multi-byte Unicode without offset drift.

### 3.3 Sound Pruning, Comment-Safe AST Traversal & Multi-Line Anchor Rules
1. **Top-Down Subtree Pruning (`O(diff_size · log H)`):** `intersecting_hunk` binary-searches sorted disjoint hunk byte spans (`partition_point`), pruning any Tree-sitter subtree outside the diff immediately. Measured release latency on a **10,000-line file** with a 5-line diff: **44.7 ms (TS)** and **47.4 ms (Python)** wall time.
2. **Comment-Safe & Token-Merge-Safe Splicing:** All AST child lookups skip Tree-sitter `comment` extra nodes so inline comments never corrupt spliced code, and TS/JS splices inspect adjacent source bytes to prevent token-merging syntax errors (`return!y` → `return y`, `a+-b` → `a- -b`, `a*/*c*/b` → `a/ /*c*/b`, `42?.toFixed(2)` skipped).
3. **Hard-Skip Subtrees:** Comments, imports, TypeScript type-only subtrees (`type_annotation`, `interface_declaration`, `type_alias_declaration`, `enum_declaration`, type RHS of `as`/`satisfies`), Python type annotations & `if TYPE_CHECKING:` / `if __name__ == "__main__":` blocks, docstrings, logging/telemetry calls (`console.*`, `logger.*`, `logging.*`, `print`), and JSX styling/a11y attributes (`className`, `style`, `data-*`, `aria-*`).
4. **Anchor-Span Qualification (Separating `edit_span` from `anchor_span`):**
   - **Operator-token rules** (`BOUNDARY`, `EQ_FLIP`, `NULLISH_OR`, `OPT_CHAIN`, `ARITH_FLIP`, `NEG_REMOVE`, `AWAIT_DROP`): the operator/keyword token itself must intersect `changed_spans`. In a multi-line `if`, editing line 2 mutates line 2's `<` without mutating unchanged line 1's `===`.
   - **Logical connectors (`&&`/`||`, `and`/`or`):** qualify iff the operator token intersects `changed_spans` **or** a direct non-same-operator operand intersects `changed_spans` (catches an outer `&&` joining a newly added clause without touching unrelated inner chains).
   - **Control-flow guards (`if`, `elif`, ternary):** qualify iff the unwrapped condition intersects `changed_spans` (editing statements inside an `if` *body* never mutates an untouched `if` header).
   - **Returns (`return_statement`):** qualify iff the return statement intersects `changed_spans`.

### 3.4 Deduplication, Subsumption & Deterministic Tier-Stratified Round-Robin Cap
1. **Canonical Deduplication:** Deduplicate on `(file, edit_start, edit_end, replacement)` keeping the highest `(tier, guard_bonus)`.
2. **Subsumption Pass:**
   - Drop `NEG_REMOVE` when its span matches an `if`/ternary condition already covered by `CF_TRUE`/`CF_FALSE`.
   - Drop `RET_NULL` (P2) whenever the same `return_statement` already owns a P0 or P1 mutant inside its returned expression.
3. **Tier-Stratified Round-Robin Selection (`max_mutants`, default `24`):**
   - Group deterministically by `Tier (P0 → P1 → P2) → File (BTreeMap) → Hunk (BTreeMap)`.
   - Within each hunk, sort by `(guard_bonus DESC, edit_start ASC, edit_end ASC, mutator ASC, replacement ASC)`.
   - Pop round-robin across files (and across hunks inside each file) until `max_mutants` is reached, ensuring a massive new utility file never starves a 3-line auth edit in another file.
   - Assign deterministic IDs (`M01..Mn`) and 8-char SHA-256 content fingerprints.

---

## 4. Frozen v0.1 High-Signal Mutator Catalog

### Priority Scoring
- **P0 (`300`, +`100` early-exit guard bonus, +`50` security/auth/validation context bonus):** Control-flow guard bypass & equality/identity/membership inversion.
- **P1 (`200`, +`50` security context):** Relational boundaries, boolean connectors, logical negation, boolean returns.
- **P2 (`100`):** Nullish coalescing, optional chaining, `await` removal, return nulling, strictly-guarded arithmetic.

| ID | Category | Tier | TS/JS AST Node(s) | Python AST Node(s) | Transform | Anti-Equivalent & Anti-False-Positive Guards |
| :--- | :--- | :---: | :--- | :--- | :--- | :--- |
| `CF_TRUE` / `CF_FALSE` | Control-Flow Guard | **P0** | `if_statement`, `ternary_expression` | `if_statement`, `elif_clause`, `conditional_expression` | `cond` → `true`/`false` (`True`/`False`) | Skip literal booleans, `TYPE_CHECKING`, `__name__ == "__main__"`, env guards (`typeof window\|process\|document\|globalThis`, `NODE_ENV`), `sys.version_info`, and log-only `if` bodies with no `else`. |
| `EQ_FLIP` | Equality / Identity / Membership | **P0** | `binary_expression` (`===`,`!==`,`==`,`!=`) | `comparison_operator` (`==`,`!=`,`is`,`is not`,`in`,`not in`) | `===`↔`!==`, `==`↔`!=`, `is`↔`is not`, `in`↔`not in` | Never `==`→`===`. Skip env guards, `__main__`, `TYPE_CHECKING`, `sys.version_info`. Handles Python chained comparisons per operator token. |
| `BOUNDARY` | Relational Boundary | **P1** | `binary_expression` (`<`,`<=`,`>`,`>=`) | `comparison_operator` (`<`,`<=`,`>`,`>=`) | `<`↔`<=`, `>`↔`>=` | **(1) Clamp-equivalence filter**: skip `x < C ? C : x`, `C if x < C else x` (equivalent at `x == C`). **(2) Canonical `for` loop**: skip `<`→`<=` in `for` condition against `.length`/`.size`. **(3) Unsigned length tautology**: skip `.length >= 0`, `len(x) >= 0`, `< 0`. **(4)** Skip `sys.version_info`. |
| `LOGIC_FLIP` | Boolean Connectors | **P1** | `binary_expression` (`&&`,`\|\|`) | `boolean_operator` (`and`,`or`) | `&&`↔`\|\|`, `and`↔`or` | Skip inside logging calls and JSX styling attributes. Kept on null guards (`user && user.active`). |
| `NEG_REMOVE` | Unary Negation | **P1** | `unary_expression` (`!`) | `not_operator` (`not`) | `!x` → `x`, `not x` → `x` | Subsumed on direct branch conditions; double negation (`!!x` / `not not x`) treated as one unit (`!x` / `not x`). |
| `RET_BOOL` | Return Boolean | **P1** | `return_statement` (`true`/`false`) | `return_statement` (`True`/`False`) | `true`↔`false` (`True`↔`False`) | Always high-signal when in diff. |
| `NULLISH_OR` | Nullish Coalescing | **P2** | `binary_expression` (`??`) | *(N/A)* | `??` → `\|\|` | Skip always-truthy LHS literals (`{}`, `[]`, `new ...`, fn) or falsy RHS literals (`false`, `0`, `""`, `null`, `undefined`). |
| `OPT_CHAIN` | Optional Chaining | **P2** | `optional_chain` (`?.`) | *(N/A)* | `a?.b`→`a.b`, `a?.()`→`a()`, `a?.[k]`→`a[k]` | Mutate **only the first** `?.` in a contiguous chain (`a?.b?.c` → `a.b?.c`). Skip inside logging calls. |
| `AWAIT_DROP` | Async `await` | **P2** | `await_expression` | `await` | `await e` → `e` | **TS/JS guard**: NEVER drop `await` on direct `return await e` *outside* a `try` body (equivalent due to Promise auto-unwrapping); kept *inside* `try` where dropping `await` bypasses `catch`. Python: skip `await asyncio.sleep(0)`. |
| `RET_NULL` | Return Nulling | **P2** | `return_statement` | `return_statement` | `return e` → `return null` (`None`) | Skip if `e` is already `null`/`undefined`/`None`/bool, void/`None`-annotated fn, constructor/`__init__`, or subsumed by P0/P1 inside `e`. |
| `ARITH_FLIP` | Arithmetic Sign / Op | **P2** | `binary_expression` (`+`,`-`,`*`,`/`) | `binary_operator` (`+`,`-`,`*`,`/`,`//`) | `+`↔`-`, `*`↔`/`, `//`→`*` | Never `+`→`-` on strings/templates/lists/tuples/`.join`/`str`/`String` or inside `Error`/`raise`. Never `+`/`-` with `0`; never `*`/`/`/`//` with `0`, `1`, `-1`. Never `for`-loop increments or top-level literal config constants (`60 * 1000`). |

### Stillborn / Compile-Error Guard (Zero False Kills)
In M2, non-zero test runner exits containing parser or typechecker diagnostics (`SyntaxError`, `IndentationError`, `TS2xxx:`, `Transform failed`) are classified as `CompileError` (excluded from the mutation score denominator), never miscounted as killed mutants.

---

## 5. Workspace Isolation Architecture & M0 Empirical Benchmarks

Before freezing the isolation design, we benchmarked three real execution strategies on Linux (`12 cores`, `/home` on `btrfs`, `/tmp` on `tmpfs`, Node `v26.14`, Vitest `3.2.7`, Jest `30.5.2` with `@swc/jest`, Python `3.13/3.14` + `uv 0.13`):

### 5.1 Single-Test Runner Latency (Median)

| Runner & Flags | Median (ms) | Notes |
| :--- | ---: | :--- |
| `vitest run <file>` (default `forks`) | 592.4 | Baseline |
| **`vitest run --pool=threads --bail=1 --no-file-parallelism --no-cache`** | **458.3** | **-22.6% vs default, zero cache leak** |
| **`jest --runInBand --bail --cacheDirectory=<shadow>/.jest-cache`** | **260.5** | Warm content-hash cache invalidates cleanly on mutant edits |
| `pytest <file>` (default) | 174.9 | Baseline |
| **`pytest -q --no-header --tb=no -x -p no:cacheprovider -p _proofdiff_iso -o addopts=""`** | **135.6** | **-22.5% vs default, 0 ms plugin overhead** |

### 5.2 Parallel 16-Mutant Throughput (`K = 4` Workers)

| Strategy | Setup (ms) | Run 16 (ms) | Teardown (ms) | **Total (ms)** | Killed | Working-Tree Writes |
| :--- | ---: | ---: | ---: | ---: | :---: | :--- |
| **TS · Strategy A (4 `/tmp` tmpfs shadow workers)** | 4.8 | 2,422.5 | 1.0 | **2,428.3** | 12/16 | **0** |
| **TS · Strategy B (1 shadow + Mutant Schemata)** | 1.6 | 2,433.3 | 0.2 | **2,435.1** | 12/16 | **0** |
| **TS · Strategy C (`git worktree` × 4)** | 21.8 | ~2,420+ | 8.2 | — | — | **Mutates `.git/worktrees`** |
| **Py · Strategy A (4 `/tmp` tmpfs shadow workers)** | 3.2 | 837.9 | 0.7 | **841.8** | 12/16 | **0** |
| **Py · Strategy B (1 shadow + Mutant Schemata)** | 1.0 | 936.7 | 0.2 | **937.8** | 12/16 | **0** |
| **Py · Strategy C (`git worktree` × 4)** | 19.6 | — | 7.1 | — | — | **Mutates `.git/worktrees`** |

Larger-repo copy check (`500 files`, `~4 MiB` × `4` workers): `/tmp` tmpfs took `132.3 ms` setup / `13.4 ms` teardown in Python (`~35–45 ms` in Rust); `btrfs` reflink took `80.0 ms` setup / `42.3 ms` teardown.

### 5.3 Decision: Strategy A (Per-Worker Shadow Pool) + Verified Escape-Trap Fixes

Strategy A beats both Strategy B (Schemata: no speed advantage without an in-process daemon, yet introduces TS narrowing, Python statement/indentation/`from __future__` hazards, and CWD file-write races) and Strategy C (`git worktree`: writes `.git/worktrees`, leaves lockfiles on `SIGKILL`, misses unstaged/untracked AI edits).

Two critical real-world escape traps were uncovered empirically during M0 and solved:

1. **Vitest `.vite` Write Leak into User Repo:**
   - A naive directory symlink `shadow/node_modules -> orig/node_modules` lets Vitest write `orig/node_modules/.vite/vitest/<hash>/results.json` inside the user's repo (even with `XDG_CACHE_HOME` overridden).
   - **Verified Fix:** Pass `--no-cache` to Vitest (`--cacheDirectory=<shadow>/.jest-cache` for Jest) **and** construct a **shallow `node_modules` symlink farm** (a real `shadow/node_modules/` directory symlinking top-level entries except `.vite`, `.cache`, `.vitest`, taking ~1 ms in Rust), while retargeting any workspace package symlink whose target resolves inside `<orig_root>` to `<shadow_root>/<rel_path>`.
2. **Python Editable-Install `.pth` & PEP 660 `MetaPathFinder` Trap:**
   - Verified empirically across Hatchling `.pth`, Setuptools strict symlink trees, and PEP 660 `MetaPathFinder` (`sys.meta_path[0]`): naive `PYTHONPATH` + `--import-mode=importlib` **still produces false survivors on PEP 660 `MetaPathFinder`** because `sys.meta_path[0]` runs before `sys.path`.
   - **Verified Fix (`_proofdiff_iso` pytest plugin):** Injected via `PYTHONPATH=<plugin_dir>:<shadow>/src:<shadow>` + `PYTHONDONTWRITEBYTECODE=1` + `-p _proofdiff_iso` (intentionally without forcing `--import-mode=importlib`, which alters test module `__name__` semantics in repos like `pallets/click`). On load, it rewrites/drops `<orig_root>` entries from `sys.path`, strips editable `sys.meta_path` finders targeting `<orig_root>`, and purges pre-loaded `sys.modules` originating from `<orig_root>` (outside `.venv`). **0 ms overhead, zero `.venv` copying, 100% kill fidelity across all 3 editable modes.**

### 5.4 Crash, `Ctrl+C`, Timeout & `SIGKILL` Safety Invariants
1. **Structural Zero-Write (`assert_within_shadow`):** Every write inside a worker requires an absolute path strictly inside `shadow_root` (rejecting relative paths, `shadow_root` itself, any `..` segment, trailing-slash tricks, and walking every component inside `shadow_root` with `symlink_metadata` to forbid broken, intermediate, chained, or target symlinks).
2. **Process-Group Termination (`killpg`):** Every child test runner spawns in its own process group (`CommandExt::process_group(0)` on Unix; Job Object on Windows). Timeout (`max(5s, 3 × baseline_ms)`) or cancellation sends `SIGTERM` to `-pgid` → `300 ms` grace → `SIGKILL` to `-pgid` → `waitpid`. Empirically verified on an infinite-loop Vitest mutant with **0 orphan processes**.
3. **RAII + Signal Handler + Startup Orphan Sweeper:** `ShadowPoolGuard` kills active PGIDs and removes `/tmp/proofdiff-<pid>-<ulid>` on `Drop`, `SIGINT`, and `SIGTERM`. To guarantee cleanliness even after `SIGKILL` (`kill -9`), every `proofdiff` run sweeps stale `/tmp/proofdiff-*` directories whose `<pid>` is dead (`ESRCH`) and older than 10 seconds.

---

## 6. Frozen Contracts for M1–M4

- **M1 (`proofdiff scan`, <100 ms):** Uses `LanguageAdapter::scan_smells` + `ChangedHunk::deleted_lines` to detect all 6 `SmellKind`s (`AssertionlessTest`, `TautologicalAssertion`, `SelfMockingUnderTest`, `SilentCatchBlock`, `RemovedAssertionInRefactor`, `UnvalidatedRouteHandler`).
- **M2 (`proofdiff run`, 5–20 s/PR):** Implements `TestRunner` for Vitest, Jest, and Pytest atop Strategy A Shadow Pool, with import-graph affected-test mapping, parallel worker scheduling, timeout + stillborn classification, and rich terminal/JSON diff output.
- **M3 (`proofdiff mcp` + GitHub Action):** Serves `scan_diff_smells` and `mutate_diff` over MCP stdio and ships a GitHub Action rendering a clean **PR Proof Card** (Diff Mutation Score, Test Smells, Surviving Mutants, Blast Radius, and Anti-Misguidance Spec Check).
- **M4 (Empirical Benchmark & Launch):** Real *"Coverage Theater"* fixture suite (95%+ line coverage vs <40% mutation score), open-source repo benchmark data, green CI, visual README, and profile update.
