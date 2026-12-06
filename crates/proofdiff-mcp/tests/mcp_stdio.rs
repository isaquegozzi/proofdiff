use proofdiff_core::{
    BlastRadius, DiffTarget, Language, Mutant, MutantExecutionResult, MutantStatus, MutationPlan,
    MutationRunReport, MutatorCategory, MutatorId, PriorityTier, ReportDisclosure, SmellFinding,
    SmellKind, SmellSeverity, SpecCheckSection, SpecCriterion, compute_fingerprint,
};
use proofdiff_mcp::{
    McpBackend, MutateDiffRequest, ScanDiffSmellsRequest, handle_jsonrpc_message,
    proof_card::PROOF_CARD_MARKER, render_pr_proof_card, serve_stdio,
};
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Mutex;

struct MockBackend {
    scan_calls: Mutex<Vec<ScanDiffSmellsRequest>>,
    mutate_calls: Mutex<Vec<MutateDiffRequest>>,
    scan_error: Option<String>,
    mutate_error: Option<String>,
}

impl MockBackend {
    fn ok() -> Self {
        Self {
            scan_calls: Mutex::new(Vec::new()),
            mutate_calls: Mutex::new(Vec::new()),
            scan_error: None,
            mutate_error: None,
        }
    }

    fn failing(msg: &str) -> Self {
        Self {
            scan_calls: Mutex::new(Vec::new()),
            mutate_calls: Mutex::new(Vec::new()),
            scan_error: Some(msg.to_string()),
            mutate_error: Some(msg.to_string()),
        }
    }
}

impl McpBackend for MockBackend {
    fn scan_diff_smells(
        &self,
        req: ScanDiffSmellsRequest,
    ) -> Result<proofdiff_core::SmellScanReport, String> {
        let target = req.target.clone();
        self.scan_calls.lock().unwrap().push(req);
        if let Some(err) = &self.scan_error {
            return Err(err.clone());
        }
        Ok(proofdiff_core::SmellScanReport {
            target,
            elapsed_ms: 14,
            files_scanned: 2,
            findings: vec![SmellFinding {
                file: PathBuf::from("tests/auth.test.ts"),
                line: 12,
                column: 5,
                kind: SmellKind::TautologicalAssertion,
                severity: SmellSeverity::High,
                message: "Assertion always passes (expect(true).toBe(true))".to_string(),
                snippet: "expect(true).toBe(true)".to_string(),
            }],
        })
    }

    fn mutate_diff(&self, req: MutateDiffRequest) -> Result<MutationRunReport, String> {
        let target = req.target.clone();
        let spec_ref = req.spec_ref.clone();
        self.mutate_calls.lock().unwrap().push(req);
        if let Some(err) = &self.mutate_error {
            return Err(err.clone());
        }
        let mut report = sample_report();
        report.target = target;
        report.spec_check.spec_ref = spec_ref;
        Ok(report)
    }
}

struct MutantSpec<'a> {
    id: &'a str,
    file: &'a str,
    line: usize,
    tier: PriorityTier,
    mutator: MutatorId,
    original: &'a str,
    replacement: &'a str,
    rationale: &'a str,
}

fn make_mutant(spec: MutantSpec<'_>) -> Mutant {
    let path = PathBuf::from(spec.file);
    Mutant {
        id: spec.id.to_string(),
        fingerprint: compute_fingerprint(
            &path,
            spec.line,
            1,
            spec.mutator,
            spec.original,
            spec.replacement,
        ),
        file: path,
        language: Language::TypeScript,
        hunk_id: 0,
        mutator: spec.mutator,
        category: spec.mutator.category(),
        tier: spec.tier,
        score: spec.tier.score(),
        edit_start: 10,
        edit_end: 20,
        line: spec.line,
        column: 1,
        end_line: spec.line,
        original: spec.original.to_string(),
        replacement: spec.replacement.to_string(),
        rationale: spec.rationale.to_string(),
    }
}

fn make_result(mutant: Mutant, status: MutantStatus) -> MutantExecutionResult {
    MutantExecutionResult {
        mutant,
        status,
        duration_ms: 120,
        tests_run: vec![PathBuf::from("src/auth.test.ts")],
        detail: "ok".to_string(),
    }
}

