use proofdiff_core::{
    ChangedByteSpan, ChangedHunk, FileSmellContext, Language, LanguageAdapter, LineIndex, LineSpan,
    SmellFinding, SmellKind, SmellSeverity,
};
use proofdiff_py::{PythonAdapter, smells::scan_py_smells};
use std::path::Path;
use std::time::Instant;

fn scan_with_lines(
    path: &str,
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
        language: Language::Python,
        source: bytes,
        line_index: &line_index,
        hunks: &hunks,
        changed_spans: &changed_spans,
    };
    PythonAdapter.scan_smells(&ctx).unwrap()
}

fn scan_all(path: &str, source: &str) -> Vec<SmellFinding> {
    let line_count = LineIndex::new(source.as_bytes()).line_count().max(1);
    scan_with_lines(path, source, &[(1, line_count)])
}

#[test]
fn detects_assertionless_python_tests_and_respects_decorators_comments_and_diff_scope() {
    let src = r#"def test_unchanged_empty():
    do_work()

def test_changed_no_assert():
    """assert True"""
    # assert 1 == 1
    do_work()

async def test_async_no_assert():
    await do_async_work()

@pytest.mark.skip(reason="wip")
def test_skipped_pytest():
    do_work()

@pytest.mark.skipif(True, reason="platform")
def test_skipif_pytest():
    do_work()

@unittest.skip("legacy")
def test_skipped_unittest():
    do_work()

@pytest.mark.xfail
def test_xfail_pytest():
    do_work()

def test_with_assert():
    assert compute(2) == 4

def test_with_pytest_raises():
    with pytest.raises(ValueError):
        compute(-1)

def test_with_pytest_warns():
    with pytest.warns(UserWarning):
        deprecated_fn()

def test_with_mock_assert(mock_svc):
    run(mock_svc)
    mock_svc.assert_called_once()

def test_with_helper_assert():
    res = compute(2)
    assert_valid_result(res)

def test_with_helper_assert():
    assert_signature("sig")

class TestSuite:
    def test_unittest_assert(self):
        self.assertEqual(compute(2), 4)

    def test_class_missing_assert(self):
        compute(2)
"#;

    // Only lines 4..55 changed; lines 1..2 (unchanged test) must NOT be flagged.
    let findings = scan_with_lines("tests/test_billing.py", src, &[(4, 55)]);
    let assertionless: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::AssertionlessTest)
        .collect();

    let lines: Vec<usize> = assertionless.iter().map(|f| f.line).collect();
    assert_eq!(lines, vec![4, 9, 54], "assertionless: {assertionless:#?}");
    assert!(
        assertionless
            .iter()
            .all(|f| f.severity == SmellSeverity::High)
    );
}

#[test]
fn detects_tautological_python_assertions_without_false_positives() {
    let src = r#"def test_tautologies(self):
    assert True
    assert not False
    assert x == x
    assert x is x
    assert 42 == 42
    assert "ok" == 'ok'
    self.assertEqual(res, res)
    self.assertTrue(True)
    self.assertFalse(False)

    # Anti-false-positive cases: MUST NOT be flagged
    assert False
    assert func() == True
    assert func() == func()
    assert x == y
    assert x is None
    self.assertEqual(actual, expected)
    self.assertTrue(is_valid)
    self.assertTrue(False)
    self.assertFalse(has_error)
"#;

    let findings = scan_all("tests/test_auth.py", src);
    let taut: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::TautologicalAssertion)
        .collect();

    let lines: Vec<usize> = taut.iter().map(|f| f.line).collect();
    assert_eq!(
        lines,
        vec![2, 3, 4, 5, 6, 7, 8, 9, 10],
        "tautological findings: {taut:#?}"
    );
    assert!(taut.iter().all(|f| f.severity == SmellSeverity::High));
}

