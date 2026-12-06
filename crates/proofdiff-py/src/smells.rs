//! Deterministic <100ms AI Test Smell & Slop scanner for Python (M1).
//!
//! All detectors are diff-scoped (`changed_spans` / `hunks`), comment-safe (skipping Tree-sitter
//! `comment` nodes and `#` comments), and deterministic (sorted & deduplicated by
//! `(file, line, column, kind)`).

use proofdiff_core::{
    CoreError, FileSmellContext, Language, SmellFinding, SmellKind, SmellSeverity,
    diff::intersecting_hunk,
};
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::path::Path;
use tree_sitter::{Node, Parser};

/// Run all 6 deterministic M1 smell detectors over a changed Python file.
pub fn scan_py_smells(ctx: &FileSmellContext<'_>) -> Result<Vec<SmellFinding>, CoreError> {
    if ctx.language != Language::Python {
        return Err(CoreError::UnsupportedLanguage(ctx.path.to_path_buf()));
    }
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
        detect_removed_assertions_py(ctx, &mut findings);
    }

    if !ctx.changed_spans.is_empty() {
        let mut parser = Parser::new();
        let py_lang = tree_sitter_python::LANGUAGE.into();
        parser
            .set_language(&py_lang)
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
        let pydantic_classes = if !is_test {
            collect_pydantic_class_names(ctx.source, root)
        } else {
            BTreeSet::new()
        };
        let subject_stem = if is_test {
            derive_py_subject_stem(ctx.path)
        } else {
            None
        };

        let mut scanner = PySmellScanner {
            ctx,
            is_test,
            subject_stem,
            pydantic_classes,
            findings: &mut findings,
        };
        scanner.visit(root, false);
    }

    finalize_findings(&mut findings);
    Ok(findings)
}

struct PySmellScanner<'a> {
    ctx: &'a FileSmellContext<'a>,
    is_test: bool,
    subject_stem: Option<String>,
    pydantic_classes: BTreeSet<String>,
    findings: &'a mut Vec<SmellFinding>,
}

impl<'a> PySmellScanner<'a> {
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