fn sample_report() -> MutationRunReport {
    let m1 = make_mutant(MutantSpec {
        id: "M01",
        file: "src/auth.ts",
        line: 42,
        tier: PriorityTier::P0,
        mutator: MutatorId::CfTrue,
        original: "user.isAdmin",
        replacement: "true",
        rationale: "Bypass admin authorization guard",
    });
    let m2 = make_mutant(MutantSpec {
        id: "M02",
        file: "src/pricing.ts",
        line: 18,
        tier: PriorityTier::P1,
        mutator: MutatorId::Boundary,
        original: "amount <= limit",
        replacement: "amount < limit",
        rationale: "Off-by-one boundary on limit check",
    });
    let m3 = make_mutant(MutantSpec {
        id: "M03",
        file: "src/pricing.ts",
        line: 25,
        tier: PriorityTier::P2,
        mutator: MutatorId::ArithFlip,
        original: "total + fee",
        replacement: "total - fee",
        rationale: "Flip fee arithmetic sign",
    });
    let m4 = make_mutant(MutantSpec {
        id: "M04",
        file: "src/auth.ts",
        line: 55,
        tier: PriorityTier::P0,
        mutator: MutatorId::EqFlip,
        original: "role === 'owner'",
        replacement: "role !== 'owner'",
        rationale: "Invert owner role equality check",
    });

    MutationRunReport {
        target: DiffTarget::BaseRef {
            base: "origin/main".to_string(),
        },
        runners_used: vec!["vitest".to_string(), "pytest".to_string()],
        baseline_ms: 210,
        timeout_ms: 5_000,
        elapsed_ms: 1_450,
        diff_mutation_score_pct: Some(50.0),
        killed: 2,
        survived: 2,
        timeout: 0,
        compile_error: 1,
        no_coverage: 0,
        plan: MutationPlan {
            selected: vec![m1.clone(), m2.clone(), m3.clone(), m4.clone()],
            total_candidates: 12,
            subsumed_count: 2,
            filtered_equivalent: 1,
            dropped_by_cap: 0,
            skipped_files: Vec::new(),
            filtered_skips: Vec::new(),
        },
        results: vec![
            make_result(m3, MutantStatus::Survived),
            make_result(m4, MutantStatus::Killed),
            make_result(m1, MutantStatus::Survived),
            make_result(m2, MutantStatus::Killed),
        ],
        smells: vec![
            SmellFinding {
                file: PathBuf::from("tests/pricing.test.ts"),
                line: 9,
                column: 3,
                kind: SmellKind::SilentCatchBlock,
                severity: SmellSeverity::Warning,
                message: "Empty catch block swallows errors".to_string(),
                snippet: "catch (e) {}".to_string(),
            },
            SmellFinding {
                file: PathBuf::from("tests/auth.test.ts"),
                line: 4,
                column: 1,
                kind: SmellKind::AssertionlessTest,
                severity: SmellSeverity::High,
                message: "Test executes without any assertions".to_string(),
                snippet: "it('checks auth', () => { check(); })".to_string(),
            },
            SmellFinding {
                file: PathBuf::from("tests/util.test.ts"),
                line: 20,
                column: 2,
                kind: SmellKind::RemovedAssertionInRefactor,
                severity: SmellSeverity::Info,
                message: "Assertion removed in diff hunk".to_string(),
                snippet: "- expect(res).toBe(200)".to_string(),
            },
        ],
        blast_radius: BlastRadius {
            changed_source_files: 2,
            affected_test_files: 10,
            affected_tests: (1..=10)
                .map(|i| PathBuf::from(format!("tests/t{i:02}.test.ts")))
                .collect(),
            p0_guard_mutants: 2,
            surviving_p0_mutants: 1,
        },
        disclosure: ReportDisclosure::default(),
        spec_check: SpecCheckSection {
            spec_ref: Some("ISSUE-42".to_string()),
            criteria: vec![
                SpecCriterion {
                    requirement: "Non-admin requests must receive HTTP 403".to_string(),
                    verified: false,
                    evidence: Some("Missing integration test".to_string()),
                },
                SpecCriterion {
                    requirement: "Limit boundary allows exact match".to_string(),
                    verified: true,
                    evidence: None,
                },
            ],
        },
    }
}