#[test]
fn detects_self_mocking_under_test_and_allows_external_io_boundaries() {
    let src = r#"@patch("pkg.billing.calc_total")
def test_patched_decorator(mock_calc):
    assert mock_calc() == 0

def test_patched_ctx(monkeypatch):
    with patch("billing.apply_discount", return_value=10):
        assert billing.apply_discount(100) == 10
    monkeypatch.setattr(billing, "apply_discount", lambda x: 0)
    monkeypatch.setattr("pkg.billing.compute_cost", lambda x: 0)

# Legitimate external IO mocks inside billing module: MUST NOT be flagged
@patch("pkg.billing.requests.post")
@patch("billing.httpx.AsyncClient")
@patch("billing.urllib.request.urlopen")
@patch("billing.db.save")
@patch("billing.session.commit")
@patch("billing.redis.get")
@patch("billing.stripe.Charge.create")
@patch("billing.time.sleep")
@patch("billing.datetime")
@patch("billing.os.getenv")
@patch("billing.subprocess.run")
@patch("billing.open")
@patch("billing.send_receipt")
@patch("billing.fetch_exchange_rate")
@patch("billing.http_client")
@patch("pkg.other_module.calc_total")
@patch("pkg.billing.calc_total", wraps=billing.calc_total)
def test_legit_io_mocks(monkeypatch):
    monkeypatch.setattr(billing, "send_email", lambda *a: None)
    monkeypatch.setattr(requests, "post", lambda *a: None)
    assert True == False
"#;

    // Works for both `test_billing.py` and `billing_test.py`
    for path in ["tests/test_billing.py", "pkg/billing_test.py"] {
        let findings = scan_all(path, src);
        let self_mocks: Vec<_> = findings
            .iter()
            .filter(|f| f.kind == SmellKind::SelfMockingUnderTest)
            .collect();
        let lines: Vec<usize> = self_mocks.iter().map(|f| f.line).collect();
        assert_eq!(
            lines,
            vec![1, 6, 8, 9],
            "path={path} self_mocks: {self_mocks:#?}"
        );
        assert!(self_mocks.iter().all(|f| f.severity == SmellSeverity::High));
    }
}

#[test]
fn detects_silent_except_blocks_with_broad_vs_specific_severity() {
    let src = r#"def unchanged():
    try:
        work()
    except:
        pass

def changed():
    try:
        a()
    except:
        pass

    try:
        b()
    except Exception as e:
        # silently ignored
        ...

    try:
        c()
    except BaseException:
        pass

    try:
        d()
    except KeyError:
        pass

    try:
        e()
    except (ValueError, KeyError) as err:
        ...

    try:
        f()
    except KeyError as err:
        logger.warning("missing key: %s", err)
"#;

    // Only lines 7..37 changed; line 4 is unchanged.
    let findings = scan_with_lines("app/worker.py", src, &[(7, 37)]);
    let silent: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::SilentCatchBlock)
        .collect();

    let summary: Vec<(usize, SmellSeverity)> =
        silent.iter().map(|f| (f.line, f.severity)).collect();
    assert_eq!(
        summary,
        vec![
            (10, SmellSeverity::High),
            (15, SmellSeverity::High),
            (21, SmellSeverity::High),
            (26, SmellSeverity::Warning),
            (31, SmellSeverity::Warning),
        ],
        "silent excepts: {silent:#?}"
    );
}

#[test]
fn detects_removed_python_assertions_in_refactor_and_pure_deletions() {
    let src = r#"def test_order():
    res = process_order()
    assert res.ok
    assert res.total == 100
    return res
"#;
    let bytes = src.as_bytes();
    let line_index = LineIndex::new(bytes);

    let hunks = vec![
        // Hunk 0: deleted 2 assertions, added 1 -> FLAG at line 3
        ChangedHunk {
            hunk_id: 0,
            old_start: 3,
            old_count: 2,
            new_span: LineSpan::new(3, 3),
            deleted_lines: vec![
                "    assert res.ok".into(),
                "    assert res.status == 200".into(),
            ],
        },
        // Hunk 1: deleted 1 assertion, added 1 -> neutral refactor (NO FLAG)
        ChangedHunk {
            hunk_id: 1,
            old_start: 4,
            old_count: 1,
            new_span: LineSpan::new(4, 4),
            deleted_lines: vec!["    self.assertEqual(res.total, 100)".into()],
        },
        // Hunk 2: pure deletion (`new_span: None`) of assertion -> FLAG at old_start (12)
        ChangedHunk {
            hunk_id: 2,
            old_start: 12,
            old_count: 1,
            new_span: None,
            deleted_lines: vec!["    mock_db.assert_called_once()".into()],
        },
        // Hunk 3: deleted only comments / strings / def -> NO FLAG
        ChangedHunk {
            hunk_id: 3,
            old_start: 15,
            old_count: 3,
            new_span: None,
            deleted_lines: vec![
                "    # assert res.ok".into(),
                "    msg = \"assert res.ok\"".into(),
                "    def assert_helper():".into(),
            ],
        },
    ];
    let changed_spans = line_index.hunks_to_byte_spans(&hunks);
    let ctx = FileSmellContext {
        path: Path::new("tests/test_order.py"),
        language: Language::Python,
        source: bytes,
        line_index: &line_index,
        hunks: &hunks,
        changed_spans: &changed_spans,
    };

    let findings = scan_py_smells(&ctx).unwrap();
    let removed: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::RemovedAssertionInRefactor)
        .collect();

    assert_eq!(removed.len(), 2, "removed findings: {removed:#?}");
    assert_eq!(removed[0].line, 3);
    assert_eq!(removed[1].line, 12);
    assert!(removed.iter().all(|f| f.severity == SmellSeverity::High));
}

