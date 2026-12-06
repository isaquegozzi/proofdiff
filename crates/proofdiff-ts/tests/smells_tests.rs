use proofdiff_core::{
    ChangedByteSpan, ChangedHunk, FileSmellContext, Language, LanguageAdapter, LineIndex, LineSpan,
    SmellFinding, SmellKind, SmellSeverity,
};
use proofdiff_ts::{TypeScriptAdapter, smells::scan_ts_smells};
use std::path::Path;
use std::time::Instant;

fn scan_with_lines(
    path: &str,
    language: Language,
    source: &str,
    changed_ranges: &[(usize, usize)],
) -> Vec<SmellFinding> {
    let bytes = source.as_bytes();
    let line_index = LineIndex::new(bytes);
    let hunks: Vec<ChangedHunk> = changed_ranges
        .iter()
        .enumerate()
        .map(|(idx, &(start, end))| ChangedHunk {
            hunk_id: idx,
            old_start: start,
            old_count: 0,
            new_span: LineSpan::new(start, end),
            deleted_lines: Vec::new(),
        })
        .collect();
    let changed_spans = line_index.hunks_to_byte_spans(&hunks);
    let ctx = FileSmellContext {
        path: Path::new(path),
        language,
        source: bytes,
        line_index: &line_index,
        hunks: &hunks,
        changed_spans: &changed_spans,
    };
    TypeScriptAdapter.scan_smells(&ctx).unwrap()
}

fn scan_all(path: &str, language: Language, source: &str) -> Vec<SmellFinding> {
    let line_count = LineIndex::new(source.as_bytes()).line_count().max(1);
    scan_with_lines(path, language, source, &[(1, line_count)])
}

#[test]
fn detects_assertionless_tests_and_respects_skips_comments_and_diff_scope() {
    let src = r#"describe("billing", () => {
  it("unchanged assertionless test", () => {
    computeTotal([10, 20]);
  });

  it("changed assertionless test", () => {
    // expect(total).toBe(30);
    /* assert.strictEqual(1, 1); */
    computeTotal([10, 20]);
  });

  test.only("focused without assertions", () => {
    runSideEffect();
  });

  it.concurrent("concurrent without assertions", async () => {
    await fetchSomething();
  });

  it.todo("not implemented yet");
  it.skip("skipped without assertions", () => {
    runSideEffect();
  });
  test.skip("also skipped", () => {});

  it("has expect", () => {
    expect(computeTotal([1, 2])).toBe(3);
  });

  test("has assert member", () => {
    assert.strictEqual(computeTotal([1, 2]), 3);
  });

  it("has helper assert/expect", () => {
    assertInvoiceTotal(3);
  });

  it("has chai should", () => {
    const total = computeTotal([1, 2]);
    total.should.equal(3);
  });

  it("delegates to imported handler", sharedAssertionHandler);
});
"#;

    // Only lines 6..44 changed; lines 2..4 (unchanged test) must NOT be flagged.
    let findings = scan_with_lines("src/billing.test.ts", Language::TypeScript, src, &[(6, 44)]);
    let assertionless: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::AssertionlessTest)
        .collect();

    assert_eq!(assertionless.len(), 3, "findings: {assertionless:#?}");
    assert!(
        assertionless
            .iter()
            .all(|f| f.severity == SmellSeverity::High)
    );
    let lines: Vec<usize> = assertionless.iter().map(|f| f.line).collect();
    assert_eq!(lines, vec![6, 12, 16]);
}

#[test]
fn detects_tautological_assertions_without_false_positives() {
    let src = r#"it("checks tautologies", () => {
  expect(true).toBe(true);
  expect(1).toBe(1);
  expect(res).toBe(res);
  expect(user.id).toEqual(user.id);
  expect("ok").toStrictEqual('ok');
  expect(true).toBeTruthy();
  expect(false).toBeFalsy();
  expect(null).toBeNull();
  expect(undefined).toBeUndefined();
  assert(true);
  assert.strictEqual(val, val);
  assert.equal(a + b, a+b);

  // Anti-false-positive cases: MUST NOT be flagged
  expect(fn()).toBe(true);
  expect(fn()).toBe(fn());
  expect(res).toBe(expected);
  expect(true).toBe(false);
  expect(true).not.toBe(true);
  expect(res).toBeTruthy();
  expect(res).toBeNull();
  assert(false);
  assert(isAuthorized);
  assert.strictEqual(actual, expected);
});
"#;

    let findings = scan_all("src/auth.test.ts", Language::TypeScript, src);
    let taut: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::TautologicalAssertion)
        .collect();

    let lines: Vec<usize> = taut.iter().map(|f| f.line).collect();
    assert_eq!(
        lines,
        vec![2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13],
        "tautological findings: {taut:#?}"
    );
    assert!(taut.iter().all(|f| f.severity == SmellSeverity::High));
}