#[test]
fn serve_stdio_full_lifecycle_session() {
    let backend = MockBackend::ok();

    let input_lines = [
        "",
        "   ",
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test-client","version":"1.0"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":"scan-1","method":"tools/call","params":{"name":"scan_diff_smells","arguments":{"repo_path":"./demo","mode":"staged"}}}"#,
        r#"{"jsonrpc":"2.0","id":"mut-1","method":"tools/call","params":{"name":"mutate_diff","arguments":{"repo_path":"./demo","mode":"base_ref","base":"origin/main","max_mutants":16,"spec_ref":"ISSUE-42"}}}"#,
        "{malformed json",
        r#"{"jsonrpc":"2.0","id":9,"method":"unknown/method"}"#,
        r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"scan_diff_smells","arguments":{"mode":"base_ref"}}}"#,
        "",
    ];
    let raw_input = input_lines.join("\n") + "\n";
    let reader = Cursor::new(raw_input.into_bytes());
    let mut output = Vec::new();

    serve_stdio(reader, &mut output, &backend).expect("serve_stdio should succeed");

    let output_str = String::from_utf8(output).expect("valid utf-8 output");
    let responses: Vec<Value> = output_str
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line must be valid JSON-RPC"))
        .collect();

    // 8 requests with responses; 2 notifications + blank lines must emit ZERO responses.
    assert_eq!(responses.len(), 8);

    // 1. initialize
    assert_eq!(responses[0]["jsonrpc"], "2.0");
    assert_eq!(responses[0]["id"], 1);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(
        responses[0]["result"]["capabilities"],
        json!({ "tools": {} })
    );
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "proofdiff");
    assert_eq!(
        responses[0]["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );

    // 2. ping
    assert_eq!(responses[1]["id"], 2);
    assert_eq!(responses[1]["result"], json!({}));

    // 3. tools/list
    assert_eq!(responses[2]["id"], 3);
    let tools = responses[2]["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["name"], "scan_diff_smells");
    assert_eq!(
        tools[0]["inputSchema"]["properties"]["mode"]["enum"],
        json!(["working_tree", "staged", "base_ref"])
    );
    assert_eq!(tools[1]["name"], "mutate_diff");
    assert_eq!(
        tools[1]["inputSchema"]["properties"]["max_mutants"]["minimum"],
        1
    );
    assert_eq!(
        tools[1]["inputSchema"]["properties"]["max_mutants"]["maximum"],
        200
    );
    assert_eq!(
        tools[1]["inputSchema"]["properties"]["max_mutants"]["default"],
        24
    );
    assert!(tools[1]["inputSchema"]["properties"]["spec_ref"].is_object());

    // 4. tools/call scan_diff_smells
    assert_eq!(responses[3]["id"], "scan-1");
    assert_eq!(responses[3]["result"]["isError"], false);
    assert_eq!(
        responses[3]["result"]["structuredContent"]["files_scanned"],
        2
    );
    let scan_text = responses[3]["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    let parsed_scan_text: Value = serde_json::from_str(scan_text).expect("pretty JSON text");
    assert_eq!(
        parsed_scan_text,
        responses[3]["result"]["structuredContent"]
    );

    // 5. tools/call mutate_diff
    assert_eq!(responses[4]["id"], "mut-1");
    assert_eq!(responses[4]["result"]["isError"], false);
    assert_eq!(
        responses[4]["result"]["structuredContent"]["spec_check"]["spec_ref"],
        "ISSUE-42"
    );
    let mut_text = responses[4]["result"]["content"][0]["text"]
        .as_str()
        .expect("text content");
    let parsed_mut_text: Value = serde_json::from_str(mut_text).expect("pretty JSON text");
    assert_eq!(parsed_mut_text, responses[4]["result"]["structuredContent"]);

    // Verify backend received exact parsed requests.
    let scan_calls = backend.scan_calls.lock().unwrap();
    assert_eq!(scan_calls.len(), 1);
    assert_eq!(scan_calls[0].repo_path, Some(PathBuf::from("./demo")));
    assert_eq!(scan_calls[0].target, DiffTarget::Staged);

    let mutate_calls = backend.mutate_calls.lock().unwrap();
    assert_eq!(mutate_calls.len(), 1);
    assert_eq!(mutate_calls[0].repo_path, Some(PathBuf::from("./demo")));
    assert_eq!(
        mutate_calls[0].target,
        DiffTarget::BaseRef {
            base: "origin/main".to_string()
        }
    );
    assert_eq!(mutate_calls[0].max_mutants, Some(16));
    assert_eq!(mutate_calls[0].spec_ref.as_deref(), Some("ISSUE-42"));

    // 6. parse error (-32700)
    assert_eq!(responses[5]["id"], Value::Null);
    assert_eq!(responses[5]["error"]["code"], -32700);

    // 7. unknown method (-32601)
    assert_eq!(responses[6]["id"], 9);
    assert_eq!(responses[6]["error"]["code"], -32601);

    // 8. missing base for base_ref (-32602)
    assert_eq!(responses[7]["id"], 10);
    assert_eq!(responses[7]["error"]["code"], -32602);
}

#[test]
fn initialize_defaults_protocol_version_when_omitted() {
    let backend = MockBackend::ok();
    let resp = handle_jsonrpc_message(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
        &backend,
    )
    .expect("must respond");
    let val: Value = serde_json::from_str(&resp).unwrap();
    assert_eq!(val["result"]["protocolVersion"], "2024-11-05");
}

#[test]
fn jsonrpc_strict_error_codes_and_parameter_validation() {
    let backend = MockBackend::ok();

    let cases: &[(&str, i64)] = &[
        ("{bad", -32700),
        ("[]", -32600),
        ("42", -32600),
        (r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#, -32600),
        (r#"{"jsonrpc":"2.0","id":1}"#, -32600),
        (r#"{"jsonrpc":"2.0","id":true,"method":"ping"}"#, -32600),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"ping","params":"bad"}"#,
            -32600,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"prompts/list"}"#,
            -32601,
        ),
        (r#"{"jsonrpc":"2.0","id":1,"method":"tools/call"}"#, -32602),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"nonexistent"}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"scan_diff_smells","arguments":"oops"}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"scan_diff_smells","arguments":{"mode":"base_ref","base":"   "}}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"scan_diff_smells","arguments":{"mode":"invalid_mode"}}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mutate_diff","arguments":{"max_mutants":0}}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mutate_diff","arguments":{"max_mutants":-3}}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mutate_diff","arguments":{"max_mutants":201}}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mutate_diff","arguments":{"max_mutants":12.5}}}"#,
            -32602,
        ),
        (r#"{"jsonrpc":"2.0","id":1,"method":"mutate_diff"}"#, -32601),
        (r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#, -32600),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"scan_diff_smells","arguments":{"base":"origin/main"}}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"scan_diff_smells","arguments":{"mode":"working_tree","unknown_extra":123}}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mutate_diff","arguments":{"mode":"base_ref","base":"--output=/tmp/pwn"}}}"#,
            -32602,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"mutate_diff","arguments":{"repo_path":""}}"#,
            -32601,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"mutate_diff","arguments":{"repo_path":""}}}"#,
            -32602,
        ),
    ];

    for (raw, expected_code) in cases {
        let resp = handle_jsonrpc_message(raw, &backend)
            .unwrap_or_else(|| panic!("expected error response for {raw}"));
        let parsed: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(
            parsed["error"]["code"].as_i64(),
            Some(*expected_code),
            "wrong error code for input {raw}: {parsed}"
        );
    }

    // Notifications without "id" must strictly return None.
    assert!(
        handle_jsonrpc_message(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            &backend
        )
        .is_none()
    );

    // Invalid jsonrpc version without "id" still yields -32600 with null id.
    let bad_ver = handle_jsonrpc_message(r#"{"jsonrpc":"1.0","method":"ping"}"#, &backend)
        .expect("invalid version must error");
    let bad_ver_val: Value = serde_json::from_str(&bad_ver).unwrap();
    assert_eq!(bad_ver_val["id"], Value::Null);
    assert_eq!(bad_ver_val["error"]["code"], -32600);
}

#[test]
fn tools_call_defaults_and_boundary_max_mutants_and_crlf() {
    let backend = MockBackend::ok();
    let crlf_stream = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"scan_diff_smells\"}}\r\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"mutate_diff\",\"arguments\":{\"max_mutants\":1}}}\r\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"mutate_diff\",\"arguments\":{\"max_mutants\":200,\"spec_ref\":\"   \"}}}\r\n",
    );

    let mut out = Vec::new();
    serve_stdio(Cursor::new(crlf_stream.as_bytes()), &mut out, &backend)
        .expect("CRLF stream should succeed");

    let text = String::from_utf8(out).unwrap();
    let responses: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0]["result"]["isError"], false);
    assert_eq!(responses[1]["result"]["isError"], false);
    assert_eq!(responses[2]["result"]["isError"], false);

    let scans = backend.scan_calls.lock().unwrap();
    assert_eq!(scans[0].repo_path, None);
    assert_eq!(scans[0].target, DiffTarget::WorkingTree);

    let muts = backend.mutate_calls.lock().unwrap();
    assert_eq!(muts[0].max_mutants, Some(1));
    assert_eq!(muts[0].target, DiffTarget::WorkingTree);
    assert_eq!(muts[1].max_mutants, Some(200));
    assert_eq!(muts[1].spec_ref, None);
}

