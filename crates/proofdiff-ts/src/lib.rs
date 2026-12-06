//! TypeScript / TSX / JavaScript / JSX Tree-sitter adapter for ProofDiff.
//!
//! Implements sound diff-scoped AST traversal and the frozen v0.1 high-signal
//! mutator catalog with explicit anti-equivalent and anti-false-positive guards.

pub mod runner;
pub mod smells;

pub use runner::{JestRunner, VitestRunner};

use proofdiff_core::{
    AdapterGenerationResult, CoreError, FileMutationContext, FileSmellContext, FilteredSkip,
    Language, LanguageAdapter, MutantCandidate, MutatorId, SmellFinding, diff::intersecting_hunk,
};
use tree_sitter::{Node, Parser};

/// Tree-sitter adapter covering `.ts`, `.tsx`, `.mts`, `.cts`, `.js`, `.jsx`, `.mjs`, `.cjs`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TypeScriptAdapter;

impl LanguageAdapter for TypeScriptAdapter {
    fn name(&self) -> &'static str {
        "typescript-javascript"
    }

    fn supports(&self, language: Language) -> bool {
        matches!(
            language,
            Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx
        )
    }

    fn generate_mutants(
        &self,
        ctx: &FileMutationContext<'_>,
    ) -> Result<AdapterGenerationResult, CoreError> {
        let mut parser = Parser::new();
        let ts_lang = match ctx.language {
            Language::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Language::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Language::JavaScript | Language::Jsx => tree_sitter_javascript::LANGUAGE.into(),
            _ => return Err(CoreError::UnsupportedLanguage(ctx.path.to_path_buf())),
        };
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

        let mut walker = TsWalker {
            ctx,
            result: AdapterGenerationResult::default(),
        };
        let state = WalkState::default();
        walker.visit(tree.root_node(), state);
        Ok(walker.result)
    }

    fn scan_smells(&self, ctx: &FileSmellContext<'_>) -> Result<Vec<SmellFinding>, CoreError> {
        smells::scan_ts_smells(ctx)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct WalkState {
    enclosing_return: Option<(usize, usize)>,
    in_try_body: bool,
    in_security_context: bool,
    in_void_or_constructor: bool,
    in_error_or_throw: bool,
    in_for_condition: bool,
    in_for_increment: bool,
    in_top_level_const: bool,
}

struct TsWalker<'a> {
    ctx: &'a FileMutationContext<'a>,
    result: AdapterGenerationResult,
}

