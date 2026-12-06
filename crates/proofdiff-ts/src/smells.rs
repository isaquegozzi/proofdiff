//! Deterministic <100ms AI Test Smell & Slop scanner for TypeScript and JavaScript (M1).
//!
//! All detectors are diff-scoped (`changed_spans` / `hunks`), comment-safe (skipping Tree-sitter
//! `comment` nodes and comment tokens), and deterministic (sorted & deduplicated by
//! `(file, line, column, kind)`).

use proofdiff_core::{
    CoreError, FileSmellContext, Language, SmellFinding, SmellKind, SmellSeverity,
    diff::intersecting_hunk,
};
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::Path;
use tree_sitter::{Node, Parser};

/// Run all 6 deterministic M1 smell detectors over a changed TypeScript/JavaScript file.
pub fn scan_ts_smells(ctx: &FileSmellContext<'_>) -> Result<Vec<SmellFinding>, CoreError> {
    let ts_lang = match ctx.language {
        Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
        Language::JavaScript | Language::Jsx => tree_sitter_javascript::LANGUAGE.into(),
        _ => return Err(CoreError::UnsupportedLanguage(ctx.path.to_path_buf())),
    };

    if Language::is_type_stub(ctx.path) {
        return Ok(Vec::new());
    }
    if ctx.changed_spans.is_empty() && ctx.hunks.is_empty() {
        return Ok(Vec::new());
    }

    let is_test = Language::is_test_file(ctx.path);
    let mut findings = Vec::new();

    // Detector 5: RemovedAssertionInRefactor operates on hunks (including pure-deletion hunks).
    if is_test {
        detect_removed_assertions_ts(ctx, &mut findings);
    }

    if !ctx.changed_spans.is_empty() {
        let mut parser = Parser::new();
        parser
            .set_language(&ts_lang)
            .map_err(|e| CoreError::ParseError {
                path: ctx.path.to_path_buf(),
                reason: e.to_string(),
            })?;

        let tree = parser
            .parse(ctx.source, None)
            .ok_or_else(|| CoreError::ParseError {
                path: ctx.path.to_path_buf(),
                reason: "tree-sitter returned no syntax tree".into(),
            })?;

        let root = tree.root_node();
        let local_handlers = if !is_test {
            collect_local_handler_nodes(ctx.source, root)
        } else {
            BTreeMap::new()
        };
        let subject_stem = if is_test {
            derive_ts_subject_stem(ctx.path)
        } else {
            None
        };

        let mut scanner = TsSmellScanner {
            ctx,
            is_test,
            subject_stem,
            local_handlers,
            findings: &mut findings,
        };
        scanner.visit(root);
    }

    finalize_findings(&mut findings);
    Ok(findings)
}

struct TsSmellScanner<'a, 'tree> {
    ctx: &'a FileSmellContext<'a>,
    is_test: bool,
    subject_stem: Option<String>,
    local_handlers: BTreeMap<String, Node<'tree>>,
    findings: &'a mut Vec<SmellFinding>,
}