#[test]
fn tools_call_backend_error_returns_is_error_true() {
    let backend = MockBackend::failing("git diff failed: not a repository");

    for tool in ["scan_diff_smells", "mutate_diff"] {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": {}
            }
        })
        .to_string();

        let resp = handle_jsonrpc_message(&req, &backend).expect("must respond");
        let parsed: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(parsed["id"], 7);
        assert!(parsed.get("error").is_none());
        assert_eq!(parsed["result"]["isError"], true);
        assert_eq!(
            parsed["result"]["content"][0]["text"],
            "git diff failed: not a repository"
        );
        assert!(parsed["result"].get("structuredContent").is_none());
    }
}

#[test]
fn proof_card_renders_complete_report_deterministically() {
    let report = sample_report();
    let card = render_pr_proof_card(&report);
    let card_repeat = render_pr_proof_card(&report);
    assert_eq!(
        card, card_repeat,
        "PR Proof Card rendering must be deterministic"
    );

    assert!(card.starts_with(PROOF_CARD_MARKER));
    assert!(card.contains("| Diff Mutation Score | **50.0%** |"));
    assert!(card.contains("| Killed | 2 |"));
    assert!(card.contains("| Survived | 2 |"));
    assert!(card.contains("| Timeout | 0 |"));
    assert!(card.contains("| Compile Error (excluded) | 1 |"));
    assert!(card.contains("| No Coverage | 0 |"));
    assert!(card.contains("| Runners | <code>pytest</code>, <code>vitest</code> |"));
    assert!(card.contains("| Elapsed Time | 1.5s |"));

    // Blast Radius: 8 listed + (+2 more) and P0 warning callout.
    assert!(card.contains("- **Changed source files:** 2"));
    assert!(card.contains("<code>tests/t01.test.ts</code>"));
    assert!(card.contains("<code>tests/t08.test.ts</code>"));
    assert!(!card.contains("<code>tests/t09.test.ts</code>"));
    assert!(card.contains("+2 more"));
    assert!(card.contains("> [!WARNING]"));
    assert!(card.contains("1 surviving P0 guard mutant detected"));

    // Smells sorted HIGH -> WARNING -> INFO.
    let high_pos = card
        .find("| HIGH | <code>ASSERTIONLESS_TEST</code>")
        .expect("HIGH smell");
    let warn_pos = card
        .find("| WARNING | <code>SILENT_CATCH_BLOCK</code>")
        .expect("WARNING smell");
    let info_pos = card
        .find("| INFO | <code>REMOVED_ASSERTION</code>")
        .expect("INFO smell");
    assert!(high_pos < warn_pos && warn_pos < info_pos);

    // Surviving mutants: ONLY Survived (M01, M03), sorted P0 before P2!
    let m01_pos = card
        .find("| <code>M01</code> | P0 | <code>src/auth.ts:42</code> | <code>CF_TRUE</code> | <code>user.isAdmin</code> → <code>true</code> |")
        .expect("M01 survivor");
    let m03_pos = card
        .find("| <code>M03</code> | P2 | <code>src/pricing.ts:25</code> | <code>ARITH_FLIP</code> | <code>total + fee</code> → <code>total - fee</code> |")
        .expect("M03 survivor");
    assert!(
        m01_pos < m03_pos,
        "P0 survivor must be listed before P2 survivor"
    );
    assert!(
        !card.contains("| <code>M02</code> |"),
        "Killed mutant M02 must not appear in survivors"
    );
    assert!(
        !card.contains("| <code>M04</code> |"),
        "Killed mutant M04 must not appear in survivors"
    );

    // Anti-Misguidance disclosure + Spec verification checklist.
    assert!(card.contains("> [!NOTE]"));
    assert!(card.contains(&report.disclosure.title));
    assert!(card.contains(&report.disclosure.statement));
    assert!(card.contains("**Spec reference:** ISSUE-42"));
    assert!(
        card.contains("- [ ] Non-admin requests must receive HTTP 403 — Missing integration test")
    );
    assert!(card.contains("- [x] Limit boundary allows exact match"));
}