#[test]
fn detects_unvalidated_python_routes_and_avoids_false_positives() {
    let src = r#"from pydantic import BaseModel

class CreateOrderModel(BaseModel):
    amount: int

@app.post("/users")
def create_user(data: dict):
    """TODO: add auth and validate"""
    # verify token later
    author = data.get("author")
    return save_user(author)

@router.delete("/items/{item_id}")
async def delete_item(item_id: str, request: Request):
    return await db.delete(item_id)

@bp.route("/payments", methods=["POST"])
def create_payment():
    return process_payment()

@auth_router.put("/settings")
def update_settings(raw: dict):
    return save_settings(raw)

# Healthcheck paths: MUST NOT be flagged
@app.post("/health")
def health():
    return {"ok": True}

@router.post("/metrics")
def metrics():
    return {"ok": True}

# Read-only GET routes: MUST NOT be flagged
@app.get("/users")
def list_users():
    return []

@bp.route("/users", methods=["GET"])
def get_users():
    return []

# Protected via decorator: MUST NOT be flagged
@app.post("/admin/ban")
@login_required
def ban_user():
    return do_ban()

@router.delete("/admin/wipe")
@require_permission("admin")
def wipe():
    return do_wipe()

# Protected via Depends(...): MUST NOT be flagged
@router.post("/orders")
def create_order_dep(user=Depends(get_current_user)):
    return save_order(user)

# Validated via local BaseModel subclass: MUST NOT be flagged
@app.post("/orders-typed")
def create_order_typed(body: CreateOrderModel):
    return save_order(body)

# Validated via imported Schema / Payload type: MUST NOT be flagged
@app.patch("/profile")
def update_profile(payload: UpdateProfilePayload):
    return save_profile(payload)

# Raw Request validated in body via .model_validate / HTTPException: MUST NOT be flagged
@app.post("/webhooks")
async def handle_webhook(request: Request):
    raw = await request.json()
    parsed = WebhookSchema.model_validate(raw)
    return process(parsed)

@bp.route("/secret", methods=["DELETE"])
def delete_secret():
    if not current_user:
        abort(401)
    return wipe_secret()
"#;

    let findings = scan_all("app/routes/api.py", src);
    let routes: Vec<_> = findings
        .iter()
        .filter(|f| f.kind == SmellKind::UnvalidatedRouteHandler)
        .collect();

    let lines: Vec<usize> = routes.iter().map(|f| f.line).collect();
    assert_eq!(lines, vec![6, 13, 17, 21], "route findings: {routes:#?}");
    assert!(routes.iter().all(|f| f.severity == SmellSeverity::Warning));

    // Routes inside test files must NOT emit UnvalidatedRouteHandler
    let test_findings = scan_all("tests/test_api.py", src);
    assert!(
        !test_findings
            .iter()
            .any(|f| f.kind == SmellKind::UnvalidatedRouteHandler)
    );
}