impl<'a> TsWalker<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        std::str::from_utf8(&self.ctx.source[node.start_byte()..node.end_byte()]).unwrap_or("")
    }

    fn record_skip(&mut self, node: Node<'_>, rule: &str) {
        let (line, _) = self
            .ctx
            .line_index
            .offset_to_line_col(self.ctx.source, node.start_byte());
        let raw = self.text(node).trim();
        let snippet = truncate_snippet(raw, 80);
        self.result.filtered_skips.push(FilteredSkip {
            file: self.ctx.path.to_path_buf(),
            line,
            rule: rule.to_string(),
            snippet,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn push_candidate(
        &mut self,
        hunk_id: usize,
        mutator: MutatorId,
        guard_bonus: u16,
        edit_start: usize,
        edit_end: usize,
        replacement: String,
        rationale: String,
        enclosing_return: Option<(usize, usize)>,
    ) {
        let original = String::from_utf8_lossy(&self.ctx.source[edit_start..edit_end]).into_owned();
        if original == replacement {
            return;
        }
        let (line, column) = self
            .ctx
            .line_index
            .offset_to_line_col(self.ctx.source, edit_start);
        let (end_line, _) = self
            .ctx
            .line_index
            .offset_to_line_col(self.ctx.source, edit_end.saturating_sub(1).max(edit_start));

        self.result.candidates.push(MutantCandidate {
            file: self.ctx.path.to_path_buf(),
            language: self.ctx.language,
            hunk_id,
            mutator,
            tier: mutator.default_tier(),
            guard_bonus,
            edit_start,
            edit_end,
            line,
            column,
            end_line,
            original,
            replacement,
            rationale,
            enclosing_return,
        });
    }

    fn visit(&mut self, node: Node<'_>, state: WalkState) {
        // Sound O(diff_size) pruning: skip any subtree outside changed diff spans.
        if intersecting_hunk(self.ctx.changed_spans, node.start_byte(), node.end_byte()).is_none() {
            return;
        }

        let kind = node.kind();

        // Hard-skip non-runtime / non-logic AST subtrees.
        if is_hard_skip_kind(kind) {
            return;
        }

        // Skip type-only RHS of `as_expression` / `satisfies_expression`, visiting only value expr.
        if matches!(kind, "as_expression" | "satisfies_expression") {
            if let Some(expr) = nth_non_comment_named_child(node, 0) {
                self.visit(expr, state);
            }
            return;
        }

        // Skip logging/telemetry call arguments (`console.*`, `logger.*`).
        if kind == "call_expression" && self.is_logging_call(node) {
            self.record_skip(node, "logging_call");
            return;
        }

        // Skip JSX presentational attributes (`className`, `style`, `data-*`, `aria-*`).
        if kind == "jsx_attribute" && self.is_non_logic_jsx_attr(node) {
            return;
        }

        // Update contextual state before descending.
        let mut next_state = state;
        match kind {
            "function_declaration"
            | "function_expression"
            | "generator_function_declaration"
            | "generator_function"
            | "arrow_function"
            | "method_definition" => {
                next_state.enclosing_return = None;
                next_state.in_try_body = false;
                next_state.in_for_condition = false;
                next_state.in_for_increment = false;
                next_state.in_top_level_const = false;
                next_state.in_void_or_constructor = self.is_void_or_constructor_fn(node);
                if self.function_has_security_name(node) {
                    next_state.in_security_context = true;
                }
            }
            "return_statement" => {
                next_state.enclosing_return = Some((node.start_byte(), node.end_byte()));
                self.handle_return_statement(node, next_state);
            }
            "throw_statement" => {
                next_state.in_error_or_throw = true;
            }
            "new_expression" if self.is_error_constructor(node) => {
                next_state.in_error_or_throw = true;
            }
            "lexical_declaration" if self.is_top_level_const_decl(node) => {
                next_state.in_top_level_const = true;
            }
            "try_statement" => {
                // Only `body` is inside `try`; `handler` (catch) and `finalizer` (finally) are not.
                if let Some(body) = node.child_by_field_name("body") {
                    let mut try_state = next_state;
                    try_state.in_try_body = true;
                    self.visit(body, try_state);
                }
                if let Some(handler) = node.child_by_field_name("handler") {
                    self.visit(handler, next_state);
                }
                if let Some(finalizer) = node.child_by_field_name("finalizer") {
                    self.visit(finalizer, next_state);
                }
                return;
            }
            "for_statement" => {
                if let Some(init) = node.child_by_field_name("initializer") {
                    self.visit(init, next_state);
                }
                if let Some(cond) = node.child_by_field_name("condition") {
                    let mut cond_state = next_state;
                    cond_state.in_for_condition = true;
                    self.visit(cond, cond_state);
                }
                if let Some(inc) = node.child_by_field_name("increment") {
                    let mut inc_state = next_state;
                    inc_state.in_for_increment = true;
                    self.visit(inc, inc_state);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.visit(body, next_state);
                }
                return;
            }
            "if_statement" => {
                self.handle_if_statement(node, next_state);
            }
            "ternary_expression" => {
                self.handle_ternary_expression(node, next_state);
            }
            "binary_expression" => {
                self.handle_binary_expression(node, next_state);
            }
            "unary_expression" => {
                self.handle_unary_expression(node, next_state);
            }
            "await_expression" => {
                self.handle_await_expression(node, next_state);
            }
            "member_expression" | "subscript_expression" | "call_expression" => {
                self.handle_optional_chain(node, next_state);
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.visit(child, next_state);
        }
    }

    fn handle_if_statement(&mut self, node: Node<'_>, state: WalkState) {
        let Some(raw_cond) = node.child_by_field_name("condition") else {
            return;
        };
        let cond = unwrap_parens(raw_cond);
        let Some(hunk_id) =
            intersecting_hunk(self.ctx.changed_spans, cond.start_byte(), cond.end_byte())
        else {
            return;
        };

        if matches!(cond.kind(), "true" | "false") {
            self.record_skip(cond, "literal_boolean_condition");
            return;
        }
        if self.is_env_feature_guard(cond) {
            self.record_skip(cond, "env_feature_guard");
            return;
        }
        if node.child_by_field_name("alternative").is_none()
            && node
                .child_by_field_name("consequence")
                .is_some_and(|b| self.is_log_only_block(b))
        {
            self.record_skip(node, "log_only_branch");
            return;
        }

        let mut bonus = 0u16;
        if node
            .child_by_field_name("consequence")
            .is_some_and(block_has_early_exit)
        {
            bonus += 100;
        }
        if state.in_security_context || has_security_keyword(self.text(cond)) {
            bonus += 50;
        }

        self.push_candidate(
            hunk_id,
            MutatorId::CfTrue,
            bonus,
            cond.start_byte(),
            cond.end_byte(),
            "true".to_string(),
            "Force branch condition to always true".to_string(),
            state.enclosing_return,
        );
        self.push_candidate(
            hunk_id,
            MutatorId::CfFalse,
            bonus,
            cond.start_byte(),
            cond.end_byte(),
            "false".to_string(),
            "Force branch condition to always false".to_string(),
            state.enclosing_return,
        );
    }

    fn handle_ternary_expression(&mut self, node: Node<'_>, state: WalkState) {
        let Some(raw_cond) = node.child_by_field_name("condition") else {
            return;
        };
        let cond = unwrap_parens(raw_cond);
        let Some(hunk_id) =
            intersecting_hunk(self.ctx.changed_spans, cond.start_byte(), cond.end_byte())
        else {
            return;
        };

        if matches!(cond.kind(), "true" | "false") {
            self.record_skip(cond, "literal_boolean_condition");
            return;
        }
        if self.is_env_feature_guard(cond) {
            self.record_skip(cond, "env_feature_guard");
            return;
        }

        let bonus = if state.in_security_context || has_security_keyword(self.text(cond)) {
            50
        } else {
            0
        };

        self.push_candidate(
            hunk_id,
            MutatorId::CfTrue,
            bonus,
            cond.start_byte(),
            cond.end_byte(),
            "true".to_string(),
            "Force ternary condition to always true".to_string(),
            state.enclosing_return,
        );
        self.push_candidate(
            hunk_id,
            MutatorId::CfFalse,
            bonus,
            cond.start_byte(),
            cond.end_byte(),
            "false".to_string(),
            "Force ternary condition to always false".to_string(),
            state.enclosing_return,
        );
    }

    fn handle_binary_expression(&mut self, node: Node<'_>, state: WalkState) {
        let Some(op_node) = node.child_by_field_name("operator") else {
            return;
        };
        let Some(left) = node.child_by_field_name("left") else {
            return;
        };
        let Some(right) = node.child_by_field_name("right") else {
            return;
        };
        let op = self.text(op_node);
        let sec_bonus = if state.in_security_context || has_security_keyword(self.text(node)) {
            50
        } else {
            0
        };

        // Logical operators have the multi-line clause-joining anchor rule.
        if matches!(op, "&&" | "||") {
            let hunk_id = self.logical_anchor_hunk(op_node, left, right, op);
            if let Some(hunk_id) = hunk_id {
                let repl = if op == "&&" { "||" } else { "&&" };
                self.push_candidate(
                    hunk_id,
                    MutatorId::LogicFlip,
                    sec_bonus,
                    op_node.start_byte(),
                    op_node.end_byte(),
                    repl.to_string(),
                    format!("Flip logical connector `{op}` -> `{repl}`"),
                    state.enclosing_return,
                );
            }
            return;
        }

        // All other binary operators are strictly operator-token anchored.
        let Some(hunk_id) = intersecting_hunk(
            self.ctx.changed_spans,
            op_node.start_byte(),
            op_node.end_byte(),
        ) else {
            return;
        };

        match op {
            "===" | "!==" | "==" | "!=" => {
                if self.is_env_feature_guard(node) {
                    self.record_skip(node, "env_feature_guard");
                    return;
                }
                let repl = match op {
                    "===" => "!==",
                    "!==" => "===",
                    "==" => "!=",
                    "!=" => "==",
                    _ => unreachable!(),
                };
                self.push_candidate(
                    hunk_id,
                    MutatorId::EqFlip,
                    sec_bonus,
                    op_node.start_byte(),
                    op_node.end_byte(),
                    repl.to_string(),
                    format!("Invert equality operator `{op}` -> `{repl}`"),
                    state.enclosing_return,
                );
            }
            "<" | "<=" | ">" | ">=" => {
                if self.is_clamp_equivalent(node, left, right) {
                    self.record_skip(node, "clamp_equivalent");
                    return;
                }
                if self.is_unsigned_length_tautology(op, left, right) {
                    self.record_skip(node, "unsigned_length_tautology");
                    return;
                }
                if state.in_for_condition && op == "<" && self.is_canonical_for_bound(left, right) {
                    self.record_skip(node, "canonical_for_loop");
                    return;
                }
                let repl = match op {
                    "<" => "<=",
                    "<=" => "<",
                    ">" => ">=",
                    ">=" => ">",
                    _ => unreachable!(),
                };
                self.push_candidate(
                    hunk_id,
                    MutatorId::Boundary,
                    sec_bonus,
                    op_node.start_byte(),
                    op_node.end_byte(),
                    repl.to_string(),
                    format!("Shift relational boundary `{op}` -> `{repl}`"),
                    state.enclosing_return,
                );
            }
            "??" => {
                let u_left = unwrap_parens(left);
                let u_right = unwrap_parens(right);
                if is_always_truthy_literal(u_left) || is_falsy_literal(u_right, self.text(u_right))
                {
                    self.record_skip(node, "nullish_equivalent");
                    return;
                }
                self.push_candidate(
                    hunk_id,
                    MutatorId::NullishOr,
                    0,
                    op_node.start_byte(),
                    op_node.end_byte(),
                    "||".to_string(),
                    "Replace nullish coalescing `??` with falsy `||`".to_string(),
                    state.enclosing_return,
                );
            }
            "+" | "-" | "*" | "/" => {
                if state.in_for_increment {
                    self.record_skip(node, "for_loop_increment");
                    return;
                }
                if state.in_top_level_const
                    && is_const_numeric_expr(left)
                    && is_const_numeric_expr(right)
                {
                    self.record_skip(node, "top_level_constant_folding");
                    return;
                }
                if op == "+"
                    && (state.in_error_or_throw
                        || self.looks_like_string_expr(left)
                        || self.looks_like_string_expr(right))
                {
                    self.record_skip(node, "string_concatenation");
                    return;
                }
                if (op == "+" && (self.is_zero(left) || self.is_zero(right)))
                    || (op == "-" && self.is_zero(right))
                {
                    self.record_skip(node, "additive_identity_zero");
                    return;
                }
                if (op == "*"
                    && (self.is_mul_identity_or_zero(left) || self.is_mul_identity_or_zero(right)))
                    || (op == "/" && (self.is_zero(left) || self.is_mul_identity_or_zero(right)))
                {
                    self.record_skip(node, "multiplicative_identity");
                    return;
                }
                let raw_repl = match op {
                    "+" => "-",
                    "-" => "+",
                    "*" => "/",
                    "/" => "*",
                    _ => unreachable!(),
                };
                let repl = safe_splice_replacement(
                    self.ctx.source,
                    op_node.start_byte(),
                    op_node.end_byte(),
                    raw_repl,
                );
                self.push_candidate(
                    hunk_id,
                    MutatorId::ArithFlip,
                    0,
                    op_node.start_byte(),
                    op_node.end_byte(),
                    repl,
                    format!("Invert arithmetic operator `{op}` -> `{raw_repl}`"),
                    state.enclosing_return,
                );
            }
            _ => {}
        }
    }

    fn handle_unary_expression(&mut self, node: Node<'_>, state: WalkState) {
        let Some(op_node) = node.child_by_field_name("operator") else {
            return;
        };
        if self.text(op_node) != "!" {
            return;
        }
        let Some(arg) = node.child_by_field_name("argument") else {
            return;
        };
        let Some(hunk_id) = intersecting_hunk(
            self.ctx.changed_spans,
            op_node.start_byte(),
            op_node.end_byte(),
        ) else {
            return;
        };

        // Treat `!!x` as a single unit (only mutate the outer `!` -> `!x`).
        if let Some(parent) = node.parent()
            && parent.kind() == "unary_expression"
            && parent
                .child_by_field_name("operator")
                .is_some_and(|p_op| self.text(p_op) == "!")
        {
            return;
        }

        // Skip if directly wrapping an `if`/`ternary` condition (subsumed by CF_TRUE/CF_FALSE).
        if is_direct_branch_condition(node) {
            return;
        }

        let sec_bonus = if state.in_security_context || has_security_keyword(self.text(node)) {
            50
        } else {
            0
        };

        let repl = safe_splice_replacement(
            self.ctx.source,
            node.start_byte(),
            node.end_byte(),
            self.text(arg),
        );
        self.push_candidate(
            hunk_id,
            MutatorId::NegRemove,
            sec_bonus,
            node.start_byte(),
            node.end_byte(),
            repl,
            "Remove logical negation `!`".to_string(),
            state.enclosing_return,
        );
    }

    fn handle_await_expression(&mut self, node: Node<'_>, state: WalkState) {
        let Some(arg) = nth_non_comment_named_child(node, 0) else {
            return;
        };
        let await_end = arg.start_byte().max(node.start_byte());
        let Some(hunk_id) = intersecting_hunk(self.ctx.changed_spans, node.start_byte(), await_end)
        else {
            return;
        };

        // Critical TS/JS anti-equivalent guard: `return await expr`, `return (await expr)`, and
        // concise `async () => await expr` outside `try` auto-unwrap Promises equivalently.
        if !state.in_try_body && is_direct_return_or_concise_arrow_body(node) {
            self.record_skip(node, "return_await_outside_try");
            return;
        }

        let repl = safe_splice_replacement(
            self.ctx.source,
            node.start_byte(),
            node.end_byte(),
            self.text(arg),
        );
        self.push_candidate(
            hunk_id,
            MutatorId::AwaitDrop,
            0,
            node.start_byte(),
            node.end_byte(),
            repl,
            "Remove `await` from asynchronous expression".to_string(),
            state.enclosing_return,
        );
    }

    fn handle_optional_chain(&mut self, node: Node<'_>, state: WalkState) {
        let mut cursor = node.walk();
        let opt_node = node
            .children(&mut cursor)
            .find(|c| c.kind() == "optional_chain");
        let Some(opt) = opt_node else {
            return;
        };
        let Some(hunk_id) =
            intersecting_hunk(self.ctx.changed_spans, opt.start_byte(), opt.end_byte())
        else {
            return;
        };

        // Mutate only the FIRST `?.` in a contiguous chain (`a?.b?.c` -> `a.b?.c`).
        let lhs = node
            .child_by_field_name("object")
            .or_else(|| node.child_by_field_name("function"));
        if lhs.is_some_and(contains_optional_chain_left) {
            self.record_skip(opt, "chained_optional_access");
            return;
        }

        // Guard JS syntax error: `42?.toFixed(2)` -> `42.toFixed(2)` parses `42.` as a float!
        if node.kind() == "member_expression"
            && lhs.is_some_and(|obj| self.is_plain_decimal_integer(obj))
        {
            self.record_skip(opt, "integer_literal_member_syntax");
            return;
        }

        let replacement = match node.kind() {
            "member_expression" => ".".to_string(),
            "subscript_expression" | "call_expression" => String::new(),
            _ => return,
        };

        self.push_candidate(
            hunk_id,
            MutatorId::OptChain,
            0,
            opt.start_byte(),
            opt.end_byte(),
            replacement,
            "Remove optional chaining `?.` null-safety guard".to_string(),
            state.enclosing_return,
        );
    }

    fn handle_return_statement(&mut self, node: Node<'_>, state: WalkState) {
        let Some(hunk_id) =
            intersecting_hunk(self.ctx.changed_spans, node.start_byte(), node.end_byte())
        else {
            return;
        };
        let Some(raw_expr) = nth_non_comment_named_child(node, 0) else {
            return;
        };
        let expr = unwrap_parens(raw_expr);

        match expr.kind() {
            "true" => {
                self.push_candidate(
                    hunk_id,
                    MutatorId::RetBool,
                    if state.in_security_context { 50 } else { 0 },
                    expr.start_byte(),
                    expr.end_byte(),
                    "false".to_string(),
                    "Flip boolean return `true` -> `false`".to_string(),
                    state.enclosing_return,
                );
            }
            "false" => {
                self.push_candidate(
                    hunk_id,
                    MutatorId::RetBool,
                    if state.in_security_context { 50 } else { 0 },
                    expr.start_byte(),
                    expr.end_byte(),
                    "true".to_string(),
                    "Flip boolean return `false` -> `true`".to_string(),
                    state.enclosing_return,
                );
            }
            "null" | "undefined" => {}
            _ => {
                if state.in_void_or_constructor {
                    return;
                }
                self.push_candidate(
                    hunk_id,
                    MutatorId::RetNull,
                    0,
                    expr.start_byte(),
                    expr.end_byte(),
                    "null".to_string(),
                    "Replace returned value with `null`".to_string(),
                    state.enclosing_return,
                );
            }
        }
    }

    fn logical_anchor_hunk(
        &self,
        op_node: Node<'_>,
        left: Node<'_>,
        right: Node<'_>,
        op: &str,
    ) -> Option<usize> {
        if let Some(h) = intersecting_hunk(
            self.ctx.changed_spans,
            op_node.start_byte(),
            op_node.end_byte(),
        ) {
            return Some(h);
        }
        // Also qualify when a direct non-same-operator operand was edited/added (multi-line clause).
        for child in [left, right] {
            let unwrapped = unwrap_parens(child);
            let same_op = unwrapped.kind() == "binary_expression"
                && unwrapped
                    .child_by_field_name("operator")
                    .is_some_and(|c_op| self.text(c_op) == op);
            if !same_op
                && let Some(h) = intersecting_hunk(
                    self.ctx.changed_spans,
                    unwrapped.start_byte(),
                    unwrapped.end_byte(),
                )
            {
                return Some(h);
            }
        }
        None
    }

    fn is_logging_call(&self, node: Node<'_>) -> bool {
        let Some(func) = node.child_by_field_name("function") else {
            return false;
        };
        let txt = self.text(func).trim();
        if txt.starts_with("console.") {
            return true;
        }
        if let Some((obj, method)) = txt.rsplit_once('.') {
            let obj_leaf = obj.rsplit('.').next().unwrap_or(obj).to_ascii_lowercase();
            let is_logger = matches!(
                obj_leaf.as_str(),
                "logger" | "log" | "pino" | "winston" | "bunyan"
            );
            let is_log_method = matches!(
                method,
                "log" | "debug" | "info" | "warn" | "error" | "trace" | "fatal"
            );
            return is_logger && is_log_method;
        }
        false
    }

    fn is_non_logic_jsx_attr(&self, node: Node<'_>) -> bool {
        let Some(name_node) = nth_non_comment_named_child(node, 0) else {
            return false;
        };
        let name = self.text(name_node);
        matches!(name, "className" | "class" | "style" | "id" | "testId")
            || name.starts_with("data-")
            || name.starts_with("aria-")
    }

    fn is_env_feature_guard(&self, node: Node<'_>) -> bool {
        let t = self.text(node);
        t.contains("typeof window")
            || t.contains("typeof process")
            || t.contains("typeof document")
            || t.contains("typeof globalThis")
            || t.contains("NODE_ENV")
    }

    fn is_log_only_block(&self, block: Node<'_>) -> bool {
        if block.kind() == "expression_statement" {
            return nth_non_comment_named_child(block, 0)
                .is_some_and(|c| c.kind() == "call_expression" && self.is_logging_call(c));
        }
        if block.kind() != "statement_block" {
            return false;
        }
        let mut cursor = block.walk();
        let stmts: Vec<Node<'_>> = block
            .named_children(&mut cursor)
            .filter(|n| n.kind() != "comment")
            .collect();
        !stmts.is_empty()
            && stmts.iter().all(|s| {
                s.kind() == "expression_statement"
                    && nth_non_comment_named_child(*s, 0)
                        .is_some_and(|c| c.kind() == "call_expression" && self.is_logging_call(c))
            })
    }

    fn is_clamp_equivalent(&self, cmp: Node<'_>, left: Node<'_>, right: Node<'_>) -> bool {
        let mut parent = cmp.parent();
        while let Some(p) = parent {
            if p.kind() == "parenthesized_expression" {
                parent = p.parent();
            } else {
                break;
            }
        }
        let Some(p) = parent else {
            return false;
        };
        let l = self.text(left).trim();
        let r = self.text(right).trim();

        // Form 1: ternary clamp `x < C ? C : x`
        if p.kind() == "ternary_expression" {
            let Some(cons) = p.child_by_field_name("consequence") else {
                return false;
            };
            let Some(alt) = p.child_by_field_name("alternative") else {
                return false;
            };
            let c = self.text(cons).trim();
            let a = self.text(alt).trim();
            return (c == l && a == r) || (c == r && a == l);
        }

        // Form 2: statement-level `if` clamp (`if (x < C) { x = C; }`, `if (x < C) return C; return x;`)
        if p.kind() == "if_statement" {
            if !p
                .child_by_field_name("condition")
                .is_some_and(|c| unwrap_parens(c).id() == cmp.id())
            {
                return false;
            }
            let Some(cons) = p.child_by_field_name("consequence") else {
                return false;
            };
            let Some(stmt) = single_statement_of(cons) else {
                return false;
            };

            // 2a. Assignment clamp without else: `if (x < C) { x = C; }`
            if p.child_by_field_name("alternative").is_none()
                && stmt.kind() == "expression_statement"
                && let Some(assign) = nth_non_comment_named_child(stmt, 0)
                && assign.kind() == "assignment_expression"
                && let (Some(al), Some(ar)) = (
                    assign.child_by_field_name("left"),
                    assign.child_by_field_name("right"),
                )
            {
                let al_t = self.text(al).trim();
                let ar_t = self.text(ar).trim();
                if (al_t == l && ar_t == r) || (al_t == r && ar_t == l) {
                    return true;
                }
            }

            // 2b. Return clamp: `if (x < C) return C; [else] return x;`
            if stmt.kind() == "return_statement"
                && let Some(ret_c) = nth_non_comment_named_child(stmt, 0)
            {
                let rc = self.text(unwrap_parens(ret_c)).trim();
                let alt_ret = if let Some(alt_clause) = p.child_by_field_name("alternative") {
                    nth_non_comment_named_child(alt_clause, 0)
                        .and_then(single_statement_of)
                        .filter(|s| s.kind() == "return_statement")
                        .and_then(|s| nth_non_comment_named_child(s, 0))
                } else {
                    next_non_comment_named_sibling(p)
                        .filter(|s| s.kind() == "return_statement")
                        .and_then(|s| nth_non_comment_named_child(s, 0))
                };
                if let Some(ret_a) = alt_ret {
                    let ra = self.text(unwrap_parens(ret_a)).trim();
                    if (rc == l && ra == r) || (rc == r && ra == l) {
                        return true;
                    }
                }
            }
        }

        false
    }

    fn is_plain_decimal_integer(&self, node: Node<'_>) -> bool {
        let u = unwrap_parens(node);
        if u.kind() != "number" {
            return false;
        }
        let t = self.text(u).trim();
        !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit() || b == b'_')
    }

    fn is_unsigned_length_tautology(&self, op: &str, left: Node<'_>, right: Node<'_>) -> bool {
        let l = self.text(left).trim();
        let r = self.text(right).trim();
        let is_len = |s: &str| s.ends_with(".length") || s.ends_with(".size");
        (is_len(l) && r == "0" && matches!(op, ">=" | "<"))
            || (l == "0" && is_len(r) && matches!(op, "<=" | ">"))
    }

    fn is_canonical_for_bound(&self, left: Node<'_>, right: Node<'_>) -> bool {
        let l = left.kind() == "identifier";
        let r = self.text(right).trim();
        l && (r.ends_with(".length") || r.ends_with(".size"))
    }

    fn looks_like_string_expr(&self, node: Node<'_>) -> bool {
        match node.kind() {
            "string" | "template_string" => true,
            "call_expression" => {
                let t = self.text(node);
                t.starts_with("String(") || t.contains(".join(") || t.contains(".toString(")
            }
            "binary_expression" => {
                node.child_by_field_name("operator")
                    .is_some_and(|op| self.text(op) == "+")
                    && (node
                        .child_by_field_name("left")
                        .is_some_and(|c| self.looks_like_string_expr(c))
                        || node
                            .child_by_field_name("right")
                            .is_some_and(|c| self.looks_like_string_expr(c)))
            }
            _ => false,
        }
    }

    fn is_zero(&self, node: Node<'_>) -> bool {
        let u = unwrap_parens(node);
        matches!(self.text(u).trim(), "0" | "0.0" | "0n")
    }

    fn is_mul_identity_or_zero(&self, node: Node<'_>) -> bool {
        let u = unwrap_parens(node);
        matches!(
            self.text(u).trim(),
            "0" | "0.0" | "0n" | "1" | "1.0" | "1n" | "-1" | "-1.0" | "-1n"
        )
    }

    fn is_error_constructor(&self, node: Node<'_>) -> bool {
        node.child_by_field_name("constructor")
            .is_some_and(|c| self.text(c).ends_with("Error"))
    }

    fn is_top_level_const_decl(&self, node: Node<'_>) -> bool {
        let is_top = node
            .parent()
            .is_some_and(|p| matches!(p.kind(), "program" | "export_statement"));
        if !is_top {
            return false;
        }
        self.text(node).trim_start().starts_with("const ")
    }

    fn is_void_or_constructor_fn(&self, node: Node<'_>) -> bool {
        if node.kind() == "method_definition"
            && node
                .child_by_field_name("name")
                .is_some_and(|n| self.text(n) == "constructor")
        {
            return true;
        }
        if let Some(ret) = node.child_by_field_name("return_type") {
            let t = self.text(ret).replace(' ', "");
            if t == ":void" || t == ":Promise<void>" {
                return true;
            }
        }
        false
    }

    fn function_has_security_name(&self, node: Node<'_>) -> bool {
        if let Some(name) = node.child_by_field_name("name") {
            return has_security_keyword(self.text(name));
        }
        if let Some(parent) = node.parent()
            && parent.kind() == "variable_declarator"
            && let Some(name) = parent.child_by_field_name("name")
        {
            return has_security_keyword(self.text(name));
        }
        false
    }
}

fn is_hard_skip_kind(kind: &str) -> bool {
    matches!(
        kind,
        "comment"
            | "import_statement"
            | "export_clause"
            | "type_annotation"
            | "type_arguments"
            | "type_parameters"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration"
            | "ambient_declaration"
            | "implements_clause"
            | "extends_type_clause"
            | "type_predicate"
            | "jsx_text"
    )
}

fn nth_non_comment_named_child(node: Node<'_>, idx: usize) -> Option<Node<'_>> {
    let mut cursor = node.walk();
    node.named_children(&mut cursor)
        .filter(|c| c.kind() != "comment")
        .nth(idx)
}

fn next_non_comment_named_sibling(node: Node<'_>) -> Option<Node<'_>> {
    let mut sib = node.next_named_sibling();
    while let Some(s) = sib {
        if s.kind() != "comment" {
            return Some(s);
        }
        sib = s.next_named_sibling();
    }
    None
}

fn single_statement_of(node: Node<'_>) -> Option<Node<'_>> {
    if node.kind() != "statement_block" {
        return Some(node);
    }
    let mut cursor = node.walk();
    let mut iter = node
        .named_children(&mut cursor)
        .filter(|c| c.kind() != "comment");
    let first = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    Some(first)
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

fn is_direct_return_or_concise_arrow_body(node: Node<'_>) -> bool {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        if parent.kind() == "parenthesized_expression" {
            cur = parent;
            continue;
        }
        if parent.kind() == "return_statement" {
            return true;
        }
        if parent.kind() == "arrow_function" {
            return parent
                .child_by_field_name("body")
                .is_some_and(|b| b.id() == cur.id());
        }
        break;
    }
    false
}

fn is_js_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn safe_splice_replacement(source: &[u8], start: usize, end: usize, replacement: &str) -> String {
    let bytes = replacement.as_bytes();
    if bytes.is_empty() {
        return String::new();
    }
    let prev = start.checked_sub(1).and_then(|i| source.get(i).copied());
    let next = source.get(end).copied();
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];

    let need_leading = prev.is_some_and(|p| {
        (is_js_ident_byte(p) && is_js_ident_byte(first))
            || (p == b'+' && first == b'+')
            || (p == b'-' && first == b'-')
            || (p == b'/' && matches!(first, b'/' | b'*'))
    });
    let need_trailing = next.is_some_and(|n| {
        (is_js_ident_byte(last) && is_js_ident_byte(n))
            || (last == b'+' && n == b'+')
            || (last == b'-' && n == b'-')
            || (last == b'/' && matches!(n, b'/' | b'*'))
    });

    match (need_leading, need_trailing) {
        (false, false) => replacement.to_string(),
        (true, false) => format!(" {replacement}"),
        (false, true) => format!("{replacement} "),
        (true, true) => format!(" {replacement} "),
    }
}

fn is_direct_branch_condition(node: Node<'_>) -> bool {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        if parent.kind() == "parenthesized_expression" {
            cur = parent;
            continue;
        }
        if matches!(parent.kind(), "if_statement" | "ternary_expression") {
            return parent
                .child_by_field_name("condition")
                .is_some_and(|c| c.id() == cur.id());
        }
        break;
    }
    false
}

fn block_has_early_exit(node: Node<'_>) -> bool {
    if matches!(node.kind(), "return_statement" | "throw_statement") {
        return true;
    }
    if node.kind() == "statement_block" {
        let mut cursor = node.walk();
        return node
            .named_children(&mut cursor)
            .any(|c| matches!(c.kind(), "return_statement" | "throw_statement"));
    }
    false
}

fn contains_optional_chain_left(node: Node<'_>) -> bool {
    let mut cursor = node.walk();
    if node
        .children(&mut cursor)
        .any(|c| c.kind() == "optional_chain")
    {
        return true;
    }
    if matches!(
        node.kind(),
        "member_expression" | "subscript_expression" | "call_expression"
    ) {
        let inner = node
            .child_by_field_name("object")
            .or_else(|| node.child_by_field_name("function"));
        return inner.is_some_and(contains_optional_chain_left);
    }
    false
}

fn is_always_truthy_literal(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "object" | "array" | "new_expression" | "arrow_function" | "function_expression"
    )
}