#[test]
fn proof_card_clean_report_omits_p0_warning_and_renders_empty_states() {
    let report = MutationRunReport {
        target: DiffTarget::WorkingTree,
        runners_used: Vec::new(),
        baseline_ms: 40,
        timeout_ms: 5_000,
        elapsed_ms: 85,
        diff_mutation_score_pct: None,
        killed: 0,
        survived: 0,
        timeout: 0,
        compile_error: 0,
        no_coverage: 0,
        plan: MutationPlan {
            selected: Vec::new(),
            total_candidates: 0,
            subsumed_count: 0,
            filtered_equivalent: 0,
            dropped_by_cap: 0,
            skipped_files: Vec::new(),
            filtered_skips: Vec::new(),
        },
        results: Vec::new(),
        smells: Vec::new(),
        blast_radius: BlastRadius::default(),
        disclosure: ReportDisclosure::default(),
        spec_check: SpecCheckSection::default(),
    };

    let card = render_pr_proof_card(&report);
    assert!(card.starts_with(PROOF_CARD_MARKER));
    assert!(card.contains("| Diff Mutation Score | **N/A** |"));
    assert!(card.contains("| Runners | none |"));
    assert!(card.contains("| Elapsed Time | 85ms |"));
    assert!(
        !card.contains("> [!WARNING]"),
        "must not show P0 warning when 0 surviving P0 guards"
    );
    assert!(card.contains("0 smells detected."));
    assert!(card.contains("0 surviving mutants detected."));
    assert!(!card.contains("<details>"));
    assert!(
        card.contains("- [ ] Verify behavioral intent against the Issue/PR acceptance criteria")
    );
}