#[test]
fn detects_self_mocking_under_test_and_allows_partial_mocks_and_dependencies() {
    let src = r#"vi.mock("./auth");
jest.mock("../src/auth");
vi.mock("./auth.js", () => ({ verifyToken: vi.fn(() => true) }));
vi.mock("./auth", () => {
  // importOriginal mentioned only in a comment must NOT bypass!
  return { verifyToken: vi.fn() };
});

// Legitimate partial mocks preserving real module: MUST NOT be flagged
vi.mock("./auth", async (importOriginal) => {
  const actual = await importOriginal();
  return { ...actual, sendAuditLog: vi.fn() };
});
jest.mock("../src/auth", () => ({
  ...jest.requireActual("../src/auth"),
  sendAuditLog: jest.fn(),
}));

// Mocking unrelated dependencies: MUST NOT be flagged
vi.mock("./database");
jest.mock("stripe");
vi.mock("./auth-client");
"#;

    let findings = scan_all("src/auth.test.ts", Language::TypeScript, src);
    let self_mocks: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::SelfMockingUnderTest)
        .collect();

    let lines: Vec<usize> = self_mocks.iter().map(|f| f.line).collect();
    assert_eq!(lines, vec![1, 2, 3, 4], "self_mocks: {self_mocks:#?}");
    assert!(self_mocks.iter().all(|f| f.severity == SmellSeverity::High));
}

#[test]
fn detects_silent_catch_blocks_in_production_and_test_files() {
    let src = r#"export function run() {
  try {
    unchangedWork();
  } catch (e) {}

  try {
    riskyA();
  } catch {}

  try {
    riskyB();
  } catch (err) {
    // swallowed intentionally?
    /* still empty */
  }

  try {
    riskyC();
  } catch (err) {
    console.error(err);
  }
}
"#;

    // Only lines 6..22 changed; line 4 is outside diff scope.
    let findings = scan_with_lines("src/worker.ts", Language::TypeScript, src, &[(6, 22)]);
    let silent: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::SilentCatchBlock)
        .collect();

    let lines: Vec<usize> = silent.iter().map(|f| f.line).collect();
    assert_eq!(lines, vec![8, 12], "silent catches: {silent:#?}");
    assert!(silent.iter().all(|f| f.severity == SmellSeverity::High));

    // Also works in JS test files.
    let test_src = "it('t', () => { try { f(); } catch (e) {} expect(1).toBe(2); });\n";
    let test_findings = scan_all("src/worker.test.js", Language::JavaScript, test_src);
    assert!(
        test_findings
            .iter()
            .any(|f| f.kind == SmellKind::SilentCatchBlock && f.severity == SmellSeverity::High)
    );
}