#[test]
fn deterministic_ordering_and_sub_100ms_latency_on_large_python_file() {
    let mut src =
        String::from("@patch(\"pkg.billing.calc_total\")\ndef test_m(m):\n    assert m() == 0\n\n");
    for i in 0..120 {
        src.push_str(&format!(
            "def test_case_{i}():\n    val = compute({i})\n    assert val == {i}\n\n"
        ));
    }
    src.push_str("def test_empty():\n    compute(999)\n\n");
    src.push_str("def test_taut_and_except():\n    assert True\n    try:\n        run()\n    except:\n        pass\n");

    let start = Instant::now();
    let first = scan_all("tests/test_billing.py", &src);
    let elapsed = start.elapsed();

    assert!(
        elapsed.as_millis() < 100,
        "M1 Python smell scan exceeded 100ms budget: {elapsed:?}"
    );
    assert_eq!(first.len(), 4, "expected 4 distinct smells: {first:#?}");

    let second = scan_all("tests/test_billing.py", &src);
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
fn handles_parametrize_route_dependencies_parse_obj_and_empty_spans_pure_deletion() {
    let param_test = r#"@pytest.mark.parametrize("amount", [10, 20])
def test_parametrized_missing_assert(amount):
    compute_tax(amount)
"#;
    let findings = scan_all("tests/test_tax.py", param_test);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, SmellKind::AssertionlessTest);
    assert_eq!(findings[0].line, 2);

    let route_edge = r#"@app.post("/deps", dependencies=[Depends(require_auth)])
def route_with_decorator_depends(raw: dict):
    return save(raw)

@app.post("/legacy-pydantic")
async def route_with_parse_obj(request: Request):
    body = await request.json()
    model = LegacyModel.parse_obj(body)
    return save(model)
"#;
    let route_findings = scan_all("app/routes/edge.py", route_edge);
    assert!(
        route_findings.is_empty(),
        "expected no false positives: {route_findings:#?}"
    );

    // Pure deletion with empty `changed_spans` and `old_start == 0` clamps to line 1.
    let src = "def test_x():\n    assert 1 == 2\n";
    let bytes = src.as_bytes();
    let line_index = LineIndex::new(bytes);
    let hunks = vec![ChangedHunk {
        hunk_id: 0,
        old_start: 0,
        old_count: 1,
        new_span: None,
        deleted_lines: vec!["    assert result == 42".into()],
    }];
    let ctx = FileSmellContext {
        path: Path::new("tests/test_x.py"),
        language: Language::Python,
        source: bytes,
        line_index: &line_index,
        hunks: &hunks,
        changed_spans: &[],
    };
    let pure = scan_py_smells(&ctx).unwrap();
    assert_eq!(pure.len(), 1);
    assert_eq!(pure[0].kind, SmellKind::RemovedAssertionInRefactor);
    assert_eq!(pure[0].line, 1);
}

