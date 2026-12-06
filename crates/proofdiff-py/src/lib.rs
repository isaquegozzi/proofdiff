//! Python Tree-sitter adapter for ProofDiff.
//!
//! Implements sound diff-scoped AST traversal and the frozen v0.1 high-signal
//! mutator catalog with explicit anti-equivalent and anti-false-positive guards.

pub mod runner;
pub mod smells;

pub use runner::PytestRunner;

use proofdiff_core::{
    AdapterGenerationResult, CoreError, FileMutationContext, FileSmellContext, FilteredSkip,
    Language, LanguageAdapter, MutantCandidate, MutatorId, SmellFinding, diff::intersecting_hunk,
};
use tree_sitter::{Node, Parser};

/// Tree-sitter adapter covering Python (`.py`) source files.
#[derive(Debug, Default, Clone, Copy)]
pub struct PythonAdapter;

impl LanguageAdapter for PythonAdapter {
    fn name(&self) -> &'static str {
        "python"
    }

    fn supports(&self, language: Language) -> bool {
        language == Language::Python
    }

    fn generate_mutants(
        &self,
        ctx: &FileMutationContext<'_>,
    ) -> Result<AdapterGenerationResult, CoreError> {
        if ctx.language != Language::Python {
            return Err(CoreError::UnsupportedLanguage(ctx.path.to_path_buf()));
        }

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

        let mut walker = PyWalker {
            ctx,
            result: AdapterGenerationResult::default(),
        };
        walker.visit(tree.root_node(), PyWalkState::default());
        Ok(walker.result)
    }

    fn scan_smells(&self, ctx: &FileSmellContext<'_>) -> Result<Vec<SmellFinding>, CoreError> {
        smells::scan_py_smells(ctx)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct PyWalkState {
    enclosing_return: Option<(usize, usize)>,
    in_security_context: bool,
    in_none_return_or_init: bool,
    in_raise_statement: bool,
    in_module_upper_const: bool,
}

struct PyWalker<'a> {
    ctx: &'a FileMutationContext<'a>,
    result: AdapterGenerationResult,
}