fn is_falsy_literal(node: Node<'_>, text: &str) -> bool {
    matches!(node.kind(), "false" | "null" | "undefined")
        || matches!(text.trim(), "0" | "0n" | "\"\"" | "''" | "``")
}

fn is_const_numeric_expr(node: Node<'_>) -> bool {
    let u = unwrap_parens(node);
    match u.kind() {
        "number" => true,
        "unary_expression" => u
            .child_by_field_name("argument")
            .is_some_and(is_const_numeric_expr),
        "binary_expression" => {
            u.child_by_field_name("left")
                .is_some_and(is_const_numeric_expr)
                && u.child_by_field_name("right")
                    .is_some_and(is_const_numeric_expr)
        }
        _ => false,
    }
}

fn has_security_keyword(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "auth", "token", "admin", "role", "perm", "valid", "verify", "secret", "csrf", "sign",
        "owner", "tenant", "quota", "rate", "limit", "allow", "deny", "guard", "session",
    ];
    KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn truncate_snippet(s: &str, max_chars: usize) -> String {
    let single_line = s.replace('\n', " ");
    let mut chars = single_line.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proofdiff_core::{
        ChangedByteSpan, LineIndex, LineSpan, PriorityTier, SelectionConfig, select_mutants,
    };
    use std::path::Path;

    fn run_ts(src: &str, changed_lines: &[(usize, usize)]) -> AdapterGenerationResult {
        let bytes = src.as_bytes();
        let line_index = LineIndex::new(bytes);
        let spans: Vec<ChangedByteSpan> = changed_lines
            .iter()
            .enumerate()
            .filter_map(|(i, &(s, e))| {
                let (start, end) = line_index.line_span_to_bytes(LineSpan::new(s, e)?)?;
                Some(ChangedByteSpan {
                    hunk_id: i,
                    start,
                    end,
                })
            })
            .collect();
        let ctx = FileMutationContext {
            path: Path::new("src/service.ts"),
            language: Language::TypeScript,
            source: bytes,
            line_index: &line_index,
            changed_spans: &spans,
        };
        TypeScriptAdapter.generate_mutants(&ctx).unwrap()
    }

    #[test]
    fn generates_surgical_diff_scoped_mutants_and_skips_untouched_lines() {
        let src = r#"export function untouched(a: number): boolean {
  return a > 10 && a < 20;
}

export function authorize(user: { role: string; active: boolean; score: number }): boolean {
  if (user.role !== "admin") {
    return false;
  }
  return user.active && user.score >= 100;
}
"#;
        // Only lines 6..9 changed (inside authorize).
        let res = run_ts(src, &[(6, 9)]);
        assert!(
            res.candidates.iter().all(|c| c.line >= 6 && c.line <= 9),
            "must never emit mutants on untouched lines 1..5"
        );
        let ids: Vec<MutatorId> = res.candidates.iter().map(|c| c.mutator).collect();
        assert!(ids.contains(&MutatorId::CfTrue));
        assert!(ids.contains(&MutatorId::CfFalse));
        assert!(ids.contains(&MutatorId::EqFlip));
        assert!(ids.contains(&MutatorId::RetBool));
        assert!(ids.contains(&MutatorId::LogicFlip));
        assert!(ids.contains(&MutatorId::Boundary));

        // Guard clause `if (user.role !== "admin") { return false; }` must get early-exit + security bonus!
        let cf_true = res
            .candidates
            .iter()
            .find(|c| c.mutator == MutatorId::CfTrue)
            .unwrap();
        assert_eq!(cf_true.tier, PriorityTier::P0);
        assert_eq!(cf_true.guard_bonus, 150);
    }

    #[test]
    fn filters_equivalent_and_false_positive_mutants_cleanly() {
        let src = r#"const TIMEOUT_MS = 60 * 1000;
export async function processItems(items: string[], raw: number, obj?: { a?: { b: number } }) {
  const clamped = raw < 0 ? 0 : raw;
  for (let i = 0; i < items.length; i = i + 1) {
    console.log(items.length >= 0 ? "ok" : "bad");
  }
  const msg = "count=" + items.length;
  const fallback = ({}) ?? "x";
  const val = obj?.a?.b;
  if (typeof window !== "undefined") {
    console.debug(msg, clamped, fallback, val);
  }
  return await Promise.resolve(val);
}
"#;
        let res = run_ts(src, &[(1, 14)]);

        // Clamp `<` on line 3 must be filtered!
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 3 && c.mutator == MutatorId::Boundary),
            "clamp-equivalent boundary must be skipped"
        );
        // Canonical for-loop `<` and `i + 1` on line 4 must be filtered!
        assert!(
            !res.candidates.iter().any(|c| c.line == 4),
            "canonical for-loop bound and increment must be skipped"
        );
        // Logging call on line 5 must be skipped!
        assert!(
            !res.candidates.iter().any(|c| c.line == 5),
            "console.log arguments must be skipped"
        );
        // String concat `+` on line 7 must be skipped!
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 7 && c.mutator == MutatorId::ArithFlip),
            "string concatenation must be skipped"
        );
        // `({}) ?? "x"` on line 8 must be skipped!
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 8 && c.mutator == MutatorId::NullishOr),
            "truthy LHS nullish must be skipped"
        );
        // Optional chain `obj?.a?.b` on line 9: ONLY the first `?.` mutated!
        let opt_muts: Vec<_> = res
            .candidates
            .iter()
            .filter(|c| c.mutator == MutatorId::OptChain)
            .collect();
        assert_eq!(opt_muts.len(), 1, "only first ?. in chain should mutate");
        assert_eq!(opt_muts[0].replacement, ".");

        // `typeof window !== "undefined"` on line 10 must be skipped!
        assert!(
            !res.candidates.iter().any(|c| c.line == 10),
            "env feature guard must be skipped"
        );
        // `return await` outside `try` on line 13 must be skipped!
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.mutator == MutatorId::AwaitDrop),
            "return await outside try must be skipped"
        );
        // Top-level `60 * 1000` on line 1 must be skipped!
        assert!(
            !res.candidates.iter().any(|c| c.line == 1),
            "top-level literal constant folding must be skipped"
        );

        assert!(
            res.filtered_skips.len() >= 6,
            "should record skip telemetry for explainability"
        );
    }

    #[test]
    fn keeps_return_await_inside_try_and_handles_multiline_logical_connector() {
        let src = r#"export async function fetchSafe(a: boolean, b: boolean, fnAsync: () => Promise<number>) {
  if (
    a === true
    && b === false
  ) {
    try {
      return await fnAsync();
    } catch {
      return 0;
    }
  }
  return 1;
}
"#;
        // Only line 4 (`&& b === false`) and line 7 (`return await fnAsync();`) changed.
        let res = run_ts(src, &[(4, 4), (7, 7)]);
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 4 && c.mutator == MutatorId::LogicFlip),
            "edited && on line 4 must mutate"
        );
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 3 && c.mutator == MutatorId::EqFlip),
            "unchanged line 3 `a === true` must NOT mutate"
        );
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 3 && c.end_line == 4 && c.mutator == MutatorId::CfTrue),
            "multi-line if condition touched on line 4 must still emit CF_TRUE"
        );
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 7 && c.mutator == MutatorId::AwaitDrop),
            "return await INSIDE try must mutate"
        );

        // Verify selection & byte splicing work cleanly on every generated mutant.
        let plan = select_mutants(
            res.candidates,
            &SelectionConfig::default(),
            vec![],
            res.filtered_skips,
        );
        for m in &plan.selected {
            let spliced = proofdiff_core::apply_mutant_to_bytes(src.as_bytes(), m).unwrap();
            assert_ne!(spliced, src.as_bytes());
        }
    }

    #[test]
    fn redteam_regressions_comments_token_merging_equivalents_and_dogfooding() {
        // Covers H1 (comments), H2 (token merging + integer opt-chain), M1 (parenthesized returns,
        // concise arrow await, statement clamps, chained consts, non-commutative 0-x & 1/x),
        // and dogfooding D10 (!!x) + D11 (x ?? false).
        let src = r#"const DAY_MS = 24 * 60 * 60 * 1000;
export async function edgeCases(a: number, b: number, y: boolean, g: () => Promise<number>) {
  if (/* leading comment */ a > 0) {
    a = 0;
  }
  if (b < 0) {
    return 0;
  }
  const v = await /* before arg */ g();
  const arrow = async () => await g();
  const dbl = !!y;
  const nullishFalsy = (a as any) ?? false;
  const negZero = 0 - a;
  const invOne = 1 / b;
  const tight1 = a+-b;
  const tight2 = a*/*c*/b;
  const intOpt = 42?.toFixed(2);
  const keyMerge = () => { return!y; };
  const unaryMerge = +!+a + (-!-b);
  if (y) return /* before ret */ (null);
  if (a === 1) return (true);
  if (a === 2) return (await g());
  return v + negZero + invOne + tight1 + tight2 + (dbl ? 1 : 0) + (arrow ? 1 : 0) + (nullishFalsy ? 1 : 0) + (intOpt ? 1 : 0) + (keyMerge() ? 1 : 0) + unaryMerge;
}
"#;
        let res = run_ts(src, &[(1, 24)]);
        let plan = select_mutants(
            res.candidates.clone(),
            &SelectionConfig { max_mutants: 200 },
            vec![],
            res.filtered_skips.clone(),
        );

        // Chained constant folding on line 1 must emit ZERO mutants.
        assert!(!res.candidates.iter().any(|c| c.line == 1));
        // Statement-level assignment clamp `if (a > 0) { a = 0; }` on line 3 must filter BOUNDARY.
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 3 && c.mutator == MutatorId::Boundary)
        );
        // Concise arrow `async () => await g()` on line 10 & `return (await g())` on line 22 filtered.
        assert!(
            !res.candidates
                .iter()
                .any(|c| (c.line == 10 || c.line == 22) && c.mutator == MutatorId::AwaitDrop)
        );
        // Dogfooding D10: `!!y` on line 11 emits exactly ONE NegRemove (`!!y` -> `!y`), not two.
        let line11_negs: Vec<_> = res
            .candidates
            .iter()
            .filter(|c| c.line == 11 && c.mutator == MutatorId::NegRemove)
            .collect();
        assert_eq!(line11_negs.len(), 1);
        assert_eq!(line11_negs[0].replacement, "!y");
        // Dogfooding D11: `?? false` on line 12 must be skipped.
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 12 && c.mutator == MutatorId::NullishOr)
        );
        // Non-commutative `0 - a` (line 13) and `1 / b` (line 14) MUST NOT be over-filtered!
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 13 && c.mutator == MutatorId::ArithFlip)
        );
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 14 && c.mutator == MutatorId::ArithFlip)
        );
        // `42?.toFixed(2)` on line 17 must be skipped (would cause JS syntax error `42.toFixed`).
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 17 && c.mutator == MutatorId::OptChain)
        );
        // `return /* comment */ (null)` on line 20 must NOT emit RET_NULL; `return (true)` on line 21 emits RET_BOOL.
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 20 && c.mutator == MutatorId::RetNull)
        );
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 21 && c.mutator == MutatorId::RetBool)
        );

        // CRITICAL H1 & H2 INVARIANT: EVERY generated mutant must re-parse with ZERO syntax errors!
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
            .unwrap();
        for m in &plan.selected {
            let spliced = proofdiff_core::apply_mutant_to_bytes(src.as_bytes(), m).unwrap();
            let tree = parser.parse(&spliced, None).unwrap();
            assert!(
                !tree.root_node().has_error(),
                "mutant {} ({}) at line {} produced syntax error:\n{}",
                m.id,
                m.mutator.code(),
                m.line,
                String::from_utf8_lossy(&spliced)
            );
        }
    }
}