#[test]
fn proof_card_collapses_survivors_beyond_top_ten_into_details() {
    let mut report = sample_report();
    report.results.clear();

    // Add 11 P2 survivors first, then 2 P0 survivors last to verify sorting puts P0 in top 10.
    for i in 1..=11 {
        let id = format!("M{i:02}");
        let m = make_mutant(MutantSpec {
            id: &id,
            file: "src/calc.ts",
            line: i,
            tier: PriorityTier::P2,
            mutator: MutatorId::ArithFlip,
            original: "a + b",
            replacement: "a - b",
            rationale: "Flip arithmetic operator",
        });
        report.results.push(make_result(m, MutantStatus::Survived));
    }
    for (idx, line) in [(12, 100), (13, 101)] {
        let id = format!("M{idx:02}");
        let m = make_mutant(MutantSpec {
            id: &id,
            file: "src/guard.ts",
            line,
            tier: PriorityTier::P0,
            mutator: MutatorId::CfTrue,
            original: "isAllowed",
            replacement: "true",
            rationale: "Bypass guard",
        });
        report.results.push(make_result(m, MutantStatus::Survived));
    }
    report.survived = 13;

    let card = render_pr_proof_card(&report);
    let details_pos = card
        .find("<details>\n<summary>Show 3 more surviving mutants</summary>")
        .expect("must collapse remaining 3 survivors into <details>");

    // Both P0 mutants (M12, M13) MUST appear before <details>.
    let m12_pos = card.find("| <code>M12</code> | P0 |").expect("M12 visible");
    let m13_pos = card.find("| <code>M13</code> | P0 |").expect("M13 visible");
    assert!(m12_pos < details_pos);
    assert!(m13_pos < details_pos);

    // Tail P2 mutants (M09, M10, M11) MUST appear inside <details>.
    let m11_pos = card
        .find("| <code>M11</code> | P2 |")
        .expect("M11 in details");
    assert!(m11_pos > details_pos);
}