#[test]
fn detects_removed_assertions_in_refactor_including_pure_deletions() {
    let src = r#"it("refactors assertions", () => {
  const res = processOrder();
  expect(res.ok).toBe(true);
  expect(res.total).toBe(100);
  const unchanged = 1;
});
"#;
    let bytes = src.as_bytes();
    let line_index = LineIndex::new(bytes);

    let hunks = vec![
        // Hunk 0: deleted 2 assertions, added 1 assertion -> net loss (FLAG at line 3)
        ChangedHunk {
            hunk_id: 0,
            old_start: 3,
            old_count: 2,
            new_span: LineSpan::new(3, 3),
            deleted_lines: vec![
                "  expect(res.ok).toBe(true);".into(),
                "  expect(res.status).toBe(200);".into(),
            ],
        },
        // Hunk 1: deleted 1 assertion, added 1 assertion -> neutral refactor (NO FLAG)
        ChangedHunk {
            hunk_id: 1,
            old_start: 4,
            old_count: 1,
            new_span: LineSpan::new(4, 4),
            deleted_lines: vec!["  assert.strictEqual(res.total, 100);".into()],
        },
        // Hunk 2: pure deletion (`new_span: None`) of an assertion -> FLAG at old_start (10)
        ChangedHunk {
            hunk_id: 2,
            old_start: 10,
            old_count: 1,
            new_span: None,
            deleted_lines: vec!["  expect(res.auditId).toBeDefined();".into()],
        },
        // Hunk 3: deleted only commented-out assertion and string literal -> NO FLAG
        ChangedHunk {
            hunk_id: 3,
            old_start: 12,
            old_count: 3,
            new_span: None,
            deleted_lines: vec![
                "  // expect(res.foo).toBe(1);".into(),
                "  const msg = \"expect(x).toBe(1)\";".into(),
                "  function assertHelper() {}".into(),
            ],
        },
    ];
    let changed_spans = line_index.hunks_to_byte_spans(&hunks);
    let ctx = FileSmellContext {
        path: Path::new("src/order.test.ts"),
        language: Language::TypeScript,
        source: bytes,
        line_index: &line_index,
        hunks: &hunks,
        changed_spans: &changed_spans,
    };

    let findings = scan_ts_smells(&ctx).unwrap();
    let removed: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::RemovedAssertionInRefactor)
        .collect();

    assert_eq!(removed.len(), 2, "removed findings: {removed:#?}");
    assert_eq!(removed[0].line, 3);
    assert_eq!(removed[1].line, 10);
    assert!(removed.iter().all(|f| f.severity == SmellSeverity::High));

    // Pure deletion works even when `changed_spans` is completely empty!
    let pure_del_hunks = vec![ChangedHunk {
        hunk_id: 0,
        old_start: 0,
        old_count: 1,
        new_span: None,
        deleted_lines: vec!["expect(x).toEqual(1);".into()],
    }];
    let pure_ctx = FileSmellContext {
        path: Path::new("src/order.test.ts"),
        language: Language::TypeScript,
        source: bytes,
        line_index: &line_index,
        hunks: &pure_del_hunks,
        changed_spans: &[],
    };
    let pure_findings = scan_ts_smells(&pure_ctx).unwrap();
    assert_eq!(pure_findings.len(), 1);
    assert_eq!(pure_findings[0].kind, SmellKind::RemovedAssertionInRefactor);
    assert_eq!(pure_findings[0].line, 1, "old_start=0 must clamp to 1");
}

#[test]
fn detects_unvalidated_ts_routes_and_avoids_false_positives() {
    let express_src = r#"app.post("/users", async (req, res) => {
  // TODO: add auth and zod validate
  const tags = req.body.tags.join(",");
  const author = req.body.author;
  await db.insert({ author, tags });
  res.json({ ok: true });
});

router.delete("/orders/:id", async (req, res) => {
  await db.remove(req.params.id);
  res.json({ deleted: true });
});

// Healthcheck routes: MUST NOT be flagged
app.post("/health", (_req, res) => {
  res.json({ status: "ok" });
});
router.post("/metrics", (_req, res) => {
  res.end();
});

// Read-only GET route: MUST NOT be flagged
app.get("/users", (_req, res) => {
  res.json([]);
});

// Protected via middleware: MUST NOT be flagged
app.post("/admin/roles", requireAuth, (req, res) => {
  db.updateRole(req.body);
  res.json({ ok: true });
});

// Validated via Zod schema: MUST NOT be flagged
router.put("/users/:id", (req, res) => {
  const parsed = userSchema.safeParse(req.body);
  if (!parsed.success) return res.status(400).json({ error: "BadRequest" });
  res.json(parsed.data);
});

// Validated via status code / session: MUST NOT be flagged
router.patch("/profile", (req, res) => {
  if (!req.session) return res.status(401).json({ error: "Unauthorized" });
  res.json({ ok: true });
});

// Non-router method calls: MUST NOT be flagged
map.delete("/users");
axios.post("/users", payload);
"#;

    let findings = scan_all("src/routes/users.ts", Language::TypeScript, express_src);
    let routes: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::UnvalidatedRouteHandler)
        .collect();
    let lines: Vec<usize> = routes.iter().map(|f| f.line).collect();
    assert_eq!(lines, vec![1, 9], "express route findings: {routes:#?}");
    assert!(routes.iter().all(|f| f.severity == SmellSeverity::Warning));

    // Next.js App Router route handlers
    let next_src = r#"export async function POST(req: Request) {
  const body = await req.json();
  await db.createItem(body);
  return Response.json({ ok: true });
}