impl<'a> PyWalker<'a> {
    fn text(&self, node: Node<'_>) -> &'a str {
        std::str::from_utf8(&self.ctx.source[node.start_byte()..node.end_byte()]).unwrap_or("")
    }

    fn record_skip(&mut self, node: Node<'_>, rule: &str) {
        let (line, _) = self
            .ctx
            .line_index
            .offset_to_line_col(self.ctx.source, node.start_byte());
        let snippet = truncate_snippet(self.text(node).trim(), 80);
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

    fn visit(&mut self, node: Node<'_>, state: PyWalkState) {
        // Sound O(diff_size) pruning.
        if intersecting_hunk(self.ctx.changed_spans, node.start_byte(), node.end_byte()).is_none() {
            return;
        }

        let kind = node.kind();

        // Hard-skip non-runtime AST subtrees.
        if is_hard_skip_kind(kind) {
            return;
        }

        // Skip docstrings (bare string expression statements, ignoring comments).
        if kind == "expression_statement" {
            let first = nth_non_comment_named_child(node, 0);
            let second = nth_non_comment_named_child(node, 1);
            if second.is_none()
                && first.is_some_and(|c| matches!(c.kind(), "string" | "concatenated_string"))
            {
                return;
            }
        }

        // Skip `if TYPE_CHECKING:` and `if __name__ == "__main__":` blocks entirely.
        if kind == "if_statement" && self.is_skipped_if_block(node) {
            self.record_skip(node, "type_checking_or_main_guard");
            return;
        }

        // Skip logging/print call arguments.
        if kind == "call" && self.is_logging_call(node) {
            self.record_skip(node, "logging_call");
            return;
        }

        let mut next_state = state;
        match kind {
            "function_definition" => {
                next_state.enclosing_return = None;
                next_state.in_module_upper_const = false;
                next_state.in_none_return_or_init = self.is_none_return_or_init(node);
                if node
                    .child_by_field_name("name")
                    .is_some_and(|n| has_security_keyword(self.text(n)))
                {
                    next_state.in_security_context = true;
                }
            }
            "assignment" if self.is_module_upper_const(node) => {
                next_state.in_module_upper_const = true;
            }
            "raise_statement" => {
                next_state.in_raise_statement = true;
            }
            "return_statement" => {
                next_state.enclosing_return = Some((node.start_byte(), node.end_byte()));
                self.handle_return_statement(node, next_state);
            }
            "if_statement" | "elif_clause" => {
                self.handle_if_or_elif(node, next_state);
            }
            "conditional_expression" => {
                self.handle_conditional_expression(node, next_state);
            }
            "comparison_operator" => {
                self.handle_comparison_operator(node, next_state);
            }
            "boolean_operator" => {
                self.handle_boolean_operator(node, next_state);
            }
            "not_operator" => {
                self.handle_not_operator(node, next_state);
            }
            "await" => {
                self.handle_await(node, next_state);
            }
            "binary_operator" => {
                self.handle_binary_operator(node, next_state);
            }
            _ => {}
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            self.visit(child, next_state);
        }
    }

    fn handle_if_or_elif(&mut self, node: Node<'_>, state: PyWalkState) {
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
        if self.text(cond).contains("sys.version_info") {
            self.record_skip(cond, "version_check");
            return;
        }
        if node.kind() == "if_statement"
            && node.child_by_field_name("alternative").is_none()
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
            "True".to_string(),
            "Force branch condition to always True".to_string(),
            state.enclosing_return,
        );
        self.push_candidate(
            hunk_id,
            MutatorId::CfFalse,
            bonus,
            cond.start_byte(),
            cond.end_byte(),
            "False".to_string(),
            "Force branch condition to always False".to_string(),
            state.enclosing_return,
        );
    }

    fn handle_conditional_expression(&mut self, node: Node<'_>, state: PyWalkState) {
        // In tree-sitter-python, `a if cond else b` has non-comment named children: [consequence, condition, alternative].
        let Some(raw_cond) = nth_non_comment_named_child(node, 1) else {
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
            "True".to_string(),
            "Force conditional expression predicate to always True".to_string(),
            state.enclosing_return,
        );
        self.push_candidate(
            hunk_id,
            MutatorId::CfFalse,
            bonus,
            cond.start_byte(),
            cond.end_byte(),
            "False".to_string(),
            "Force conditional expression predicate to always False".to_string(),
            state.enclosing_return,
        );
    }

    fn handle_comparison_operator(&mut self, node: Node<'_>, state: PyWalkState) {
        if self.text(node).contains("sys.version_info") {
            self.record_skip(node, "version_check");
            return;
        }

        // Collect all children to support Python chained comparisons (`0 <= x < 10`) cleanly.
        let mut cursor = node.walk();
        let children: Vec<Node<'_>> = node.children(&mut cursor).collect();
        let sec_bonus = if state.in_security_context || has_security_keyword(self.text(node)) {
            50
        } else {
            0
        };

        for (i, child) in children.iter().enumerate() {
            if child.is_named() {
                continue;
            }
            let raw_op = self.text(*child).trim();
            let op_tokens: Vec<&str> = raw_op.split_whitespace().collect();
            let norm_op: &str = match op_tokens.as_slice() {
                ["=="] => "==",
                ["!="] => "!=",
                ["is"] => "is",
                ["is", "not"] => "is not",
                ["in"] => "in",
                ["not", "in"] => "not in",
                ["<"] => "<",
                ["<="] => "<=",
                [">"] => ">",
                [">="] => ">=",
                _ => continue,
            };
            let Some(hunk_id) =
                intersecting_hunk(self.ctx.changed_spans, child.start_byte(), child.end_byte())
            else {
                continue;
            };

            let prev_named = children[..i]
                .iter()
                .rev()
                .find(|n| n.is_named() && n.kind() != "comment")
                .copied();
            let next_named = children[i + 1..]
                .iter()
                .find(|n| n.is_named() && n.kind() != "comment")
                .copied();

            match norm_op {
                "==" | "!=" | "is" | "is not" | "in" | "not in" => {
                    let repl = match norm_op {
                        "==" => "!=",
                        "!=" => "==",
                        "is" => "is not",
                        "is not" => "is",
                        "in" => "not in",
                        "not in" => "in",
                        _ => unreachable!(),
                    };
                    self.push_candidate(
                        hunk_id,
                        MutatorId::EqFlip,
                        sec_bonus,
                        child.start_byte(),
                        child.end_byte(),
                        repl.to_string(),
                        format!("Invert comparison `{norm_op}` -> `{repl}`"),
                        state.enclosing_return,
                    );
                }
                "<" | "<=" | ">" | ">=" => {
                    if let (Some(lhs), Some(rhs)) = (prev_named, next_named) {
                        if self.is_clamp_equivalent(node, lhs, rhs) {
                            self.record_skip(node, "clamp_equivalent");
                            continue;
                        }
                        if self.is_unsigned_len_tautology(norm_op, lhs, rhs) {
                            self.record_skip(node, "unsigned_length_tautology");
                            continue;
                        }
                    }
                    let repl = match norm_op {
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
                        child.start_byte(),
                        child.end_byte(),
                        repl.to_string(),
                        format!("Shift relational boundary `{norm_op}` -> `{repl}`"),
                        state.enclosing_return,
                    );
                }
                _ => {}
            }
        }
    }

    fn handle_boolean_operator(&mut self, node: Node<'_>, state: PyWalkState) {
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
        if !matches!(op, "and" | "or") {
            return;
        }

        let hunk_id = self.logical_anchor_hunk(op_node, left, right, op);
        let Some(hunk_id) = hunk_id else {
            return;
        };

        let repl = if op == "and" { "or" } else { "and" };
        let sec_bonus = if state.in_security_context || has_security_keyword(self.text(node)) {
            50
        } else {
            0
        };
        self.push_candidate(
            hunk_id,
            MutatorId::LogicFlip,
            sec_bonus,
            op_node.start_byte(),
            op_node.end_byte(),
            repl.to_string(),
            format!("Flip boolean connector `{op}` -> `{repl}`"),
            state.enclosing_return,
        );
    }

    fn handle_not_operator(&mut self, node: Node<'_>, state: PyWalkState) {
        let Some(arg) = node.child_by_field_name("argument") else {
            return;
        };
        let not_end = arg.start_byte().max(node.start_byte());
        let Some(hunk_id) = intersecting_hunk(self.ctx.changed_spans, node.start_byte(), not_end)
        else {
            return;
        };

        // Treat `not not x` as one unit -> `not x`.
        if node.parent().is_some_and(|p| p.kind() == "not_operator") {
            return;
        }
        // Skip direct branch condition (subsumed by CF_TRUE / CF_FALSE).
        if is_direct_branch_condition(node) {
            return;
        }

        let sec_bonus = if state.in_security_context || has_security_keyword(self.text(node)) {
            50
        } else {
            0
        };
        self.push_candidate(
            hunk_id,
            MutatorId::NegRemove,
            sec_bonus,
            node.start_byte(),
            node.end_byte(),
            self.text(arg).to_string(),
            "Remove logical negation `not`".to_string(),
            state.enclosing_return,
        );
    }

    fn handle_await(&mut self, node: Node<'_>, state: PyWalkState) {
        let Some(arg) = nth_non_comment_named_child(node, 0) else {
            return;
        };
        let await_end = arg.start_byte().max(node.start_byte());
        let Some(hunk_id) = intersecting_hunk(self.ctx.changed_spans, node.start_byte(), await_end)
        else {
            return;
        };

        // Skip cooperative yield `await asyncio.sleep(0)`.
        let arg_compact = self.text(arg).replace(' ', "");
        if arg_compact == "asyncio.sleep(0)" {
            self.record_skip(node, "asyncio_sleep_zero");
            return;
        }

        self.push_candidate(
            hunk_id,
            MutatorId::AwaitDrop,
            0,
            node.start_byte(),
            node.end_byte(),
            self.text(arg).to_string(),
            "Remove `await` from coroutine expression".to_string(),
            state.enclosing_return,
        );
    }

    fn handle_binary_operator(&mut self, node: Node<'_>, state: PyWalkState) {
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
        if !matches!(op, "+" | "-" | "*" | "/" | "//") {
            return;
        }
        let Some(hunk_id) = intersecting_hunk(
            self.ctx.changed_spans,
            op_node.start_byte(),
            op_node.end_byte(),
        ) else {
            return;
        };

        if state.in_module_upper_const
            && is_const_numeric_expr(left)
            && is_const_numeric_expr(right)
        {
            self.record_skip(node, "top_level_constant_folding");
            return;
        }
        if op == "+"
            && (state.in_raise_statement
                || self.looks_like_sequence_or_string(left)
                || self.looks_like_sequence_or_string(right))
        {
            self.record_skip(node, "string_or_sequence_concatenation");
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
            || (matches!(op, "/" | "//")
                && (self.is_zero(left) || self.is_mul_identity_or_zero(right)))
        {
            self.record_skip(node, "multiplicative_identity");
            return;
        }

        let repl = match op {
            "+" => "-",
            "-" => "+",
            "*" => "/",
            "/" => "*",
            "//" => "*",
            _ => unreachable!(),
        };
        self.push_candidate(
            hunk_id,
            MutatorId::ArithFlip,
            0,
            op_node.start_byte(),
            op_node.end_byte(),
            repl.to_string(),
            format!("Invert arithmetic operator `{op}` -> `{repl}`"),
            state.enclosing_return,
        );
    }

    fn handle_return_statement(&mut self, node: Node<'_>, state: PyWalkState) {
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
                    "False".to_string(),
                    "Flip boolean return `True` -> `False`".to_string(),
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
                    "True".to_string(),
                    "Flip boolean return `False` -> `True`".to_string(),
                    state.enclosing_return,
                );
            }
            "none" => {}
            _ => {
                if state.in_none_return_or_init {
                    return;
                }
                self.push_candidate(
                    hunk_id,
                    MutatorId::RetNull,
                    0,
                    expr.start_byte(),
                    expr.end_byte(),
                    "None".to_string(),
                    "Replace returned value with `None`".to_string(),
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
        for child in [left, right] {
            let unwrapped = unwrap_parens(child);
            let same_op = unwrapped.kind() == "boolean_operator"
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

    fn is_skipped_if_block(&self, node: Node<'_>) -> bool {
        let Some(cond) = node.child_by_field_name("condition") else {
            return false;
        };
        let t = self.text(cond).trim();
        t == "TYPE_CHECKING"
            || t.ends_with(".TYPE_CHECKING")
            || (t.contains("__name__") && t.contains("__main__"))
    }

    fn is_logging_call(&self, node: Node<'_>) -> bool {
        let Some(func) = node.child_by_field_name("function") else {
            return false;
        };
        let txt = self.text(func).trim();
        if txt == "print" {
            return true;
        }
        if let Some((obj, method)) = txt.rsplit_once('.') {
            let obj_leaf = obj.rsplit('.').next().unwrap_or(obj).to_ascii_lowercase();
            let is_logger = matches!(
                obj_leaf.as_str(),
                "logging" | "logger" | "log" | "structlog"
            );
            let is_log_method = matches!(
                method,
                "debug" | "info" | "warning" | "warn" | "error" | "critical" | "exception" | "log"
            );
            return is_logger && is_log_method;
        }
        false
    }

    fn is_log_only_block(&self, block: Node<'_>) -> bool {
        if block.kind() != "block" {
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
                        .is_some_and(|c| c.kind() == "call" && self.is_logging_call(c))
            })
    }

    fn is_clamp_equivalent(&self, cmp: Node<'_>, lhs: Node<'_>, rhs: Node<'_>) -> bool {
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
        let l = self.text(lhs).trim();
        let r = self.text(rhs).trim();

        // Form 1: conditional expression clamp `0 if x < 0 else x`
        if p.kind() == "conditional_expression" {
            let Some(cons) = nth_non_comment_named_child(p, 0) else {
                return false;
            };
            let Some(alt) = nth_non_comment_named_child(p, 2) else {
                return false;
            };
            let c = self.text(cons).trim();
            let a = self.text(alt).trim();
            return (c == l && a == r) || (c == r && a == l);
        }

        // Form 2: statement-level `if` clamp (`if x < 0: x = 0` or `if x < 0: return 0\nreturn x`)
        if p.kind() == "if_statement" {
            if !p
                .child_by_field_name("condition")
                .is_some_and(|c| unwrap_parens(c).id() == cmp.id())
            {
                return false;
            }
            let Some(cons_block) = p.child_by_field_name("consequence") else {
                return false;
            };
            let Some(stmt) = single_statement_of(cons_block) else {
                return false;
            };

            // 2a. Assignment clamp without else: `if x < 0: x = 0`
            if p.child_by_field_name("alternative").is_none()
                && stmt.kind() == "expression_statement"
                && let Some(assign) = nth_non_comment_named_child(stmt, 0)
                && assign.kind() == "assignment"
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

            // 2b. Return clamp: `if x < 0: return 0` followed by `else: return x` or `return x`
            if stmt.kind() == "return_statement"
                && let Some(ret_c) = nth_non_comment_named_child(stmt, 0)
            {
                let rc = self.text(unwrap_parens(ret_c)).trim();
                let alt_ret = if let Some(alt_clause) = p.child_by_field_name("alternative") {
                    alt_clause
                        .child_by_field_name("body")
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

    fn is_unsigned_len_tautology(&self, op: &str, lhs: Node<'_>, rhs: Node<'_>) -> bool {
        let l = self.text(lhs).trim();
        let r = self.text(rhs).trim();
        let is_len = |s: &str| s.starts_with("len(") && s.ends_with(')');
        (is_len(l) && r == "0" && matches!(op, ">=" | "<"))
            || (l == "0" && is_len(r) && matches!(op, "<=" | ">"))
    }

    fn looks_like_sequence_or_string(&self, node: Node<'_>) -> bool {
        match node.kind() {
            "string" | "concatenated_string" | "list" | "tuple" => true,
            "call" => {
                let t = self.text(node);
                t.starts_with("str(") || t.contains(".join(")
            }
            "binary_operator" => {
                node.child_by_field_name("operator")
                    .is_some_and(|op| self.text(op) == "+")
                    && (node
                        .child_by_field_name("left")
                        .is_some_and(|c| self.looks_like_sequence_or_string(c))
                        || node
                            .child_by_field_name("right")
                            .is_some_and(|c| self.looks_like_sequence_or_string(c)))
            }
            _ => false,
        }
    }

    fn is_zero(&self, node: Node<'_>) -> bool {
        let u = unwrap_parens(node);
        matches!(self.text(u).trim(), "0" | "0.0")
    }

    fn is_mul_identity_or_zero(&self, node: Node<'_>) -> bool {
        let u = unwrap_parens(node);
        matches!(
            self.text(u).trim(),
            "0" | "0.0" | "1" | "1.0" | "-1" | "-1.0"
        )
    }

    fn is_none_return_or_init(&self, node: Node<'_>) -> bool {
        if node
            .child_by_field_name("name")
            .is_some_and(|n| self.text(n) == "__init__")
        {
            return true;
        }
        node.child_by_field_name("return_type")
            .is_some_and(|rt| self.text(rt).trim() == "None")
    }

    fn is_module_upper_const(&self, node: Node<'_>) -> bool {
        let is_module = node
            .parent()
            .and_then(|p| p.parent())
            .is_some_and(|gp| gp.kind() == "module");
        if !is_module {
            return false;
        }
        node.child_by_field_name("left").is_some_and(|l| {
            let t = self.text(l).trim();
            !t.is_empty()
                && t.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        })
    }
}

fn is_hard_skip_kind(kind: &str) -> bool {
    matches!(
        kind,
        "comment"
            | "import_statement"
            | "import_from_statement"
            | "future_import_statement"
            | "type"
            | "type_alias_statement"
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

fn single_statement_of(block: Node<'_>) -> Option<Node<'_>> {
    if block.kind() != "block" {
        return Some(block);
    }
    let mut cursor = block.walk();
    let mut iter = block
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

fn is_direct_branch_condition(node: Node<'_>) -> bool {
    let mut cur = node;
    while let Some(parent) = cur.parent() {
        if parent.kind() == "parenthesized_expression" {
            cur = parent;
            continue;
        }
        match parent.kind() {
            "if_statement" | "elif_clause" => {
                return parent
                    .child_by_field_name("condition")
                    .is_some_and(|c| c.id() == cur.id());
            }
            "conditional_expression" => {
                return nth_non_comment_named_child(parent, 1).is_some_and(|c| c.id() == cur.id());
            }
            _ => break,
        }
    }
    false
}

fn block_has_early_exit(node: Node<'_>) -> bool {
    if matches!(node.kind(), "return_statement" | "raise_statement") {
        return true;
    }
    if node.kind() == "block" {
        let mut cursor = node.walk();
        return node
            .named_children(&mut cursor)
            .any(|c| matches!(c.kind(), "return_statement" | "raise_statement"));
    }
    false
}

fn is_const_numeric_expr(node: Node<'_>) -> bool {
    let u = unwrap_parens(node);
    match u.kind() {
        "integer" | "float" => true,
        "unary_operator" => u
            .child_by_field_name("argument")
            .is_some_and(is_const_numeric_expr),
        "binary_operator" => {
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
        ChangedByteSpan, LineIndex, LineSpan, PriorityTier, SelectionConfig, apply_mutant_to_bytes,
        select_mutants,
    };
    use std::path::Path;

    fn run_py(src: &str, changed_lines: &[(usize, usize)]) -> AdapterGenerationResult {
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
            path: Path::new("src/billing.py"),
            language: Language::Python,
            source: bytes,
            line_index: &line_index,
            changed_spans: &spans,
        };
        PythonAdapter.generate_mutants(&ctx).unwrap()
    }

    #[test]
    fn generates_chained_comparisons_identity_membership_and_guards() {
        let src = r#"def untouched(x: int) -> bool:
    return x > 0

async def authorize_discount(user, subtotal: int, roles: set[str]) -> bool:
    if user is None or "vip" not in roles:
        return False
    if 10 <= subtotal < 100:
        await charge(subtotal)
        return True
    return False
"#;
        // Only lines 5..9 changed.
        let res = run_py(src, &[(5, 9)]);
        assert!(res.candidates.iter().all(|c| c.line >= 5 && c.line <= 9));

        // Verify `is` -> `is not` and `not in` -> `in`
        let eq_muts: Vec<_> = res
            .candidates
            .iter()
            .filter(|c| c.mutator == MutatorId::EqFlip)
            .collect();
        assert!(
            eq_muts
                .iter()
                .any(|m| m.original == "is" && m.replacement == "is not")
        );
        assert!(
            eq_muts
                .iter()
                .any(|m| m.original == "not in" && m.replacement == "in")
        );

        // Verify BOTH operators in chained `10 <= subtotal < 100` mutate cleanly!
        let boundary_muts: Vec<_> = res
            .candidates
            .iter()
            .filter(|c| c.mutator == MutatorId::Boundary)
            .collect();
        assert_eq!(boundary_muts.len(), 2);
        assert!(
            boundary_muts
                .iter()
                .any(|m| m.original == "<=" && m.replacement == "<")
        );
        assert!(
            boundary_muts
                .iter()
                .any(|m| m.original == "<" && m.replacement == "<=")
        );

        // Verify await drop and guard bonus on early exit
        assert!(
            res.candidates
                .iter()
                .any(|c| c.mutator == MutatorId::AwaitDrop)
        );
        let cf = res
            .candidates
            .iter()
            .find(|c| c.line == 5 && c.mutator == MutatorId::CfTrue)
            .unwrap();
        assert_eq!(cf.tier, PriorityTier::P0);
        assert_eq!(cf.guard_bonus, 150);

        // Verify every selected mutant splices cleanly.
        let plan = select_mutants(
            res.candidates,
            &SelectionConfig::default(),
            vec![],
            res.filtered_skips,
        );
        for m in &plan.selected {
            let mutated = apply_mutant_to_bytes(src.as_bytes(), m).unwrap();
            assert_ne!(mutated, src.as_bytes());
        }
    }

    #[test]
    fn filters_python_equivalent_and_noise_mutants() {
        let src = r#"from typing import TYPE_CHECKING
import asyncio
import logging

TIMEOUT_MS = 60 * 1000

if TYPE_CHECKING:
    x = 1 < 2

async def helper(items: list[str], raw: int) -> None:
    clamped = 0 if raw < 0 else raw
    if len(items) >= 0:
        logging.info("count=" + str(len(items)))
    await asyncio.sleep(0)
    msg = "hi " + "there"
    print(clamped, msg)

if __name__ == "__main__":
    print(TIMEOUT_MS)
"#;
        let res = run_py(src, &[(1, 19)]);
        assert!(
            !res.candidates.iter().any(|c| c.line == 5),
            "module UPPER_CASE const"
        );
        assert!(
            !res.candidates.iter().any(|c| c.line == 7 || c.line == 8),
            "TYPE_CHECKING"
        );
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 11 && c.mutator == MutatorId::Boundary),
            "clamp equivalent must be filtered"
        );
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 12 && c.mutator == MutatorId::Boundary),
            "len(items) >= 0 tautology must be filtered"
        );
        assert!(
            !res.candidates.iter().any(|c| c.line == 13),
            "logging.info call"
        );
        assert!(
            !res.candidates.iter().any(|c| c.line == 14),
            "asyncio.sleep(0)"
        );
        assert!(
            !res.candidates.iter().any(|c| c.line == 15),
            "string concat"
        );
        assert!(
            !res.candidates.iter().any(|c| c.line == 18 || c.line == 19),
            "__main__ guard"
        );
    }

    #[test]
    fn redteam_regressions_comments_multispace_clamps_and_dogfooding() {
        // Covers H1 (comments in parens/conditionals/await), M1 (chained const, statement clamp,
        // parenthesized return (None)/(True), non-commutative 0-x & 1/x), M2 (multi-space is  not /
        // not  in), and dogfooding D13 (-> None / __init__) + D14 (not not x).
        let src = r#"DAY_MS = 24 * 60 * 60 * 1000

class Box:
    def __init__(self, x):
        if x < 0:
            return x

def void_fn(x: int) -> None:
    if x > 5:
        return x

async def py_edges(x: int, y: int, cond: bool, items: list[int], g):
    if (
        # leading comment
        x > 0
    ):
        x = 0
    c = (
        x  # consequence comment
        if cond
        else y
    )
    a = (
        await  # awaiting g
        g()
    )
    m1 = x is  not None
    m2 = x not  in items
    m3 = (
        x
        is
        not
        None
    )
    dbl = not not cond
    neg_zero = 0 - x
    inv_one = 1 / y
    if cond:
        return (None)
    if not cond:
        return (True)
    return a + c + neg_zero + inv_one + int(m1 and m2 and m3 and dbl)
"#;
        let res = run_py(src, &[(1, 42)]);
        let plan = select_mutants(
            res.candidates.clone(),
            &SelectionConfig { max_mutants: 200 },
            vec![],
            res.filtered_skips.clone(),
        );

        // Chained constant folding on line 1 must emit ZERO mutants.
        assert!(!res.candidates.iter().any(|c| c.line == 1));
        // Dogfooding D13: `__init__` (line 6) and `-> None` (line 10) must NOT emit RET_NULL.
        assert!(
            !res.candidates
                .iter()
                .any(|c| (c.line == 6 || c.line == 10) && c.mutator == MutatorId::RetNull)
        );
        // Statement-level assignment clamp `if x > 0: x = 0` on line 15 must filter BOUNDARY.
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 15 && c.mutator == MutatorId::Boundary)
        );
        // M2: multi-space `is  not`, `not  in`, and multi-line `is\nnot` MUST all emit EQ_FLIP!
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 27 && c.mutator == MutatorId::EqFlip && c.replacement == "is")
        );
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 28 && c.mutator == MutatorId::EqFlip && c.replacement == "in")
        );
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 31 && c.mutator == MutatorId::EqFlip && c.replacement == "is")
        );
        // Dogfooding D14: `not not cond` on line 35 emits exactly ONE NegRemove (`not cond`).
        let line35_negs: Vec<_> = res
            .candidates
            .iter()
            .filter(|c| c.line == 35 && c.mutator == MutatorId::NegRemove)
            .collect();
        assert_eq!(line35_negs.len(), 1);
        assert_eq!(line35_negs[0].replacement, "not cond");
        // Non-commutative `0 - x` (line 36) and `1 / y` (line 37) MUST NOT be over-filtered.
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 36 && c.mutator == MutatorId::ArithFlip)
        );
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 37 && c.mutator == MutatorId::ArithFlip)
        );
        // `return (None)` (line 39) must NOT emit RET_NULL; `return (True)` (line 41) emits RET_BOOL.
        assert!(
            !res.candidates
                .iter()
                .any(|c| c.line == 39 && c.mutator == MutatorId::RetNull)
        );
        assert!(
            res.candidates
                .iter()
                .any(|c| c.line == 41 && c.mutator == MutatorId::RetBool)
        );

        // CRITICAL H1 INVARIANT: EVERY generated Python mutant must re-parse with ZERO syntax errors!
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_python::LANGUAGE.into())
            .unwrap();
        for m in &plan.selected {
            let spliced = apply_mutant_to_bytes(src.as_bytes(), m).unwrap();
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