#[test]
fn proof_card_escapes_html_and_markdown_injection_payloads() {
    let malicious_mutant = Mutant {
        id: "M01".to_string(),
        fingerprint: "deadbeef".to_string(),
        file: PathBuf::from("src/<evil>|file`name.ts"),
        language: Language::TypeScript,
        hunk_id: 0,
        mutator: MutatorId::CfTrue,
        category: MutatorCategory::ControlFlow,
        tier: PriorityTier::P0,
        score: 300,
        edit_start: 0,
        edit_end: 10,
        line: 7,
        column: 1,
        end_line: 7,
        original: "<script>alert(1)</script> | `tpl`".to_string(),
        replacement: "true\n| injected | col |".to_string(),
        rationale: "<img src=x onerror=alert(1)> | `code`\n## Fake Heading".to_string(),
    };

    let mut report = sample_report();
    report.results = vec![make_result(malicious_mutant, MutantStatus::Survived)];
    report.smells = vec![SmellFinding {
        file: PathBuf::from("tests/<xss>.test.ts"),
        line: 3,
        column: 1,
        kind: SmellKind::TautologicalAssertion,
        severity: SmellSeverity::High,
        message: "<script>alert('smell')</script> ![px](https://evil.example/p) [Phish](https://evil.example) \\| `inline`\n| broken |".to_string(),
        snippet: "<script>alert(1)</script>".to_string(),
    }];
    report.disclosure = ReportDisclosure {
        title: "Scope <script>alert(2)</script>".to_string(),
        statement: "Honesty note | `test`\n## Breakout".to_string(),
    };
    report.spec_check = SpecCheckSection {
        spec_ref: Some("<script>alert(3)</script> | #99".to_string()),
        criteria: vec![SpecCriterion {
            requirement: "Reject <b>raw html</b> | pipe\nnewline".to_string(),
            verified: false,
            evidence: Some("<svg onload=alert(4)>".to_string()),
        }],
    };

    let card = render_pr_proof_card(&report);

    // Zero raw HTML tags from untrusted content.
    assert!(!card.contains("<script>"));
    assert!(!card.contains("</script>"));
    assert!(!card.contains("<img "));
    assert!(!card.contains("<svg "));
    assert!(!card.contains("<b>raw html</b>"));
    assert!(!card.contains("<evil>"));
    assert!(!card.contains("<xss>"));

    // Escaped forms are present, HTML code spans render operators cleanly, and Markdown links/images are neutralized!
    assert!(
        card.contains("<code>&lt;script&gt;alert(1)&lt;/script&gt; &#124; &#96;tpl&#96;</code>")
    );
    assert!(!card.contains("![px](https://evil.example/p)"));
    assert!(!card.contains("[Phish](https://evil.example)"));
    assert!(card.contains("\\!\\[px\\]\\(https://evil.example/p\\)"));

    // Newlines in untrusted content cannot inject new Markdown headings.
    assert!(!card.lines().any(|line| line.starts_with("## Fake Heading")));
    assert!(!card.lines().any(|line| line.starts_with("## Breakout")));

    // Every table row must keep exact column counts (counting unescaped `|` separators).
    for line in card.lines().filter(|l| l.starts_with('|')) {
        let unescaped_pipes = count_unescaped_pipes(line);
        assert!(
            matches!(unescaped_pipes, 3 | 5 | 7),
            "malformed Markdown table row ({unescaped_pipes} unescaped pipes): {line}"
        );
    }
}

#[test]
fn proof_card_normalizes_paths_and_handles_nan_and_no_coverage() {
    let mut report = sample_report();
    report.diff_mutation_score_pct = Some(f64::NAN);
    report.results.clear();
    report.survived = 0;
    report.no_coverage = 3;
    report.blast_radius.surviving_p0_mutants = 0;
    report.blast_radius.affected_tests = vec![PathBuf::from(r"tests\win\auth.test.ts")];
    report.smells = vec![SmellFinding {
        file: PathBuf::from(r"tests\win\auth.test.ts"),
        line: 5,
        column: 2,
        kind: SmellKind::SelfMockingUnderTest,
        severity: SmellSeverity::High,
        message: "Mocks module under test".to_string(),
        snippet: "vi.mock('./auth')".to_string(),
    }];

    let card = render_pr_proof_card(&report);
    assert!(card.contains("| Diff Mutation Score | **N/A** |"));
    assert!(card.contains("<code>tests/win/auth.test.ts</code>"));
    assert!(card.contains("<code>tests/win/auth.test.ts:5:2</code>"));
    assert!(
        card.contains("0 surviving mutants detected (3 mutant(s) had no mapped test coverage).")
    );
    assert!(!card.contains("> [!WARNING]"));
}

fn count_unescaped_pipes(line: &str) -> usize {
    let mut count = 0usize;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '|' {
            count += 1;
        }
    }
    count
}