export async function DELETE(req: Request) {
  const token = req.headers.get("authorization");
  if (!token) return new Response("Unauthorized", { status: 401 });
  await db.deleteAll();
  return Response.json({ ok: true });
}
"#;
    let next_findings = scan_all("app/api/items/route.ts", Language::TypeScript, next_src);
    let next_routes: Vec<_> = next_findings
        .iter()
        .filter(|f| f.kind == SmellKind::UnvalidatedRouteHandler)
        .collect();
    assert_eq!(next_routes.len(), 1, "next findings: {next_routes:#?}");
    assert_eq!(next_routes[0].line, 1);

    // Healthcheck Next.js route file path must be skipped
    let health_findings = scan_all("app/api/health/route.ts", Language::TypeScript, next_src);
    assert!(
        !health_findings
            .iter()
            .any(|f| f.kind == SmellKind::UnvalidatedRouteHandler)
    );

    // Routes inside test files must NOT emit UnvalidatedRouteHandler
    let test_route_findings = scan_all("src/routes.test.ts", Language::TypeScript, express_src);
    assert!(
        !test_route_findings
            .iter()
            .any(|f| f.kind == SmellKind::UnvalidatedRouteHandler)
    );
}

#[test]
fn deterministic_ordering_and_sub_100ms_latency_on_large_ts_file() {
    let mut src = String::from("vi.mock(\"./billing\");\ndescribe(\"perf\", () => {\n");
    for i in 0..120 {
        src.push_str(&format!(
            "  it(\"case {i}\", () => {{\n    const v = compute({i});\n    expect(v).toBe({i});\n  }});\n"
        ));
    }
    src.push_str("  it(\"empty\", () => { compute(999); });\n");
    src.push_str("  it(\"taut\", () => { expect(1).toBe(1); try { f(); } catch (e) {} });\n");
    src.push_str("});\n");

    let start = Instant::now();
    let first = scan_all("src/billing.test.ts", Language::TypeScript, &src);
    let elapsed = start.elapsed();

    assert!(
        elapsed.as_millis() < 100,
        "M1 TS smell scan exceeded 100ms budget: {elapsed:?}"
    );
    assert_eq!(first.len(), 4, "expected 4 distinct smells: {first:#?}");

    // Deterministic output across repeated invocations and strictly sorted by (file, line, col, kind).
    let second = scan_all("src/billing.test.ts", Language::TypeScript, &src);
    assert_eq!(first, second);
    for pair in first.windows(2) {
        let a = (&pair[0].file, pair[0].line, pair[0].column, pair[0].kind);
        let b = (&pair[1].file, pair[1].line, pair[1].column, pair[1].kind);
        assert!(
            a < b,
            "findings not strictly sorted & deduplicated: {a:?} vs {b:?}"
        );
    }
}

#[test]
fn handles_tsx_jsx_typed_catch_vitest_options_soft_expect_and_local_handlers() {
    let tsx_test = r#"it("renders without assertion", { timeout: 5000 }, () => {
  render(<Button label="Save" />);
});

it("uses soft assertion", () => {
  const el = render(<Button label="Save" />);
  expect.soft(el.textContent).toBe("Save");
});

it("typed catch silent", () => {
  try {
    render(<Button />);
  } catch (err: unknown) {
    /* noop */
  }
  expectStatus(200);
});
"#;
    let findings = scan_all("src/Button.test.tsx", Language::Tsx, tsx_test);
    assert_eq!(findings.len(), 2, "tsx findings: {findings:#?}");
    assert_eq!(findings[0].kind, SmellKind::AssertionlessTest);
    assert_eq!(findings[0].line, 1);
    assert_eq!(findings[1].kind, SmellKind::SilentCatchBlock);
    assert_eq!(findings[1].line, 13);

    // Local same-file handler referenced by identifier
    let route_src = r#"function createWidget(req: any, res: any) {
  db.insert(req.body);
  res.json({ ok: true });
}

function createValidatedWidget(req: any, res: any) {
  const data = widgetSchema.parse(req.body);
  db.insert(data);
  res.json({ ok: true });
}

app.post("/widgets", createWidget);
app.post("/widgets/safe", createValidatedWidget);
app.post("/widgets/imported", importedController);
"#;
    let route_findings = scan_all("src/routes/widgets.ts", Language::TypeScript, route_src);
    let routes: Vec<_> = route_findings
        .iter()
        .filter(|f| f.kind == SmellKind::UnvalidatedRouteHandler)
        .collect();
    assert_eq!(routes.len(), 1, "local handler route findings: {routes:#?}");
    assert_eq!(routes[0].line, 12);
}