#[test]
fn redteam_h5_h6_conftest_fixture_root_pkg_patch_tuple_assert_and_fastapi_request_model() {
    // 1. `@pytest.fixture def test_client():` in `conftest.py` must NOT trigger AssertionlessTest!
    let conftest_src = "@pytest.fixture\ndef test_client():\n    return {\"client\": True}\n";
    let conftest_findings = scan_py_smells(&FileSmellContext {
        path: Path::new("tests/conftest.py"),
        language: Language::Python,
        source: conftest_src.as_bytes(),
        line_index: &LineIndex::new(conftest_src.as_bytes()),
        hunks: &[],
        changed_spans: &[ChangedByteSpan {
            hunk_id: 0,
            start: 0,
            end: conftest_src.len(),
        }],
    })
    .unwrap();
    assert!(
        conftest_findings.is_empty(),
        "conftest.py fixture must not be flagged: {conftest_findings:#?}"
    );

    // 2. `tests/test_app.py` patching `app.mailer.deliver` must NOT trigger SelfMockingUnderTest!
    let app_test_src = "from unittest.mock import patch\n\n@patch(\"app.mailer.deliver\")\ndef test_send(m):\n    assert m is not None\n";
    let app_findings = scan_py_smells(&FileSmellContext {
        path: Path::new("tests/test_app.py"),
        language: Language::Python,
        source: app_test_src.as_bytes(),
        line_index: &LineIndex::new(app_test_src.as_bytes()),
        hunks: &[],
        changed_spans: &[ChangedByteSpan {
            hunk_id: 0,
            start: 0,
            end: app_test_src.len(),
        }],
    })
    .unwrap();
    assert!(
        !app_findings
            .iter()
            .any(|f| f.kind == SmellKind::SelfMockingUnderTest),
        "root package prefix `app` in `app.mailer.deliver` must not false-positive: {app_findings:#?}"
    );

    // 3. `assert (x == 1, "tuple")` footgun, `self.assertTrue(1 == 1)`, and `verify_token` without assert!
    let slop_py = r#"
def test_verify_without_assert():
    verify_token("abc")

def test_tuple_footgun(x):
    assert (x == 1, "always truthy tuple")

class TestUnit:
    def test_unit_taut(self):
        self.assertTrue(1 == 1)
"#;
    let slop_findings = scan_py_smells(&FileSmellContext {
        path: Path::new("tests/test_slop.py"),
        language: Language::Python,
        source: slop_py.as_bytes(),
        line_index: &LineIndex::new(slop_py.as_bytes()),
        hunks: &[],
        changed_spans: &[ChangedByteSpan {
            hunk_id: 0,
            start: 0,
            end: slop_py.len(),
        }],
    })
    .unwrap();
    assert!(
        slop_findings
            .iter()
            .any(|f| f.kind == SmellKind::AssertionlessTest),
        "verify_token without assert must be flagged"
    );
    assert_eq!(
        slop_findings
            .iter()
            .filter(|f| f.kind == SmellKind::TautologicalAssertion)
            .count(),
        2,
        "tuple assert and self.assertTrue(1 == 1) must both be flagged: {slop_findings:#?}"
    );

    // 4. Refactor replacing `verify_token("abc"); assert compute(1) == 2` with `with raises(ValueError): compute(-1)`
    //    must NOT falsely report RemovedAssertionInRefactor!
    let refactor_src = "def test_ref():\n    with raises(ValueError):\n        compute(-1)\n";
    let refactor_findings = scan_py_smells(&FileSmellContext {
        path: Path::new("tests/test_ref.py"),
        language: Language::Python,
        source: refactor_src.as_bytes(),
        line_index: &LineIndex::new(refactor_src.as_bytes()),
        hunks: &[ChangedHunk {
            hunk_id: 0,
            old_start: 2,
            old_count: 2,
            new_span: LineSpan::new(2, 3),
            deleted_lines: vec![
                "    verify_token(\"abc\")".into(),
                "    assert compute(1) == 2".into(),
            ],
        }],
        changed_spans: &[ChangedByteSpan {
            hunk_id: 0,
            start: 16,
            end: refactor_src.len(),
        }],
    })
    .unwrap();
    assert!(
        !refactor_findings
            .iter()
            .any(|f| f.kind == SmellKind::RemovedAssertionInRefactor),
        "replacing 1 assert with `with raises(...)` must not flag RemovedAssertionInRefactor: {refactor_findings:#?}"
    );

    // 5. Imported FastAPI model `CreateUserRequest` must NOT flag, while `fee = 400` / `"token"` MUST flag!
    let py_routes = r#"
@app.post("/users")
def create_user(body: CreateUserRequest):
    return {"ok": True}

@app.post("/unvalidated")
def create_raw(request: Request):
    fee = 400
    return {"label": "token", "fee": fee}
"#;
    let py_route_findings = scan_py_smells(&FileSmellContext {
        path: Path::new("src/routes.py"),
        language: Language::Python,
        source: py_routes.as_bytes(),
        line_index: &LineIndex::new(py_routes.as_bytes()),
        hunks: &[],
        changed_spans: &[ChangedByteSpan {
            hunk_id: 0,
            start: 0,
            end: py_routes.len(),
        }],
    })
    .unwrap();
    let route_hits: Vec<_> = py_route_findings
        .iter()
        .filter(|f| f.kind == SmellKind::UnvalidatedRouteHandler)
        .collect();
    assert_eq!(
        route_hits.len(),
        1,
        "only /unvalidated should fire: {route_hits:#?}"
    );
    assert_eq!(route_hits[0].line, 6);
}