    fn visit(&mut self, node: Node<'_>, inside_function: bool) {
        // O(diff_size) sound subtree pruning.
        if intersecting_hunk(self.ctx.changed_spans, node.start_byte(), node.end_byte()).is_none() {
            return;
        }

        let kind = node.kind();
        if kind == "comment" {
            return;
        }

        match kind {
            "except_clause" | "except_group_clause" => {
                // Detector 4: SilentCatchBlock (any file).
                self.check_silent_except(node);
            }
            "function_definition" if self.is_test && !inside_function => {
                // Detector 1: AssertionlessTest.
                self.check_assertionless_test(node);
            }
            "assert_statement" if self.is_test => {
                // Detector 2: TautologicalAssertion (`assert ...`).
                self.check_tautological_assert_stmt(node);
            }
            "call" if self.is_test => {
                // Detector 2: TautologicalAssertion (`self.assert*`).
                self.check_tautological_unittest_call(node);
                // Detector 3: SelfMockingUnderTest (`patch` / `monkeypatch.setattr`).
                self.check_self_mocking_call(node);
            }
            "decorated_definition" if !self.is_test => {
                // Detector 6: UnvalidatedRouteHandler.
                self.check_decorated_route_handler(node);
            }
            _ => {}
        }

        let next_inside_fn = inside_function || kind == "function_definition";
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() != "comment" {
                self.visit(child, next_inside_fn);
            }
        }
    }

    // -------------------------------------------------------------------------
    // Detector 1: AssertionlessTest
    // -------------------------------------------------------------------------
    fn check_assertionless_test(&mut self, fn_node: Node<'_>) {
        // Never flag fixture helper definitions inside `conftest.py`.
        if self
            .ctx
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("conftest.py"))
        {
            return;
        }
        let Some(name_node) = fn_node.child_by_field_name("name") else {
            return;
        };
        let fn_name = self.text(name_node);
        if !fn_name.starts_with("test_") {
            return;
        }

        // Skip decorated tests with skip/xfail markers or `@pytest.fixture` fixtures.
        if let Some(parent) = fn_node.parent()
            && parent.kind() == "decorated_definition"
            && self.has_skip_xfail_or_fixture_decorator(parent)
        {
            return;
        }

        let Some(body) = fn_node.child_by_field_name("body") else {
            return;
        };
        if intersecting_hunk(
            self.ctx.changed_spans,
            fn_node.start_byte(),
            fn_node.end_byte(),
        )
        .is_none()
        {
            return;
        }

        if !self.subtree_has_py_assertion(body) {
            self.emit(
                fn_node,
                SmellKind::AssertionlessTest,
                SmellSeverity::High,
                format!("Test `{fn_name}` executes without any assertions"),
            );
        }
    }

    fn has_skip_xfail_or_fixture_decorator(&self, decorated_def: Node<'_>) -> bool {
        let mut cursor = decorated_def.walk();
        for child in decorated_def.named_children(&mut cursor) {
            if child.kind() != "decorator" {
                continue;
            }
            let Some(expr) = nth_non_comment_named_child(child, 0) else {
                continue;
            };
            let target = if expr.kind() == "call" {
                expr.child_by_field_name("function").unwrap_or(expr)
            } else {
                expr
            };
            let compact: String = self
                .text(target)
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            let lower = compact.to_ascii_lowercase();
            if lower == "pytest.fixture"
                || lower == "fixture"
                || lower.ends_with(".fixture")
                || lower == "pytest.mark.skip"
                || lower == "pytest.mark.skipif"
                || lower == "pytest.mark.xfail"
                || lower == "unittest.skip"
                || lower == "unittest.skipif"
                || lower == "unittest.skipunless"
                || lower.ends_with(".mark.skip")
                || lower.ends_with(".mark.skipif")
                || lower.ends_with(".mark.xfail")
                || matches!(
                    lower.as_str(),
                    "mark.skip" | "mark.skipif" | "mark.xfail" | "skip" | "skipif" | "xfail"
                )
            {
                return true;
            }
        }
        false
    }

    fn subtree_has_py_assertion(&self, body: Node<'_>) -> bool {
        let mut stack = vec![(body, false)];
        while let Some((node, in_with)) = stack.pop() {
            let kind = node.kind();
            if kind == "comment" {
                continue;
            }
            if is_docstring_stmt(node) {
                continue;
            }
            match kind {
                "assert_statement" => return true,
                "call" => {
                    if let Some(func) = node.child_by_field_name("function")
                        && self.is_py_assertion_call(func, in_with)
                    {
                        return true;
                    }
                }
                _ => {}
            }
            let child_in_with = in_with || matches!(kind, "with_clause" | "with_item");
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() != "comment" {
                    stack.push((child, child_in_with));
                }
            }
        }
        false
    }

    fn is_py_assertion_call(&self, func: Node<'_>, in_with: bool) -> bool {
        let u = unwrap_parens(func);
        match u.kind() {
            "identifier" => {
                let name = self.text(u);
                name.starts_with("assert_") || (in_with && matches!(name, "raises" | "warns"))
            }
            "attribute" => {
                let Some(attr_node) = u.child_by_field_name("attribute") else {
                    return false;
                };
                let attr = self.text(attr_node);
                if attr.starts_with("assert_") {
                    return true;
                }
                if let Some(obj) = u.child_by_field_name("object") {
                    let obj_leaf = extract_attr_leaf(self.ctx.source, obj);
                    if obj_leaf == "pytest" && matches!(attr, "raises" | "warns") {
                        return true;
                    }
                    if obj_leaf == "self" && attr.starts_with("assert") {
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
    fn check_tautological_assert_stmt(&mut self, node: Node<'_>) {
        let Some(raw_cond) = nth_non_comment_named_child(node, 0) else {
            return;
        };
        let cond = unwrap_parens(raw_cond);

        match cond.kind() {
            "true" => {
                self.emit(
                    node,
                    SmellKind::TautologicalAssertion,
                    SmellSeverity::High,
                    "Tautological `assert True` always passes".to_string(),
                );
            }
            "tuple" if nth_non_comment_named_child(cond, 0).is_some() => {
                self.emit(
                    node,
                    SmellKind::TautologicalAssertion,
                    SmellSeverity::High,
                    "Tautological `assert (..., ...)` checks a non-empty tuple, which is always truthy in Python".to_string(),
                );
            }
            "false" => {
                // Anti-false-positive: `assert False` is an intentional failure sentinel.
            }
            "not_operator" => {
                if cond
                    .child_by_field_name("argument")
                    .is_some_and(|arg| unwrap_parens(arg).kind() == "false")
                {
                    self.emit(
                        node,
                        SmellKind::TautologicalAssertion,
                        SmellSeverity::High,
                        "Tautological `assert not False` always passes".to_string(),
                    );
                }
            }
            "comparison_operator" if self.is_tautological_py_comparison(cond) => {
                self.emit(
                    node,
                    SmellKind::TautologicalAssertion,
                    SmellSeverity::High,
                    "Tautological assertion compares identical operands".to_string(),
                );
            }
            _ => {}
        }
    }

    fn is_tautological_py_comparison(&self, cmp: Node<'_>) -> bool {
        let mut operands = Vec::new();
        let mut ops = Vec::new();
        let mut cursor = cmp.walk();
        for child in cmp.children(&mut cursor) {
            if child.kind() == "comment" {
                continue;
            }
            if child.is_named() {
                operands.push(child);
            } else {
                let op_norm = self
                    .text(child)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if !op_norm.is_empty() {
                    ops.push(op_norm);
                }
            }
        }
        if operands.len() == 2 && ops.len() == 1 && matches!(ops[0].as_str(), "==" | "is") {
            return expressions_tautologically_equal_py(self.ctx.source, operands[0], operands[1]);
        }
        false
    }

    fn check_tautological_unittest_call(&mut self, node: Node<'_>) {
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        let u_func = unwrap_parens(func);
        if u_func.kind() != "attribute" {
            return;
        }
        let Some(obj) = u_func.child_by_field_name("object") else {
            return;
        };
        let Some(attr) = u_func.child_by_field_name("attribute") else {
            return;
        };
        if self.text(unwrap_parens(obj)) != "self" {
            return;
        }
        let method = self.text(attr);
        let Some(args_node) = node.child_by_field_name("arguments") else {
            return;
        };
        let pos_args = positional_arguments(args_node);

        match method {
            "assertEqual" | "assertIs" | "assertDictEqual" | "assertListEqual"
            | "assertSetEqual" | "assertTupleEqual" => {
                if pos_args.len() >= 2
                    && expressions_tautologically_equal_py(
                        self.ctx.source,
                        pos_args[0],
                        pos_args[1],
                    )
                {
                    self.emit(
                        node,
                        SmellKind::TautologicalAssertion,
                        SmellSeverity::High,
                        format!("Tautological `self.{method}` compares identical operands"),
                    );
                }
            }
            "assertTrue" => {
                if let Some(&arg0) = pos_args.first() {
                    let u = unwrap_parens(arg0);
                    let is_always_true = u.kind() == "true"
                        || (u.kind() == "tuple" && nth_non_comment_named_child(u, 0).is_some())
                        || (u.kind() == "not_operator"
                            && u.child_by_field_name("argument")
                                .is_some_and(|a| unwrap_parens(a).kind() == "false"))
                        || (u.kind() == "comparison_operator"
                            && self.is_tautological_py_comparison(u));
                    if is_always_true {
                        self.emit(
                            node,
                            SmellKind::TautologicalAssertion,
                            SmellSeverity::High,
                            "Tautological `self.assertTrue(...)` always passes".to_string(),
                        );
                    }
                }
            }
            "assertFalse" => {
                if let Some(&arg0) = pos_args.first() {
                    let u = unwrap_parens(arg0);
                    let is_always_false = u.kind() == "false"
                        || (u.kind() == "not_operator"
                            && u.child_by_field_name("argument")
                                .is_some_and(|a| unwrap_parens(a).kind() == "true"));
                    if is_always_false {
                        self.emit(
                            node,
                            SmellKind::TautologicalAssertion,
                            SmellSeverity::High,
                            "Tautological `self.assertFalse(False)` always passes".to_string(),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    // -------------------------------------------------------------------------
    // Detector 3: SelfMockingUnderTest
    // -------------------------------------------------------------------------
    fn check_self_mocking_call(&mut self, node: Node<'_>) {
        let Some(ref subject_stem) = self.subject_stem else {
            return;
        };
        let Some(func) = node.child_by_field_name("function") else {
            return;
        };
        let Some(args_node) = node.child_by_field_name("arguments") else {
            return;
        };

        // Anti-false-positive: `wraps=...` preserves the real implementation as a spy.
        if has_keyword_arg(self.ctx.source, args_node, "wraps") {
            return;
        }

        let Some(parts) = collect_py_attr_chain(self.ctx.source, func) else {
            return;
        };
        let pos_args = positional_arguments(args_node);

        // Form A: `patch("pkg.billing.calc_total")` / `mock.patch(...)` / `unittest.mock.patch(...)` / `mocker.patch(...)`
        let is_dotted_patch = matches!(
            parts.as_slice(),
            ["patch"] | ["mock", "patch"] | ["unittest", "mock", "patch"] | ["mocker", "patch"]
        );
        if is_dotted_patch {
            let target_node = pos_args
                .first()
                .copied()
                .or_else(|| keyword_arg_value(self.ctx.source, args_node, "target"));
            if let Some(target_node) = target_node
                && let Some(target) = extract_py_static_string(self.ctx.source, target_node)
                && is_self_mock_dotted_target(&target, subject_stem)
            {
                self.emit(
                    node,
                    SmellKind::SelfMockingUnderTest,
                    SmellSeverity::High,
                    format!(
                        "Test patches symbol `{target}` directly on the module under test (`{subject_stem}`)"
                    ),
                );
            }
            return;
        }

        // Form B: `monkeypatch.setattr(billing, "apply_discount", ...)` / `monkeypatch.setattr("billing.apply_discount", ...)`
        // and `patch.object(billing, "apply_discount", ...)` / `mocker.patch.object(...)`.
        let is_setattr_or_patch_object = matches!(
            parts.as_slice(),
            ["monkeypatch", "setattr"]
                | ["patch", "object"]
                | ["mock", "patch", "object"]
                | ["unittest", "mock", "patch", "object"]
                | ["mocker", "patch", "object"]
        );
        if is_setattr_or_patch_object {
            // 2-arg string form: `monkeypatch.setattr("pkg.billing.apply_discount", fn)`
            if let Some(&arg0) = pos_args.first()
                && let Some(dotted) = extract_py_static_string(self.ctx.source, arg0)
            {
                if is_self_mock_dotted_target(&dotted, subject_stem) {
                    self.emit(
                        node,
                        SmellKind::SelfMockingUnderTest,
                        SmellSeverity::High,
                        format!(
                            "Test monkeypatches symbol `{dotted}` directly on the module under test (`{subject_stem}`)"
                        ),
                    );
                }
                return;
            }

            // 3-arg object+attr form: `monkeypatch.setattr(billing, "apply_discount", fn)` / `patch.object(billing, "calc_total")`
            let target_obj = pos_args
                .first()
                .copied()
                .or_else(|| keyword_arg_value(self.ctx.source, args_node, "target"));
            let attr_arg = pos_args
                .get(1)
                .copied()
                .or_else(|| keyword_arg_value(self.ctx.source, args_node, "attribute"))
                .or_else(|| keyword_arg_value(self.ctx.source, args_node, "name"));

            if let (Some(obj), Some(attr_node)) = (target_obj, attr_arg)
                && let Some(attr_name) = extract_py_static_string(self.ctx.source, attr_node)
            {
                let obj_leaf = extract_attr_leaf(self.ctx.source, obj).to_ascii_lowercase();
                if obj_leaf == *subject_stem && !is_external_io_symbol(&attr_name) {
                    self.emit(
                        node,
                        SmellKind::SelfMockingUnderTest,
                        SmellSeverity::High,
                        format!(
                            "Test replaces `{obj_leaf}.{attr_name}` directly on the module under test"
                        ),
                    );
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Detector 4: SilentCatchBlock
    // -------------------------------------------------------------------------
    fn check_silent_except(&mut self, node: Node<'_>) {
        let mut cursor = node.walk();
        let named: Vec<Node<'_>> = node
            .named_children(&mut cursor)
            .filter(|c| c.kind() != "comment")
            .collect();

        let Some(block_pos) = named.iter().rposition(|n| n.kind() == "block") else {
            return;
        };
        let block = named[block_pos];
        if !block_is_only_pass_or_ellipsis(block) {
            return;
        }

        let header = &named[..block_pos];
        let (severity, msg) = if header.is_empty() {
            (
                SmellSeverity::High,
                "Bare `except:` block silently swallows all exceptions".to_string(),
            )
        } else if self.header_catches_broad_exception(header[0]) {
            (
                SmellSeverity::High,
                "Broad `except` block silently swallows exceptions with `pass`/`...`".to_string(),
            )
        } else {
            (
                SmellSeverity::Warning,
                "Specific `except` block silently ignores exception with `pass`/`...`".to_string(),
            )
        };

        self.emit(node, SmellKind::SilentCatchBlock, severity, msg);
    }

    fn header_catches_broad_exception(&self, header_node: Node<'_>) -> bool {
        let expr = if header_node.kind() == "as_pattern" {
            nth_non_comment_named_child(header_node, 0).unwrap_or(header_node)
        } else {
            header_node
        };
        let u = unwrap_parens(expr);
        if u.kind() == "tuple" {
            let mut cursor = u.walk();
            return u
                .named_children(&mut cursor)
                .filter(|c| c.kind() != "comment")
                .any(|item| is_broad_py_exception(self.ctx.source, item));
        }
        is_broad_py_exception(self.ctx.source, u)
    }

    // -------------------------------------------------------------------------
    // Detector 6: UnvalidatedRouteHandler
    // -------------------------------------------------------------------------
    fn check_decorated_route_handler(&mut self, decorated_def: Node<'_>) {
        let Some(def_node) = decorated_def.child_by_field_name("definition") else {
            return;
        };
        if def_node.kind() != "function_definition" {
            return;
        }

        let mut cursor = decorated_def.walk();
        let decorators: Vec<Node<'_>> = decorated_def
            .named_children(&mut cursor)
            .filter(|c| c.kind() == "decorator")
            .collect();

        let mut matched_route: Option<(String, String)> = None;
        let mut route_dec_ids = BTreeSet::new();

        for &dec in &decorators {
            if let Some(route_info) = self.inspect_route_decorator(dec) {
                route_dec_ids.insert(dec.id());
                match route_info {
                    RouteDecoratorOutcome::SkipHealthcheck => {}
                    RouteDecoratorOutcome::HasRouteProtection => return,
                    RouteDecoratorOutcome::MutatingRoute { method, path } => {
                        if matched_route.is_none() {
                            matched_route = Some((method, path));
                        }
                    }
                }
            }
        }

        let Some((method, route_path)) = matched_route else {
            return;
        };

        // 1. Check non-route auth/permission decorators on the same function.
        for &dec in &decorators {
            if !route_dec_ids.contains(&dec.id()) && decorator_has_auth_signal(self.ctx.source, dec)
            {
                return;
            }
        }

        // 2. Check function parameters for `Depends(...)` or Pydantic typed parameters.
        if let Some(params) = def_node.child_by_field_name("parameters")
            && self.params_have_validation_or_depends(params)
        {
            return;
        }

        // 3. Check function body (skipping comments and docstrings) for auth/validation signals.
        if let Some(body) = def_node.child_by_field_name("body")
            && subtree_has_py_route_body_signal(self.ctx.source, body)
        {
            return;
        }

        let label = if route_path.is_empty() {
            method
        } else {
            format!("{method} {route_path}")
        };
        self.emit(
            decorated_def,
            SmellKind::UnvalidatedRouteHandler,
            SmellSeverity::Warning,
            format!(
                "Mutating route handler `{label}` has no visible auth, `Depends`, Pydantic schema, or validation check"
            ),
        );
    }

    fn inspect_route_decorator(&self, dec: Node<'_>) -> Option<RouteDecoratorOutcome> {
        let expr = nth_non_comment_named_child(dec, 0)?;
        if expr.kind() != "call" {
            return None;
        }
        let func = expr.child_by_field_name("function")?;
        let u_func = unwrap_parens(func);
        if u_func.kind() != "attribute" {
            return None;
        }
        let attr = u_func.child_by_field_name("attribute")?;
        let method_name = self.text(attr);
        let args_node = expr.child_by_field_name("arguments")?;

        let http_method = match method_name {
            "post" | "put" | "patch" | "delete" => method_name.to_ascii_uppercase(),
            "route" | "api_route" => {
                let methods_val = keyword_arg_value(self.ctx.source, args_node, "methods")
                    .or_else(|| keyword_arg_value(self.ctx.source, args_node, "method"))?;
                extract_mutating_http_method(self.ctx.source, methods_val)?
            }
            _ => return None,
        };

        let pos_args = positional_arguments(args_node);
        let path = pos_args
            .first()
            .copied()
            .or_else(|| keyword_arg_value(self.ctx.source, args_node, "path"))
            .or_else(|| keyword_arg_value(self.ctx.source, args_node, "rule"))
            .and_then(|n| extract_py_static_string(self.ctx.source, n))
            .unwrap_or_default();

        if !path.is_empty() && is_healthcheck_path(&path) {
            return Some(RouteDecoratorOutcome::SkipHealthcheck);
        }

        // FastAPI router decorator protection: `@app.post("/x", dependencies=[Depends(require_auth)])`
        if subtree_has_depends_call(self.ctx.source, args_node) {
            return Some(RouteDecoratorOutcome::HasRouteProtection);
        }

        Some(RouteDecoratorOutcome::MutatingRoute {
            method: http_method,
            path,
        })
    }

    fn params_have_validation_or_depends(&self, params: Node<'_>) -> bool {
        if subtree_has_depends_call(self.ctx.source, params) {
            return true;
        }

        let mut cursor = params.walk();
        for param in params.named_children(&mut cursor) {
            if param.kind() == "comment" {
                continue;
            }
            if matches!(param.kind(), "typed_parameter" | "typed_default_parameter")
                && let Some(ty) = param.child_by_field_name("type")
                && self.type_annotation_is_pydantic_model(ty)
            {
                return true;
            }
        }
        false
    }

    fn type_annotation_is_pydantic_model(&self, ty: Node<'_>) -> bool {
        let mut stack = vec![ty];
        while let Some(node) = stack.pop() {
            if node.kind() == "comment" {
                continue;
            }
            if node.kind() == "identifier" {
                let ident = self.text(node);
                if self.pydantic_classes.contains(ident) {
                    return true;
                }
                // Heuristic for imported Pydantic/validation DTO models.
                // Raw `Request` / `WebSocket` / primitive containers remain excluded unless validated in body.
                if !matches!(
                    ident,
                    "Request"
                        | "HTTPRequest"
                        | "WebSocket"
                        | "Response"
                        | "Dict"
                        | "Any"
                        | "List"
                        | "Tuple"
                        | "Set"
                        | "Optional"
                        | "Union"
                ) && (ident == "BaseModel"
                    || ident.ends_with("BaseModel")
                    || ident.ends_with("Schema")
                    || ident.ends_with("Payload")
                    || ident.ends_with("Request")
                    || ident.ends_with("Input")
                    || ident.ends_with("Create")
                    || ident.ends_with("Update")
                    || ident.ends_with("Body")
                    || ident.ends_with("DTO")
                    || ident.ends_with("Model"))
                {
                    return true;
                }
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
}

enum RouteDecoratorOutcome {
    SkipHealthcheck,
    HasRouteProtection,
    MutatingRoute { method: String, path: String },
}

// =============================================================================
// Detector 5: RemovedAssertionInRefactor (Python)
// =============================================================================

fn detect_removed_assertions_py(ctx: &FileSmellContext<'_>, findings: &mut Vec<SmellFinding>) {
    for hunk in ctx.hunks {
        if hunk.deleted_lines.is_empty() {
            continue;
        }

        let deleted_joined = hunk.deleted_lines.join("\n");
        let deleted_count = count_py_assertions_in_text(&deleted_joined);
        if deleted_count == 0 {
            continue;
        }

        let added_count = hunk
            .new_span
            .and_then(|span| ctx.line_index.line_span_to_bytes(span))
            .map(|(start, end)| {
                let added_text = String::from_utf8_lossy(&ctx.source[start..end]);
                count_py_assertions_in_text(&added_text)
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
                .find(|l| count_py_assertions_in_text(l) > 0)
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

/// Comment- and string-safe lexical counter for Python assertions (`assert`, `pytest.raises`,
/// `pytest.warns`, `self.assert*`, `.assert_*`, `assert_*`, `verify_*`).
fn count_py_assertions_in_text(text: &str) -> usize {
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

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Python line comment `#...`
        if b == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // String literal (with optional prefix such as r, f, b, u, rb, rf, etc.)
        if let Some(after_str) = try_skip_py_string(bytes, i) {
            tokens.push(Tok::Other);
            i = after_str;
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

        if is_py_ident_start(b) {
            let start = i;
            i += 1;
            while i < len && is_py_ident_continue(bytes[i]) {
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

        // Skip function/class definitions (`def assert_helper():`).
        if matches!(prev, Some(Tok::Ident(kw)) if kw == "def" || kw == "class") {
            continue;
        }

        // Python `assert` statement keyword.
        if name == "assert" && !matches!(prev, Some(Tok::Dot)) {
            count += 1;
            continue;
        }

        // Call forms: `pytest.raises(...)`, `pytest.warns(...)`, `with raises(...)`,
        // `self.assert*(...)`, `*.assert_*(...)`, `assert_*(...)`.
        if matches!(next, Some(Tok::LParen)) {
            if matches!(prev, Some(Tok::Dot)) {
                let obj = idx
                    .checked_sub(2)
                    .and_then(|p| tokens.get(p))
                    .and_then(|t| match t {
                        Tok::Ident(s) => Some(s.as_str()),
                        _ => None,
                    });
                let is_pytest_ctx =
                    obj == Some("pytest") && matches!(name.as_str(), "raises" | "warns");
                let is_self_assert = obj == Some("self") && name.starts_with("assert");
                let is_method_helper = name.starts_with("assert_");
                if is_pytest_ctx || is_self_assert || is_method_helper {
                    count += 1;
                }
            } else if name.starts_with("assert_")
                || (matches!(prev, Some(Tok::Ident(kw)) if kw == "with")
                    && matches!(name.as_str(), "raises" | "warns"))
            {
                count += 1;
            }
        }
    }

    count
}

fn try_skip_py_string(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    let mut i = start;

    // Optional up to 2 string prefix letters (`r`, `u`, `b`, `f`, case-insensitive).
    let mut prefix_len = 0;
    while i < len
        && prefix_len < 2
        && matches!(bytes[i].to_ascii_lowercase(), b'r' | b'u' | b'b' | b'f')
    {
        i += 1;
        prefix_len += 1;
    }
    if i >= len || !matches!(bytes[i], b'"' | b'\'') {
        return None;
    }

    let quote = bytes[i];
    let is_triple = i + 2 < len && bytes[i + 1] == quote && bytes[i + 2] == quote;
    if is_triple {
        i += 3;
        while i < len {
            if bytes[i] == b'\\' {
                i = (i + 2).min(len);
                continue;
            }
            if i + 2 < len && bytes[i] == quote && bytes[i + 1] == quote && bytes[i + 2] == quote {
                return Some(i + 3);
            }
            i += 1;
        }
        Some(len)
    } else {
        i += 1;
        while i < len {
            if bytes[i] == b'\\' {
                i = (i + 2).min(len);
                continue;
            }
            if bytes[i] == quote {
                return Some(i + 1);
            }
            if bytes[i] == b'\n' {
                return Some(i);
            }
            i += 1;
        }
        Some(len)
    }
}

// =============================================================================
// Shared Python AST & Lexical Helpers
// =============================================================================

fn node_text<'a>(source: &'a [u8], node: Node<'_>) -> &'a str {
    std::str::from_utf8(&source[node.start_byte()..node.end_byte()]).unwrap_or("")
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

fn is_docstring_stmt(node: Node<'_>) -> bool {
    if node.kind() != "expression_statement" {
        return false;
    }
    let first = nth_non_comment_named_child(node, 0);
    let second = nth_non_comment_named_child(node, 1);
    second.is_none() && first.is_some_and(|c| matches!(c.kind(), "string" | "concatenated_string"))
}

fn positional_arguments(args_node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = args_node.walk();
    args_node
        .named_children(&mut cursor)
        .filter(|c| {
            !matches!(
                c.kind(),
                "comment" | "keyword_argument" | "list_splat" | "dictionary_splat"
            )
        })
        .collect()
}

fn keyword_arg_value<'tree>(
    source: &[u8],
    args_node: Node<'tree>,
    kw_name: &str,
) -> Option<Node<'tree>> {
    let mut cursor = args_node.walk();
    for child in args_node.named_children(&mut cursor) {
        if child.kind() == "keyword_argument"
            && let (Some(name), Some(val)) = (
                child.child_by_field_name("name"),
                child.child_by_field_name("value"),
            )
            && node_text(source, name) == kw_name
        {
            return Some(val);
        }
    }
    None
}

fn has_keyword_arg(source: &[u8], args_node: Node<'_>, kw_name: &str) -> bool {
    keyword_arg_value(source, args_node, kw_name).is_some()
}

fn collect_py_attr_chain<'a>(source: &'a [u8], node: Node<'_>) -> Option<Vec<&'a str>> {
    let mut parts = Vec::new();
    let mut cur = unwrap_parens(node);
    loop {
        match cur.kind() {
            "identifier" => {
                parts.push(node_text(source, cur));
                break;
            }
            "attribute" => {
                let attr = cur.child_by_field_name("attribute")?;
                parts.push(node_text(source, attr));
                cur = unwrap_parens(cur.child_by_field_name("object")?);
            }
            _ => return None,
        }
    }
    parts.reverse();
    Some(parts)
}

fn extract_attr_leaf<'a>(source: &'a [u8], node: Node<'_>) -> &'a str {
    let u = unwrap_parens(node);
    match u.kind() {
        "identifier" => node_text(source, u),
        "attribute" => u
            .child_by_field_name("attribute")
            .map(|a| node_text(source, a))
            .unwrap_or(""),
        _ => "",
    }
}

fn expressions_tautologically_equal_py(source: &[u8], lhs: Node<'_>, rhs: Node<'_>) -> bool {
    let Some(norm_l) = canonical_pure_py_expr(source, lhs) else {
        return false;
    };
    let Some(norm_r) = canonical_pure_py_expr(source, rhs) else {
        return false;
    };
    !norm_l.is_empty() && norm_l == norm_r
}

/// Produce a whitespace- and comment-normalized representation of a pure Python expression.
/// Returns `None` if the expression contains calls, awaits, yields, walrus assignments, or errors.
fn canonical_pure_py_expr(source: &[u8], node: Node<'_>) -> Option<String> {
    let u = unwrap_parens(node);
    match u.kind() {
        "comment" => Some(String::new()),
        "call" | "await" | "yield" | "named_expression" | "ERROR" => None,
        "string" => extract_py_static_string(source, u).map(|unquoted| format!("STR:{unquoted:?}")),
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
                let part = canonical_pure_py_expr(source, child)?;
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

fn extract_py_static_string(source: &[u8], node: Node<'_>) -> Option<String> {
    let u = unwrap_parens(node);
    if u.kind() != "string" {
        return None;
    }
    let mut cursor = u.walk();
    if u.named_children(&mut cursor)
        .any(|c| c.kind() == "interpolation")
    {
        return None;
    }
    let raw = node_text(source, u);
    let trimmed =
        raw.trim_start_matches(|c: char| matches!(c.to_ascii_lowercase(), 'r' | 'u' | 'b' | 'f'));
    for delim in ["\"\"\"", "'''", "\"", "'"] {
        if trimmed.len() >= delim.len() * 2
            && trimmed.starts_with(delim)
            && trimmed.ends_with(delim)
        {
            return Some(trimmed[delim.len()..trimmed.len() - delim.len()].to_string());
        }
    }
    None
}

fn derive_py_subject_stem(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?.to_ascii_lowercase();
    if name == "conftest.py" {
        return None;
    }
    let no_ext = name.strip_suffix(".py").unwrap_or(&name);
    let stem = no_ext
        .strip_prefix("test_")
        .or_else(|| no_ext.strip_suffix("_test"))
        .unwrap_or(no_ext);
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_string())
    }
}

fn is_self_mock_dotted_target(target: &str, subject_stem: &str) -> bool {
    let segments: Vec<&str> = target.split('.').filter(|s| !s.is_empty()).collect();
    if segments.len() < 2 {
        return false;
    }

    // Match `subject_stem` ONLY against the immediate module segment (`pkg.billing.fn` -> `billing`)
    // or the module directly preceding a PascalCase class (`pkg.billing.BillingService.charge`),
    // never against an ancestor root package (e.g. `app` in `app.mailer.deliver` for `test_app.py`).
    let direct_mod_idx = segments.len() - 2;
    let match_idx = if segments[direct_mod_idx].eq_ignore_ascii_case(subject_stem) {
        Some(direct_mod_idx)
    } else if segments.len() >= 3
        && segments[direct_mod_idx]
            .chars()
            .next()
            .is_some_and(char::is_uppercase)
        && segments[segments.len() - 3].eq_ignore_ascii_case(subject_stem)
    {
        Some(segments.len() - 3)
    } else {
        None
    };

    let Some(match_idx) = match_idx else {
        return false;
    };

    // Any external IO dependency imported inside the subject module (e.g. `billing.requests.post`,
    // `pkg.billing.send_email`, `billing.db.save`) is a legitimate mock boundary.
    let trailing = &segments[match_idx + 1..];
    !trailing.iter().any(|seg| is_external_io_symbol(seg))
}

fn is_external_io_symbol(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    if lower.starts_with("send_") || lower.starts_with("fetch_") || lower.starts_with("http") {
        return true;
    }
    if matches!(
        lower.as_str(),
        "requests"
            | "httpx"
            | "urllib"
            | "aiohttp"
            | "client"
            | "db"
            | "session"
            | "redis"
            | "stripe"
            | "time"
            | "datetime"
            | "os"
            | "subprocess"
            | "open"
            | "http"
            | "https"
            | "socket"
            | "smtp"
            | "boto3"
            | "s3"
    ) {
        return true;
    }

    // Check snake_case and CamelCase word tokens so e.g. `StripeClient`, `db_session`,
    // `http_client`, `redis_pool` match without falsely matching `cost` (for `os`) or
    // `feedback` (for `db`).
    let words = split_ident_words(segment);
    words.iter().any(|w| {
        matches!(
            w.as_str(),
            "requests"
                | "httpx"
                | "urllib"
                | "aiohttp"
                | "client"
                | "db"
                | "database"
                | "session"
                | "redis"
                | "stripe"
                | "time"
                | "datetime"
                | "os"
                | "subprocess"
                | "http"
                | "https"
                | "socket"
                | "smtp"
                | "boto"
                | "boto3"
        )
    })
}

fn block_is_only_pass_or_ellipsis(block: Node<'_>) -> bool {
    let mut cursor = block.walk();
    let stmts: Vec<Node<'_>> = block
        .named_children(&mut cursor)
        .filter(|c| c.kind() != "comment")
        .collect();
    if stmts.is_empty() {
        return false;
    }
    stmts.iter().all(|stmt| {
        if stmt.kind() == "pass_statement" {
            return true;
        }
        if stmt.kind() == "expression_statement" {
            let first = nth_non_comment_named_child(*stmt, 0);
            let second = nth_non_comment_named_child(*stmt, 1);
            return second.is_none() && first.is_some_and(|c| c.kind() == "ellipsis");
        }
        false
    })
}

fn is_broad_py_exception(source: &[u8], node: Node<'_>) -> bool {
    let u = unwrap_parens(node);
    let compact: String = node_text(source, u)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    matches!(
        compact.as_str(),
        "Exception" | "BaseException" | "builtins.Exception" | "builtins.BaseException"
    )
}

fn collect_pydantic_class_names(source: &[u8], root: Node<'_>) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        let cls = if child.kind() == "decorated_definition" {
            child
                .child_by_field_name("definition")
                .filter(|d| d.kind() == "class_definition")
        } else if child.kind() == "class_definition" {
            Some(child)
        } else {
            None
        };
        let Some(cls) = cls else {
            continue;
        };
        let Some(name_node) = cls.child_by_field_name("name") else {
            continue;
        };
        let Some(supers) = cls.child_by_field_name("superclasses") else {
            continue;
        };
        let mut s_cur = supers.walk();
        let inherits_pydantic = supers.named_children(&mut s_cur).any(|base| {
            let leaf = extract_attr_leaf(source, base);
            leaf == "BaseModel"
                || leaf.ends_with("BaseModel")
                || leaf.ends_with("Schema")
                || leaf == "SQLModel"
        });
        if inherits_pydantic {
            out.insert(node_text(source, name_node).to_string());
        }
    }
    out
}

fn extract_mutating_http_method(source: &[u8], node: Node<'_>) -> Option<String> {
    let mut stack = vec![node];
    while let Some(cur) = stack.pop() {
        if cur.kind() == "comment" {
            continue;
        }
        if cur.kind() == "string"
            && let Some(val) = extract_py_static_string(source, cur)
        {
            let upper = val.trim().to_ascii_uppercase();
            if matches!(upper.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") {
                return Some(upper);
            }
        }
        let mut cursor = cur.walk();
        for child in cur.children(&mut cursor) {
            if child.kind() != "comment" {
                stack.push(child);
            }
        }
    }
    None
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

fn decorator_has_auth_signal(source: &[u8], dec: Node<'_>) -> bool {
    let mut stack = vec![dec];
    while let Some(node) = stack.pop() {
        if node.kind() == "comment" {
            continue;
        }
        if node.kind() == "identifier" {
            let words = split_ident_words(node_text(source, node));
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
                        | "permission"
                        | "permissions"
                        | "jwt"
                ) {
                    return true;
                }
                if w == "login" && words.get(idx + 1).map(String::as_str) == Some("required") {
                    return true;
                }
            }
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

fn subtree_has_depends_call(source: &[u8], root: Node<'_>) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "comment" {
            continue;
        }
        if node.kind() == "call"
            && let Some(func) = node.child_by_field_name("function")
            && extract_attr_leaf(source, func) == "Depends"
        {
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

fn subtree_has_py_route_body_signal(source: &[u8], body: Node<'_>) -> bool {
    let mut stack = vec![body];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if kind == "comment" || is_docstring_stmt(node) {
            continue;
        }
        match kind {
            "integer" => {
                if matches!(
                    node_text(source, node).trim(),
                    "400" | "401" | "403" | "422"
                ) && is_py_http_status_context(source, node)
                {
                    return true;
                }
            }
            "identifier" => {
                if text_has_py_route_body_signal(node_text(source, node)) {
                    return true;
                }
            }
            "string" => {
                if let Some(unquoted) = extract_py_static_string(source, node)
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

fn is_py_http_status_context(source: &[u8], int_node: Node<'_>) -> bool {
    let mut cur = int_node;
    while let Some(parent) = cur.parent() {
        match parent.kind() {
            "parenthesized_expression" => cur = parent,
            "keyword_argument" => {
                return parent.child_by_field_name("name").is_some_and(|n| {
                    matches!(node_text(source, n), "status_code" | "status" | "code")
                });
            }
            "argument_list" => {
                return parent.parent().is_some_and(|call| {
                    call.kind() == "call"
                        && call.child_by_field_name("function").is_some_and(|f| {
                            let ft = node_text(source, f).to_ascii_lowercase();
                            ft.contains("abort")
                                || ft.contains("httpexception")
                                || ft.contains("response")
                                || ft.contains("status")
                        })
                });
            }
            _ => return false,
        }
    }
    false
}

fn text_has_py_route_body_signal(text: &str) -> bool {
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
                | "token"
                | "tokens"
                | "jwt"
                | "verify"
                | "verified"
                | "verification"
                | "validate"
                | "validated"
                | "validation"
                | "validator"
                | "permission"
                | "permissions"
                | "abort"
                | "400"
                | "401"
                | "403"
                | "422"
        ) {
            return true;
        }
        if w == "current" && words.get(idx + 1).map(String::as_str) == Some("user") {
            return true;
        }
        if w == "http" && words.get(idx + 1).map(String::as_str) == Some("exception") {
            return true;
        }
        if w == "parse" && words.get(idx + 1).map(String::as_str) == Some("obj") {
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

fn is_py_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_py_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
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