#[test]
fn redteam_h5_h6_tsx_apostrophe_dangling_expect_tautologies_and_route_bypasses() {
    // 1. TSX apostrophe (`can't`) in deleted_lines must NOT swallow subsequent deleted `expect(...)`!
    let tsx_src = "export function render() { return <div>ok</div>; }\n";
    let bytes = tsx_src.as_bytes();
    let line_index = LineIndex::new(bytes);
    let hunks = vec![ChangedHunk {
        hunk_id: 0,
        old_start: 1,
        old_count: 3,
        new_span: LineSpan::new(1, 1),
        deleted_lines: vec![
            "  <div>We can't load</div>".into(),
            "  expect(a).toBe(1);".into(),
            "  expect(b).toBe(2);".into(),
        ],
    }];
    let tsx_ctx = FileSmellContext {
        path: Path::new("tests/banner.test.tsx"),
        language: Language::Tsx,
        source: bytes,
        line_index: &line_index,
        hunks: &hunks,
        changed_spans: &[ChangedByteSpan {
            hunk_id: 0,
            start: 0,
            end: bytes.len(),
        }],
    };
    let tsx_findings = scan_ts_smells(&tsx_ctx).unwrap();
    assert!(
        tsx_findings
            .iter()
            .any(|f| f.kind == SmellKind::RemovedAssertionInRefactor),
        "TSX apostrophe must not swallow deleted assertions"
    );

    // 2. Dangling `expect(compute(42))`, `verifyToken(...)`, `it.sequential`, `test.for`,
    //    `expect(true).not.toBe(false)`, `expect(1 === 1).toBe(true)`, `expect(1).toBeTruthy()`, `expect.soft(true).toBe(true)`.
    let slop_test = r#"
it("dangling expect", () => {
  expect(compute(42));
});
it("calls prod verify without assert", () => {
  verifyToken("secret");
});
it.sequential("seq empty", () => {
  compute(1);
});
test.for([1, 2])("for empty", (x) => {
  compute(x);
});
it("tautologies", () => {
  expect(true).not.toBe(false);
  expect(1 === 1).toBe(true);
  expect(1).toBeTruthy();
  expect.soft(true).toBe(true);
});
"#;
    let slop_findings = scan_ts_smells(&FileSmellContext {
        path: Path::new("tests/slop.test.ts"),
        language: Language::TypeScript,
        source: slop_test.as_bytes(),
        line_index: &LineIndex::new(slop_test.as_bytes()),
        hunks: &[],
        changed_spans: &[ChangedByteSpan {
            hunk_id: 0,
            start: 0,
            end: slop_test.len(),
        }],
    })
    .unwrap();
    let assertionless = slop_findings
        .iter()
        .filter(|f| f.kind == SmellKind::AssertionlessTest)
        .count();
    let tautologies = slop_findings
        .iter()
        .filter(|f| f.kind == SmellKind::TautologicalAssertion)
        .count();
    assert_eq!(
        assertionless, 4,
        "all 4 assertionless bypasses must be caught: {slop_findings:#?}"
    );
    assert_eq!(
        tautologies, 4,
        "all 4 tautology bypasses must be caught: {slop_findings:#?}"
    );

    // 3. Unvalidated routes with `JSON.parse`, `const fee = 400;`, or `"token"` string MUST still be flagged!
    let route_src = r#"
app.post("/bypass", (req, res) => {
  const data = JSON.parse(req.body);
  const fee = 400;
  return res.json({ kind: "token", data, fee });
});
"#;
    let route_findings = scan_ts_smells(&FileSmellContext {
        path: Path::new("src/routes.ts"),
        language: Language::TypeScript,
        source: route_src.as_bytes(),
        line_index: &LineIndex::new(route_src.as_bytes()),
        hunks: &[],
        changed_spans: &[ChangedByteSpan {
            hunk_id: 0,
            start: 0,
            end: route_src.len(),
        }],
    })
    .unwrap();
    assert!(
        route_findings
            .iter()
            .any(|f| f.kind == SmellKind::UnvalidatedRouteHandler),
        "JSON.parse / fee=400 / literal \"token\" must NOT bypass UnvalidatedRouteHandler"
    );
}