impl<'a, 'tree> TsSmellScanner<'a, 'tree> {
    fn text(&self, node: Node<'_>) -> &'a str {
        node_text(self.ctx.source, node)
    }

    fn emit(&mut self, node: Node<'_>, kind: SmellKind, severity: SmellSeverity, message: String) {
        let (line, column) = self
            .ctx
            .line_index
            .offset_to_line_col(self.ctx.source, node.start_byte());
        let snippet = truncate_snippet(self.text(node), 100);
        self.findings.push(SmellFinding {
            file: self.ctx.path.to_path_buf(),
            line,
            column,
            kind,
            severity,
            message,
            snippet,
        });
    }

    fn visit(&mut self, node: Node<'tree>) {
        // O(diff_size) sound subtree pruning.
        if intersecting_hunk(self.ctx.changed_spans, node.start_byte(), node.end_byte()).is_none() {
            return;
        }

        let kind = node.kind();
        if kind == "comment" {
            return;
        }

        match kind {
            "catch_clause" => {
                // Detector 4: SilentCatchBlock (any file).
                self.check_silent_catch(node);
            }
            "call_expression" => {
                if self.is_test {
                    // Detector 1: AssertionlessTest.
                    self.check_assertionless_test(node);
                    // Detector 2: TautologicalAssertion.
                    self.check_tautological_assertion(node);
                    // Detector 3: SelfMockingUnderTest.
                    self.check_self_mocking(node);
                } else {
                    // Detector 6: UnvalidatedRouteHandler (Express/Router/Fastify/Hono).
                    self.check_router_call(node);
                }
            }
            "export_statement" if !self.is_test => {
                // Detector 6: UnvalidatedRouteHandler (Next.js App Router).
                self.check_nextjs_route_export(node);
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() != "comment" {
                self.visit(child);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Detector 1: AssertionlessTest
    // -------------------------------------------------------------------------
    fn check_assertionless_test(&mut self, node: Node<'tree>) {
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        if !self.is_active_test_callee(func) {
            return;
        }

        let Some(args_node) = node.child_by_field_name("arguments") else {
            return;
        };
        let args = non_comment_named_children(args_node);
        // Find callback argument (usually 2nd arg, or 3rd when an options object is passed).
        let Some(callback) = args
            .iter()
            .skip(1)
            .copied()
            .find(|a| matches!(a.kind(), "arrow_function" | "function_expression"))
        else {
            return;
        };

        let Some(body) = callback.child_by_field_name("body") else {
            return;
        };

        if intersecting_hunk(self.ctx.changed_spans, body.start_byte(), body.end_byte()).is_none() {
            return;
        }

        if !self.subtree_has_ts_assertion(body) {
            let title = args
                .first()
                .and_then(|n| extract_static_string(self.ctx.source, *n))
                .unwrap_or_default();
            let message = if title.is_empty() {
                "Test block executes without any assertions".to_string()
            } else {
                format!("Test `{title}` executes without any assertions")
            };
            self.emit(
                node,
                SmellKind::AssertionlessTest,
                SmellSeverity::High,
                message,
            );
        }
    }

    fn is_active_test_callee(&self, func: Node<'_>) -> bool {
        let u = unwrap_parens(func);
        match u.kind() {
            "identifier" => matches!(self.text(u), "it" | "test"),
            "member_expression" => {
                let Some(parts) = collect_member_chain(self.ctx.source, u) else {
                    return false;
                };
                let Some(first) = parts.first().copied() else {
                    return false;
                };
                if !matches!(first, "it" | "test") {
                    return false;
                }
                if parts
                    .iter()
                    .any(|p| matches!(*p, "todo" | "skip" | "fixme" | "fails"))
                {
                    return false;
                }
                parts[1..]
                    .iter()
                    .all(|p| matches!(*p, "only" | "concurrent" | "sequential"))
            }
            // Support `it.each([...])("name", () => ...)` / `test.for([...])(...)`
            "call_expression" => {
                let Some(inner_fn) = u.child_by_field_name("function") else {
                    return false;
                };
                let Some(parts) = collect_member_chain(self.ctx.source, unwrap_parens(inner_fn))
                else {
                    return false;
                };
                let Some(first) = parts.first().copied() else {
                    return false;
                };
                if !matches!(first, "it" | "test") {
                    return false;
                }
                if parts
                    .iter()
                    .any(|p| matches!(*p, "todo" | "skip" | "fixme" | "fails"))
                {
                    return false;
                }
                matches!(parts.last().copied(), Some("each" | "for"))
                    && parts[1..parts.len() - 1]
                        .iter()
                        .all(|p| matches!(*p, "only" | "concurrent" | "sequential"))
            }
            _ => false,
        }
    }

    fn subtree_has_ts_assertion(&self, root: Node<'_>) -> bool {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if node.kind() == "comment" {
                continue;
            }
            match node.kind() {
                "call_expression" => {
                    if let Some(func) = node.child_by_field_name("function")
                        && self.is_ts_assertion_call(node, func)
                    {
                        return true;
                    }
                }
                "member_expression" => {
                    // Chai BDD `value.should.equal(...)` or `value.should.be.true`
                    if let Some(prop) = node.child_by_field_name("property")
                        && self.text(prop) == "should"
                    {
                        return true;
                    }
                }
                _ => {}
            }
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() != "comment" {
                    stack.push(child);
                }
            }
        }
        false
    }

    fn is_ts_assertion_call(&self, call_node: Node<'_>, func: Node<'_>) -> bool {
        let u = unwrap_parens(func);
        match u.kind() {
            "identifier" => {
                let name = self.text(u);
                // Dangling `expect(compute(42));` with NO chained matcher is NOT an assertion!
                if name == "expect" {
                    return call_has_chained_matcher(call_node);
                }
                is_ts_assertion_ident(name)
            }
            "member_expression" => {
                if let Some(parts) = collect_member_chain(self.ctx.source, u) {
                    if parts.first().copied() == Some("assert") {
                        return true;
                    }
                    if parts.first().copied() == Some("expect") {
                        return match parts.get(1).copied() {
                            Some("assertions" | "hasAssertions") => true,
                            Some("soft" | "poll") => call_has_chained_matcher(call_node),
                            _ => false,
                        };
                    }
                }
                if let Some(prop) = u.child_by_field_name("property") {
                    let prop_name = self.text(prop);
                    if prop_name == "should"
                        || (prop_name != "expect" && is_ts_assertion_ident(prop_name))
                        || (prop_name == "expect" && call_has_chained_matcher(call_node))
                    {
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    // -------------------------------------------------------------------------
    // Detector 2: TautologicalAssertion
    // -------------------------------------------------------------------------
    fn check_tautological_assertion(&mut self, node: Node<'tree>) {
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        let Some(args_node) = node.child_by_field_name("arguments") else {
            return;
        };
        let args = non_comment_named_children(args_node);
        let u_func = unwrap_parens(func);

        // Pattern A: `expect(X)[.not].<matcher>(...)` and `expect.soft(X)[.not].<matcher>(...)`
        if u_func.kind() == "member_expression"
            && let Some(obj) = u_func.child_by_field_name("object")
            && let Some(prop) = u_func.child_by_field_name("property")
        {
            let matcher = self.text(prop);
            let mut u_obj = unwrap_parens(obj);
            let mut negated = false;
            if u_obj.kind() == "member_expression"
                && u_obj
                    .child_by_field_name("property")
                    .is_some_and(|p| self.text(p) == "not")
                && let Some(inner) = u_obj.child_by_field_name("object")
            {
                negated = true;
                u_obj = unwrap_parens(inner);
            }

            let is_expect_call = u_obj.kind() == "call_expression"
                && u_obj.child_by_field_name("function").is_some_and(|f| {
                    let uf = unwrap_parens(f);
                    self.text(uf) == "expect"
                        || collect_member_chain(self.ctx.source, uf).is_some_and(|parts| {
                            parts.first().copied() == Some("expect")
                                && matches!(parts.get(1).copied(), Some("soft" | "poll"))
                        })
                });

            if is_expect_call && let Some(expect_args_node) = u_obj.child_by_field_name("arguments")
            {
                let expect_args = non_comment_named_children(expect_args_node);
                if let Some(&lhs) = expect_args.first() {
                    let u_lhs = unwrap_parens(lhs);
                    if negated {
                        if matches!(matcher, "toBe" | "toEqual" | "toStrictEqual")
                            && let Some(&rhs) = args.first()
                        {
                            let u_rhs = unwrap_parens(rhs);
                            let opp_bools = (u_lhs.kind() == "true" && u_rhs.kind() == "false")
                                || (u_lhs.kind() == "false" && u_rhs.kind() == "true");
                            if opp_bools {
                                self.emit(
                                    node,
                                    SmellKind::TautologicalAssertion,
                                    SmellSeverity::High,
                                    format!(
                                        "Tautological negated literal assertion `.not.{matcher}()` always passes"
                                    ),
                                );
                                return;
                            }
                        }
                    } else {
                        match matcher {
                            "toBe" | "toEqual" | "toStrictEqual" => {
                                if let Some(&rhs) = args.first() {
                                    let u_rhs = unwrap_parens(rhs);
                                    if expressions_tautologically_equal(
                                        self.ctx.source,
                                        u_lhs,
                                        u_rhs,
                                    ) || (u_rhs.kind() == "true"
                                        && self.is_tautological_bool_condition(u_lhs))
                                    {
                                        self.emit(
                                            node,
                                            SmellKind::TautologicalAssertion,
                                            SmellSeverity::High,
                                            format!(
                                                "Tautological assertion compares identical or constant operands with `.{matcher}()`"
                                            ),
                                        );
                                        return;
                                    }
                                }
                            }
                            "toBeTruthy" if is_always_truthy_ts_literal(self.ctx.source, u_lhs) => {
                                self.emit(
                                    node,
                                    SmellKind::TautologicalAssertion,
                                    SmellSeverity::High,
                                    "Tautological `.toBeTruthy()` on constant truthy literal always passes"
                                        .to_string(),
                                );
                                return;
                            }
                            "toBeFalsy" if is_always_falsy_ts_literal(self.ctx.source, u_lhs) => {
                                self.emit(
                                    node,
                                    SmellKind::TautologicalAssertion,
                                    SmellSeverity::High,
                                    "Tautological `.toBeFalsy()` on constant falsy literal always passes"
                                        .to_string(),
                                );
                                return;
                            }
                            "toBeNull" if u_lhs.kind() == "null" => {
                                self.emit(
                                    node,
                                    SmellKind::TautologicalAssertion,
                                    SmellSeverity::High,
                                    "Tautological assertion `expect(null).toBeNull()` always passes"
                                        .to_string(),
                                );
                                return;
                            }
                            "toBeUndefined" if is_undefined_node(self.ctx.source, u_lhs) => {
                                self.emit(
                                    node,
                                    SmellKind::TautologicalAssertion,
                                    SmellSeverity::High,
                                    "Tautological assertion `expect(undefined).toBeUndefined()` always passes"
                                        .to_string(),
                                );
                                return;
                            }
                            _ => {}
                        }
                    }
                }
            }

            // Pattern B: `assert.strictEqual(X, X)` / `assert.equal(X, X)` / `assert.deepEqual(X, X)` / `assert.deepStrictEqual(X, X)` / `assert.ok(true)`
            if self.text(u_obj) == "assert" {
                match matcher {
                    "strictEqual" | "equal" | "deepEqual" | "deepStrictEqual" => {
                        if args.len() >= 2
                            && expressions_tautologically_equal(self.ctx.source, args[0], args[1])
                        {
                            self.emit(
                                node,
                                SmellKind::TautologicalAssertion,
                                SmellSeverity::High,
                                format!(
                                    "Tautological assertion `assert.{matcher}` compares identical operands"
                                ),
                            );
                            return;
                        }
                    }
                    "ok" => {
                        if let Some(&first) = args.first()
                            && self.is_tautological_bool_condition(first)
                        {
                            self.emit(
                                node,
                                SmellKind::TautologicalAssertion,
                                SmellSeverity::High,
                                "Tautological assertion `assert.ok(...)` always passes".to_string(),
                            );
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }

        // Pattern C: `assert(true)` / `assert(!false)` / `assert(X === X)`
        if u_func.kind() == "identifier"
            && self.text(u_func) == "assert"
            && let Some(&first) = args.first()
            && self.is_tautological_bool_condition(first)
        {
            self.emit(
                node,
                SmellKind::TautologicalAssertion,
                SmellSeverity::High,
                "Tautological `assert(...)` condition always evaluates to true".to_string(),
            );
        }
    }

    fn is_tautological_bool_condition(&self, node: Node<'_>) -> bool {
        let u = unwrap_parens(node);
        if u.kind() == "true" {
            return true;
        }
        if u.kind() == "unary_expression"
            && u.child_by_field_name("operator")
                .is_some_and(|op| self.text(op) == "!")
            && u.child_by_field_name("argument")
                .is_some_and(|arg| unwrap_parens(arg).kind() == "false")
        {
            return true;
        }
        if u.kind() == "binary_expression"
            && u.child_by_field_name("operator")
                .is_some_and(|op| matches!(self.text(op), "===" | "=="))
            && let (Some(lhs), Some(rhs)) = (
                u.child_by_field_name("left"),
                u.child_by_field_name("right"),
            )
        {
            return expressions_tautologically_equal(self.ctx.source, lhs, rhs);
        }
        false
    }

    // -------------------------------------------------------------------------
    // Detector 3: SelfMockingUnderTest
    // -------------------------------------------------------------------------
    fn check_self_mocking(&mut self, node: Node<'tree>) {
        let Some(ref subject_stem) = self.subject_stem else {
            return;
        };
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        let u_func = unwrap_parens(func);
        if u_func.kind() != "member_expression" {
            return;
        }
        let Some(obj) = u_func.child_by_field_name("object") else {
            return;
        };
        let Some(prop) = u_func.child_by_field_name("property") else {
            return;
        };
        if !matches!(self.text(unwrap_parens(obj)), "vi" | "jest")
            || !matches!(self.text(prop), "mock" | "doMock")
        {
            return;
        }

        let Some(args_node) = node.child_by_field_name("arguments") else {
            return;
        };
        let args = non_comment_named_children(args_node);
        let Some(&spec_node) = args.first() else {
            return;
        };
        let Some(specifier) = extract_static_string(self.ctx.source, spec_node) else {
            return;
        };
        let Some(mock_stem) = extract_specifier_leaf_stem(&specifier) else {
            return;
        };
        if mock_stem != *subject_stem {
            return;
        }

        // Anti-false-positive guard: partial mock preserving real module via
        // `importOriginal` / `requireActual` / `importActual`.
        if let Some(&factory) = args.get(1)
            && subtree_preserves_original_module(self.ctx.source, factory)
        {
            return;
        }

        self.emit(
            node,
            SmellKind::SelfMockingUnderTest,
            SmellSeverity::High,
            format!(
                "Test mocks its own module under test (`{specifier}`) without preserving the real implementation"
            ),
        );
    }

    // -------------------------------------------------------------------------
    // Detector 4: SilentCatchBlock
    // -------------------------------------------------------------------------
    fn check_silent_catch(&mut self, node: Node<'tree>) {
        let Some(body) = node.child_by_field_name("body") else {
            return;
        };
        if body.kind() != "statement_block" {
            return;
        }
        let mut cursor = body.walk();
        let has_executable_stmt = body
            .named_children(&mut cursor)
            .any(|c| !matches!(c.kind(), "comment" | "empty_statement"));

        if !has_executable_stmt {
            self.emit(
                node,
                SmellKind::SilentCatchBlock,
                SmellSeverity::High,
                "Empty `catch` block silently swallows exceptions".to_string(),
            );
        }
    }

    // -------------------------------------------------------------------------
    // Detector 6: UnvalidatedRouteHandler
    // -------------------------------------------------------------------------
    fn check_router_call(&mut self, node: Node<'tree>) {
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        let u_func = unwrap_parens(func);
        if u_func.kind() != "member_expression" {
            return;
        }
        let Some(obj) = u_func.child_by_field_name("object") else {
            return;
        };
        let Some(prop) = u_func.child_by_field_name("property") else {
            return;
        };
        let method = self.text(prop);
        if !matches!(method, "post" | "put" | "patch" | "delete") {
            return;
        }
        if !is_router_receiver(self.ctx.source, obj) {
            return;
        }

        let Some(args_node) = node.child_by_field_name("arguments") else {
            return;
        };
        let args = non_comment_named_children(args_node);
        if args.len() < 2 {
            return;
        }

        let Some(route_path) = extract_static_string(self.ctx.source, args[0]) else {
            return;
        };
        if is_healthcheck_path(&route_path) {
            return;
        }

        let handler_args = &args[1..];
        let mut inspected_any_handler = false;

        for &arg in handler_args {
            if subtree_has_ts_route_signal(self.ctx.source, arg) {
                return;
            }
            if matches!(arg.kind(), "arrow_function" | "function_expression") {
                inspected_any_handler = true;
            } else if arg.kind() == "identifier" {
                let name = self.text(arg);
                if let Some(&local_fn) = self.local_handlers.get(name) {
                    inspected_any_handler = true;
                    if subtree_has_ts_route_signal(self.ctx.source, local_fn) {
                        return;
                    }
                }
            }
        }

        // Only emit if we actually saw an inline or locally defined handler body (avoids false
        // positives when a route delegates to an imported controller whose body isn't in this file).
        if !inspected_any_handler {
            return;
        }

        let upper_method = method.to_ascii_uppercase();
        self.emit(
            node,
            SmellKind::UnvalidatedRouteHandler,
            SmellSeverity::Warning,
            format!(
                "Mutating route `{upper_method} {route_path}` has no visible auth or input validation"
            ),
        );
    }

    fn check_nextjs_route_export(&mut self, node: Node<'tree>) {
        if is_healthcheck_path(&self.ctx.path.to_string_lossy()) {
            return;
        }

        let Some(decl) = node.child_by_field_name("declaration") else {
            return;
        };

        match decl.kind() {
            "function_declaration" => {
                let Some(name_node) = decl.child_by_field_name("name") else {
                    return;
                };
                let method = self.text(name_node);
                if !matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
                    return;
                }
                if !subtree_has_ts_route_signal(self.ctx.source, decl) {
                    self.emit(
                        node,
                        SmellKind::UnvalidatedRouteHandler,
                        SmellSeverity::Warning,
                        format!(
                            "Exported `{method}` route handler has no visible auth or input validation"
                        ),
                    );
                }
            }
            "lexical_declaration" => {
                let mut cursor = decl.walk();
                for child in decl.named_children(&mut cursor) {
                    if child.kind() != "variable_declarator" {
                        continue;
                    }
                    let Some(name_node) = child.child_by_field_name("name") else {
                        continue;
                    };
                    let method = self.text(name_node);
                    if !matches!(method, "POST" | "PUT" | "PATCH" | "DELETE") {
                        continue;
                    }
                    let Some(value) = child.child_by_field_name("value") else {
                        continue;
                    };
                    if matches!(value.kind(), "arrow_function" | "function_expression")
                        && !subtree_has_ts_route_signal(self.ctx.source, value)
                    {
                        self.emit(
                            node,
                            SmellKind::UnvalidatedRouteHandler,
                            SmellSeverity::Warning,
                            format!(
                                "Exported `{method}` route handler has no visible auth or input validation"
                            ),
                        );
                    }
                }
            }
            _ => {}
        }
    }
}

// =============================================================================
// Detector 5: RemovedAssertionInRefactor (TS/JS)
// =============================================================================

fn detect_removed_assertions_ts(ctx: &FileSmellContext<'_>, findings: &mut Vec<SmellFinding>) {
    for hunk in ctx.hunks {
        if hunk.deleted_lines.is_empty() {
            continue;
        }

        let deleted_joined = hunk.deleted_lines.join("\n");
        let deleted_count = count_ts_assertions_in_text(&deleted_joined);
        if deleted_count == 0 {
            continue;
        }

        let added_count = hunk
            .new_span
            .and_then(|span| ctx.line_index.line_span_to_bytes(span))
            .map(|(start, end)| {
                let added_text = String::from_utf8_lossy(&ctx.source[start..end]);
                count_ts_assertions_in_text(&added_text)
            })
            .unwrap_or(0);

        if added_count < deleted_count {
            let line = hunk
                .new_span
                .map(|s| s.start.max(1))
                .unwrap_or_else(|| hunk.old_start.max(1));
            let snippet_src = hunk
                .deleted_lines
                .iter()
                .find(|l| count_ts_assertions_in_text(l) > 0)
                .or_else(|| hunk.deleted_lines.first())
                .map(String::as_str)
                .unwrap_or("");
            findings.push(SmellFinding {
                file: ctx.path.to_path_buf(),
                line,
                column: 1,
                kind: SmellKind::RemovedAssertionInRefactor,
                severity: SmellSeverity::High,
                message: format!(
                    "Refactor hunk dropped assertions ({deleted_count} deleted, {added_count} added)"
                ),
                snippet: truncate_snippet(snippet_src, 100),
            });
        }
    }
}

/// Comment- and string-safe lexical counter for TS/JS assertion calls and `.should` expressions.
fn count_ts_assertions_in_text(text: &str) -> usize {
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Tok {
        Ident(String),
        Dot,
        LParen,
        Other,
    }

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens: Vec<Tok> = Vec::new();
    let mut line_start = true;

    while i < len {
        let b = bytes[i];

        if b == b'\n' {
            line_start = true;
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Skip JSDoc continuation lines like ` * expect(x).toBe(1)`.
        if line_start && b == b'*' && (i + 1 >= len || matches!(bytes[i + 1], b' ' | b'\t' | b'/'))
        {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        line_start = false;

        // Line comment `//...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment `/*...*/`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }

        // String / template literals (single/double quotes stop at `\n` so JSX apostrophes
        // such as `<div>We can't load</div>` never swallow subsequent deleted assertions).
        if matches!(b, b'"' | b'\'' | b'`') {
            let quote = b;
            let multiline = quote == b'`';
            i += 1;
            while i < len {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(len);
                    continue;
                }
                if !multiline && bytes[i] == b'\n' {
                    break;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(Tok::Other);
            continue;
        }

        if b == b'.' {
            tokens.push(Tok::Dot);
            i += 1;
            continue;
        }
        if b == b'(' {
            tokens.push(Tok::LParen);
            i += 1;
            continue;
        }

        if is_js_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_js_ident_continue(bytes[i]) {
                i += 1;
            }
            if let Ok(ident) = std::str::from_utf8(&bytes[start..i]) {
                tokens.push(Tok::Ident(ident.to_string()));
            }
            continue;
        }

        tokens.push(Tok::Other);
        i += 1;
    }

    let mut count = 0usize;
    let tlen = tokens.len();
    for idx in 0..tlen {
        let Tok::Ident(ref name) = tokens[idx] else {
            continue;
        };
        let prev = idx.checked_sub(1).and_then(|p| tokens.get(p));
        let next = tokens.get(idx + 1);

        // Skip function declarations like `function assertHelper() {}`
        if matches!(prev, Some(Tok::Ident(kw)) if kw == "function") {
            continue;
        }

        // Chai BDD `.should`
        if name == "should" && matches!(prev, Some(Tok::Dot)) {
            count += 1;
            continue;
        }

        // `assert.<method>(...)` (e.g. `assert.strictEqual(...)`, `assert.deepEqual(...)`)
        if name == "assert"
            && !matches!(prev, Some(Tok::Dot))
            && matches!(next, Some(Tok::Dot))
            && matches!(tokens.get(idx + 2), Some(Tok::Ident(_)))
            && matches!(tokens.get(idx + 3), Some(Tok::LParen))
        {
            count += 1;
            continue;
        }

        // Direct or method assertion call: `expect(...)`, `assert(...)`, `expect*(...)`,
        // `assert*(...)`, `verify*(...)`, `res.expect(...)`.
        if matches!(next, Some(Tok::LParen)) && is_ts_assertion_ident(name) {
            // Avoid double-counting `assert.assertX(...)` already counted above.
            let already_counted_assert_member = idx >= 2
                && matches!(prev, Some(Tok::Dot))
                && matches!(tokens.get(idx - 2), Some(Tok::Ident(obj)) if obj == "assert");
            if !already_counted_assert_member {
                count += 1;
            }
        }
    }

    count
}

// =============================================================================
// Shared AST & Lexical Helpers
// =============================================================================

fn node_text<'a>(source: &'a [u8], node: Node<'_>) -> &'a str {
    std::str::from_utf8(&source[node.start_byte()..node.end_byte()]).unwrap_or("")
}

fn non_comment_named_children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|c| c.kind() != "comment")
        .collect()
}

fn nth_non_comment_named_child(node: Node<'_>, idx: usize) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|c| c.kind() != "comment")
        .nth(idx)
}

fn unwrap_parens(mut node: Node<'_>) -> Node<'_> {
    while node.kind() == "parenthesized_expression" {
        if let Some(inner) = nth_non_comment_named_child(node, 0) {
            node = inner;
        } else {
            break;
        }
    }
    node
}

fn collect_member_chain<'a>(source: &'a [u8], node: Node<'_>) -> Option<Vec<&'a str>> {
    let mut parts = Vec::new();
    let mut cur = unwrap_parens(node);
    loop {
        match cur.kind() {
            "identifier" | "property_identifier" => {
                parts.push(node_text(source, cur));
                break;
            }
            "member_expression" => {
                let prop = cur.child_by_field_name("property")?;
                parts.push(node_text(source, prop));
                cur = unwrap_parens(cur.child_by_field_name("object")?);
            }
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts)
}

fn is_ts_assertion_ident(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "expect"
        || lower == "assert"
        || lower.starts_with("expect")
        || lower.starts_with("assert")
}

fn call_has_chained_matcher(call_node: Node<'_>) -> bool {
    let mut cur = call_node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "parenthesized_expression" | "await_expression" => {
                cur = parent;
            }
            "member_expression" => {
                return parent
                    .child_by_field_name("object")
                    .is_some_and(|o| o.id() == cur.id());
            }
            _ => return false,
        }
    }
    false
}

fn is_always_truthy_ts_literal(source: &[u8], node: Node<'_>) -> bool {
    match node.kind() {
        "true" | "object" | "array" => true,
        "number" => !matches!(node_text(source, node).trim(), "0" | "0.0" | "0n" | "-0"),
        "string" | "template_string" => {
            extract_static_string(source, node).is_some_and(|s| !s.is_empty())
        }
        _ => false,
    }
}

fn is_always_falsy_ts_literal(source: &[u8], node: Node<'_>) -> bool {
    match node.kind() {
        "false" | "null" => true,
        "identifier" | "undefined" => is_undefined_node(source, node),
        "number" => matches!(node_text(source, node).trim(), "0" | "0.0" | "0n" | "-0"),
        "string" | "template_string" => {
            extract_static_string(source, node).is_some_and(|s| s.is_empty())
        }
        _ => false,
    }
}

fn is_undefined_node(source: &[u8], node: Node<'_>) -> bool {
    node.kind() == "undefined"
        || (node.kind() == "identifier" && node_text(source, node) == "undefined")
}

fn expressions_tautologically_equal(source: &[u8], lhs: Node<'_>, rhs: Node<'_>) -> bool {
    let Some(norm_l) = canonical_pure_expr(source, lhs) else {
        return false;
    };
    let Some(norm_r) = canonical_pure_expr(source, rhs) else {
        return false;
    };
    !norm_l.is_empty() && norm_l == norm_r
}

/// Produce a whitespace- and comment-normalized representation of a pure expression.
/// Returns `None` if the expression contains calls, allocations, awaits, mutations, or parse errors.
fn canonical_pure_expr(source: &[u8], node: Node<'_>) -> Option<String> {
    let u = unwrap_parens(node);
    match u.kind() {
        "comment" => Some(String::new()),
        "call_expression"
        | "new_expression"
        | "await_expression"
        | "update_expression"
        | "assignment_expression"
        | "augmented_assignment_expression"
        | "yield_expression"
        | "ERROR" => None,
        "string" | "template_string" => {
            if let Some(unquoted) = extract_static_string(source, u) {
                Some(format!("STR:{unquoted:?}"))
            } else {
                // Template string with interpolations: normalize children.
                let mut out = String::from("TPL(");
                let mut cursor = u.walk();
                for child in u.children(&mut cursor) {
                    if child.kind() == "comment" {
                        continue;
                    }
                    let part = canonical_pure_expr(source, child)?;
                    out.push_str(&part);
                }
                out.push(')');
                Some(out)
            }
        }
        _ => {
            if u.child_count() == 0 {
                return Some(node_text(source, u).trim().to_string());
            }
            let mut out = String::new();
            let mut cursor = u.walk();
            for child in u.children(&mut cursor) {
                if child.kind() == "comment" {
                    continue;
                }
                let part = canonical_pure_expr(source, child)?;
                if !part.is_empty() {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(&part);
                }
            }
            Some(out)
        }
    }
}

fn extract_static_string(source: &[u8], node: Node<'_>) -> Option<String> {
    let u = unwrap_parens(node);
    match u.kind() {
        "string" => {
            let raw = node_text(source, u);
            if raw.len() >= 2
                && ((raw.starts_with('"') && raw.ends_with('"'))
                    || (raw.starts_with('\'') && raw.ends_with('\'')))
            {
                Some(raw[1..raw.len() - 1].to_string())
            } else {
                None
            }
        }
        "template_string" => {
            let mut cursor = u.walk();
            let has_interp = u
                .named_children(&mut cursor)
                .any(|c| c.kind() == "template_substitution");
            if has_interp {
                return None;
            }
            let raw = node_text(source, u);
            if raw.len() >= 2 && raw.starts_with('`') && raw.ends_with('`') {
                Some(raw[1..raw.len() - 1].to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn derive_ts_subject_stem(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    let no_ext = strip_ts_js_ext(&name);
    let stem = no_ext
        .strip_suffix(".test")
        .or_else(|| no_ext.strip_suffix(".spec"))
        .or_else(|| no_ext.strip_suffix("_test"))
        .or_else(|| no_ext.strip_suffix("_spec"))
        .or_else(|| no_ext.strip_suffix("-test"))
        .or_else(|| no_ext.strip_suffix("-spec"))
        .unwrap_or(no_ext);
    if stem.is_empty() || matches!(stem, "setup" | "test_utils" | "test-utils" | "helpers") {
        None
    } else {
        Some(stem.to_string())
    }
}

fn extract_specifier_leaf_stem(specifier: &str) -> Option<String> {
    let clean = specifier.split(['?', '#']).next().unwrap_or(specifier);
    let segments: Vec<&str> = clean
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect();
    let last = (*segments.last()?).to_ascii_lowercase();
    let stripped_last = strip_ts_js_ext(&last);
    if stripped_last == "index" && segments.len() >= 2 {
        let prev = segments[segments.len() - 2].to_ascii_lowercase();
        let stripped_prev = strip_ts_js_ext(&prev);
        if !stripped_prev.is_empty() {
            return Some(stripped_prev.to_string());
        }
    }
    if stripped_last.is_empty() {
        None
    } else {
        Some(stripped_last.to_string())
    }
}

fn strip_ts_js_ext(s: &str) -> &str {
    for ext in [".tsx", ".jsx", ".mts", ".cts", ".mjs", ".cjs", ".ts", ".js"] {
        if let Some(base) = s.strip_suffix(ext) {
            return base;
        }
    }
    s
}

fn subtree_preserves_original_module(source: &[u8], root: Node<'_>) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "comment" {
            continue;
        }
        if matches!(
            node.kind(),
            "identifier" | "property_identifier" | "shorthand_property_identifier_pattern"
        ) && matches!(
            node_text(source, node),
            "importOriginal" | "requireActual" | "importActual"
        ) {
            return true;
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() != "comment" {
                stack.push(child);
            }
        }
    }
    false
}

fn collect_local_handler_nodes<'tree>(
    source: &[u8],
    root: Node<'tree>,
) -> BTreeMap<String, Node<'tree>> {
    let mut map = BTreeMap::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        let target = if child.kind() == "export_statement" {
            child.child_by_field_name("declaration")
        } else {
            Some(child)
        };
        let Some(decl) = target else {
            continue;
        };
        match decl.kind() {
            "function_declaration" => {
                if let Some(name) = decl.child_by_field_name("name") {
                    map.insert(node_text(source, name).to_string(), decl);
                }
            }
            "lexical_declaration" | "variable_declaration" => {
                let mut d_cur = decl.walk();
                for item in decl.named_children(&mut d_cur) {
                    if item.kind() == "variable_declarator"
                        && let (Some(name), Some(val)) = (
                            item.child_by_field_name("name"),
                            item.child_by_field_name("value"),
                        )
                        && matches!(val.kind(), "arrow_function" | "function_expression")
                    {
                        map.insert(node_text(source, name).to_string(), val);
                    }
                }
            }
            _ => {}
        }
    }
    map
}

fn is_router_receiver(source: &[u8], obj: Node<'_>) -> bool {
    let u = unwrap_parens(obj);
    let leaf = match u.kind() {
        "identifier" => node_text(source, u),
        "member_expression" => u
            .child_by_field_name("property")
            .map(|p| node_text(source, p))
            .unwrap_or(""),
        _ => return false,
    };
    let lower = leaf.to_ascii_lowercase();
    lower == "app"
        || lower == "router"
        || lower.ends_with("router")
        || lower.ends_with("_app")
        || lower == "expressapp"
}

fn is_healthcheck_path(path: &str) -> bool {
    let normalized = path.trim().trim_end_matches('/').to_ascii_lowercase();
    normalized.split(['/', '\\']).any(|seg| {
        matches!(
            seg,
            "health" | "healthz" | "ping" | "ready" | "readyz" | "metrics"
        )
    })
}

fn subtree_has_ts_route_signal(source: &[u8], root: Node<'_>) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if kind == "comment" {
            continue;
        }
        // Do NOT treat raw `JSON.parse(...)` or `parseInt(...)` as schema/auth validation.
        if kind == "call_expression"
            && let Some(func) = node.child_by_field_name("function")
            && matches!(
                node_text(source, unwrap_parens(func)).trim(),
                "JSON.parse" | "parseInt" | "parseFloat"
            )
        {
            continue;
        }
        match kind {
            "number" => {
                if matches!(
                    node_text(source, node).trim(),
                    "400" | "401" | "403" | "422"
                ) && is_ts_http_status_context(source, node)
                {
                    return true;
                }
            }
            "identifier"
            | "property_identifier"
            | "type_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern" => {
                if text_has_ts_route_signal(node_text(source, node)) {
                    return true;
                }
            }
            "string" | "template_string" => {
                // Skip arbitrary data strings (e.g. `{ token: "..." }` or `"session"` payload keys)
                // except explicit HTTP auth/validation error messages.
                if let Some(unquoted) = extract_static_string(source, node)
                    && matches!(
                        unquoted.trim().to_ascii_lowercase().as_str(),
                        "unauthorized" | "forbidden" | "bad request" | "unauthenticated"
                    )
                {
                    return true;
                }
                continue;
            }
            _ => {}
        }
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() != "comment" {
                stack.push(child);
            }
        }
    }
    false
}

fn is_ts_http_status_context(source: &[u8], num_node: Node<'_>) -> bool {
    let mut cur = num_node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "parenthesized_expression" => cur = parent,
            "pair" => {
                return parent.child_by_field_name("key").is_some_and(|k| {
                    let t = node_text(source, k).trim().trim_matches(['"', '\'']);
                    matches!(t, "status" | "statusCode" | "code")
                });
            }
            "arguments" => {
                return parent.parent().is_some_and(|call| match call.kind() {
                    "new_expression" => call.child_by_field_name("constructor").is_some_and(|c| {
                        node_text(source, c).contains("Error")
                            || node_text(source, c).contains("Response")
                    }),
                    "call_expression" => call.child_by_field_name("function").is_some_and(|f| {
                        let ft = node_text(source, f).to_ascii_lowercase();
                        ft.ends_with("status")
                            || ft.ends_with("sendstatus")
                            || ft.ends_with("code")
                            || ft.contains("abort")
                            || ft.contains("error")
                    }),
                    _ => false,
                });
            }
            _ => return false,
        }
    }
    false
}

fn text_has_ts_route_signal(text: &str) -> bool {
    let words = split_ident_words(text);
    for (idx, word) in words.iter().enumerate() {
        let w = word.as_str();
        if matches!(
            w,
            "auth"
                | "authn"
                | "authz"
                | "oauth"
                | "authenticate"
                | "authenticated"
                | "authentication"
                | "authorize"
                | "authorized"
                | "authorization"
                | "unauthenticated"
                | "unauthorized"
                | "forbidden"
                | "session"
                | "sessions"
                | "token"
                | "tokens"
                | "jwt"
                | "verify"
                | "verified"
                | "verification"
                | "guard"
                | "guards"
                | "protect"
                | "protected"
                | "middleware"
                | "middlewares"
                | "zod"
                | "parse"
                | "parsed"
                | "parser"
                | "validate"
                | "validated"
                | "validation"
                | "validator"
                | "schema"
                | "schemas"
                | "joi"
                | "yup"
                | "valibot"
                | "ajv"
                | "400"
                | "401"
                | "403"
        ) {
            return true;
        }
        if w == "bad" && words.get(idx + 1).map(String::as_str) == Some("request") {
            return true;
        }
    }
    false
}

/// Split an identifier or phrase into lowercase camelCase / snake_case / whitespace words.
fn split_ident_words(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut cur = String::new();

    for (i, &ch) in chars.iter().enumerate() {
        if !ch.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let prev = i.checked_sub(1).and_then(|p| chars.get(p).copied());
        let next = chars.get(i + 1).copied();

        let split_before = if cur.is_empty() {
            false
        } else if ch.is_ascii_uppercase() {
            prev.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
                || (prev.is_some_and(|p| p.is_ascii_uppercase())
                    && next.is_some_and(|n| n.is_ascii_lowercase()))
        } else if ch.is_ascii_digit() {
            prev.is_some_and(|p| p.is_ascii_alphabetic())
        } else {
            prev.is_some_and(|p| p.is_ascii_digit())
        };

        if split_before && !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
        cur.push(ch.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

fn is_js_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_js_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn truncate_snippet(s: &str, max_chars: usize) -> String {
    let compact: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = compact.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

fn finalize_findings(findings: &mut Vec<SmellFinding>) {
    findings.sort_by(|a, b| {
        (
            &a.file,
            a.line,
            a.column,
            a.kind,
            Reverse(a.severity),
            &a.message,
        )
            .cmp(&(
                &b.file,
                b.line,
                b.column,
                b.kind,
                Reverse(b.severity),
                &b.message,
            ))
    });
    findings.dedup_by(|a, b| {
        a.file == b.file && a.line == b.line && a.column == b.column && a.kind == b.kind
    });
}
