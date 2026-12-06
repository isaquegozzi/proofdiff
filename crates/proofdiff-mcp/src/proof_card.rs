//! Deterministic Markdown PR Proof Card renderer for GitHub Pull Request comments.
//!
//! All untrusted diff code snippets, file paths, rationales, smell messages, and spec
//! references are escaped to prevent HTML injection or broken Markdown tables.

use proofdiff_core::{
    DiffTarget, MutantExecutionResult, MutantStatus, MutationRunReport, SmellFinding, SmellSeverity,
};
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

/// Hidden HTML comment marker used by the GitHub Action to upsert PR Proof Card comments idempotently.
pub const PROOF_CARD_MARKER: &str = "<!-- proofdiff-pr-proof-card -->";

const MAX_AFFECTED_TESTS_LISTED: usize = 8;
const MAX_VISIBLE_SURVIVORS: usize = 10;
const MAX_INLINE_CODE_CHARS: usize = 120;

/// Render a deterministic, XSS-safe GitHub Flavored Markdown PR Proof Card from a `MutationRunReport`.
pub fn render_pr_proof_card(report: &MutationRunReport) -> String {
    let mut out = String::with_capacity(2048);

    // 1. Hidden idempotency marker + headline
    let _ = writeln!(out, "{PROOF_CARD_MARKER}");
    let _ = writeln!(out, "## ProofDiff — PR Proof Card");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "**Target:** {} · **Diff Mutation Score:** **{}**",
        format_target(&report.target),
        format_score(report.diff_mutation_score_pct),
    );
    let _ = writeln!(out);

    // 2. Score Summary Table
    let runners = format_runners(&report.runners_used);
    let elapsed = format_elapsed(report.elapsed_ms);

    let _ = writeln!(out, "| Metric | Value |");
    let _ = writeln!(out, "| --- | --- |");
    let _ = writeln!(
        out,
        "| Diff Mutation Score | **{}** |",
        format_score(report.diff_mutation_score_pct)
    );
    let _ = writeln!(out, "| Killed | {} |", report.killed);
    let _ = writeln!(out, "| Survived | {} |", report.survived);
    let _ = writeln!(out, "| Timeout | {} |", report.timeout);
    let _ = writeln!(
        out,
        "| Compile Error (excluded) | {} |",
        report.compile_error
    );
    let _ = writeln!(out, "| No Coverage | {} |", report.no_coverage);
    let _ = writeln!(out, "| Runners | {} |", runners);
    let _ = writeln!(out, "| Elapsed Time | {} |", elapsed);
    let _ = writeln!(out);

    // 3. Blast Radius
    render_blast_radius(&mut out, report);

    // 4. AI Test Smells & Slop (<100ms Scanner)
    render_smells_section(&mut out, &report.smells);

    // 5. Surviving Mutants (Actionable Regression Gaps)
    render_surviving_mutants(&mut out, &report.results, report.no_coverage);

    // 6. Spec Verification & Technical Honesty (Anti-Misguidance Effect)
    render_disclosure_and_spec_check(&mut out, report);

    out
}

fn render_blast_radius(out: &mut String, report: &MutationRunReport) {
    let br = &report.blast_radius;
    let _ = writeln!(out, "### Blast Radius");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "- **Changed source files:** {}",
        br.changed_source_files
    );

    let unique_tests: Vec<String> = br
        .affected_tests
        .iter()
        .map(|p| normalize_path(p))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    if unique_tests.is_empty() {
        let _ = writeln!(out, "- **Affected test files:** {}", br.affected_test_files);
    } else {
        let listed: Vec<String> = unique_tests
            .iter()
            .take(MAX_AFFECTED_TESTS_LISTED)
            .map(|p| format_inline_code(p))
            .collect();
        let overflow = unique_tests.len().saturating_sub(MAX_AFFECTED_TESTS_LISTED);
        if overflow > 0 {
            let _ = writeln!(
                out,
                "- **Affected test files:** {} ({}, +{} more)",
                br.affected_test_files,
                listed.join(", "),
                overflow
            );
        } else {
            let _ = writeln!(
                out,
                "- **Affected test files:** {} ({})",
                br.affected_test_files,
                listed.join(", ")
            );
        }
    }

    let _ = writeln!(out, "- **P0 guard mutants:** {}", br.p0_guard_mutants);
    let _ = writeln!(
        out,
        "- **Surviving P0 guards:** {}",
        br.surviving_p0_mutants
    );
    let _ = writeln!(out);

    if br.surviving_p0_mutants > 0 {
        let plural = if br.surviving_p0_mutants == 1 {
            "mutant"
        } else {
            "mutants"
        };
        let _ = writeln!(out, "> [!WARNING]");
        let _ = writeln!(
            out,
            "> **{} surviving P0 guard {} detected.** Critical control-flow or equality guards in this diff were not caught by the targeted test suite.",
            br.surviving_p0_mutants, plural
        );
        let _ = writeln!(out);
    }
}

fn render_smells_section(out: &mut String, smells: &[SmellFinding]) {
    let _ = writeln!(out, "### AI Test Smells & Slop (`<100ms` Scanner)");
    let _ = writeln!(out);

    if smells.is_empty() {
        let _ = writeln!(out, "0 smells detected.");
        let _ = writeln!(out);
        return;
    }

    let mut ordered: Vec<&SmellFinding> = smells.iter().collect();
    ordered.sort_by(|a, b| {
        (
            Reverse(a.severity),
            normalize_path(&a.file),
            a.line,
            a.column,
            a.kind,
            &a.message,
        )
            .cmp(&(
                Reverse(b.severity),
                normalize_path(&b.file),
                b.line,
                b.column,
                b.kind,
                &b.message,
            ))
    });

    let _ = writeln!(out, "| Severity | Kind | Location | Message |");
    let _ = writeln!(out, "| --- | --- | --- | --- |");
    for finding in ordered {
        let location = format!(
            "{}:{}:{}",
            normalize_path(&finding.file),
            finding.line,
            finding.column
        );
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            severity_label(finding.severity),
            format_inline_code(finding.kind.code()),
            format_inline_code(&location),
            escape_md_text(&finding.message),
        );
    }
    let _ = writeln!(out);
}

fn render_surviving_mutants(
    out: &mut String,
    results: &[MutantExecutionResult],
    no_coverage: usize,
) {
    let _ = writeln!(out, "### Surviving Mutants (Actionable Regression Gaps)");
    let _ = writeln!(out);

    let mut survivors: Vec<&MutantExecutionResult> = results
        .iter()
        .filter(|r| r.status == MutantStatus::Survived)
        .collect();

    survivors.sort_by(|a, b| {
        (
            Reverse(a.mutant.tier.score()),
            Reverse(a.mutant.score),
            normalize_path(&a.mutant.file),
            a.mutant.line,
            a.mutant.column,
            &a.mutant.id,
        )
            .cmp(&(
                Reverse(b.mutant.tier.score()),
                Reverse(b.mutant.score),
                normalize_path(&b.mutant.file),
                b.mutant.line,
                b.mutant.column,
                &b.mutant.id,
            ))
    });

    if survivors.is_empty() {
        if no_coverage > 0 {
            let _ = writeln!(
                out,
                "0 surviving mutants detected ({} mutant(s) had no mapped test coverage).",
                no_coverage
            );
        } else {
            let _ = writeln!(out, "0 surviving mutants detected.");
        }
        let _ = writeln!(out);
        return;
    }

    let visible_count = survivors.len().min(MAX_VISIBLE_SURVIVORS);
    write_survivor_table(out, &survivors[..visible_count]);
    let _ = writeln!(out);

    if survivors.len() > MAX_VISIBLE_SURVIVORS {
        let remaining = &survivors[MAX_VISIBLE_SURVIVORS..];
        let noun = if remaining.len() == 1 {
            "mutant"
        } else {
            "mutants"
        };
        let _ = writeln!(out, "<details>");
        let _ = writeln!(
            out,
            "<summary>Show {} more surviving {}</summary>",
            remaining.len(),
            noun
        );
        let _ = writeln!(out);
        write_survivor_table(out, remaining);
        let _ = writeln!(out);
        let _ = writeln!(out, "</details>");
        let _ = writeln!(out);
    }
}

fn write_survivor_table(out: &mut String, rows: &[&MutantExecutionResult]) {
    let _ = writeln!(out, "| ID | Tier | Location | Mutator | Diff | Rationale |");
    let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- |");

    for res in rows {
        let m = &res.mutant;
        let location = format!("{}:{}", normalize_path(&m.file), m.line);
        let diff = format!(
            "{} → {}",
            format_inline_code(&m.original),
            format_inline_code(&m.replacement)
        );
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} |",
            format_inline_code(&m.id),
            m.tier.as_str(),
            format_inline_code(&location),
            format_inline_code(m.mutator.code()),
            diff,
            escape_md_text(&m.rationale),
        );
    }
}

fn render_disclosure_and_spec_check(out: &mut String, report: &MutationRunReport) {
    let _ = writeln!(out, "### Spec Verification & Technical Honesty");
    let _ = writeln!(out);
    let _ = writeln!(out, "> [!NOTE]");
    let _ = writeln!(
        out,
        "> **{}:** {}",
        escape_md_text(&report.disclosure.title),
        escape_md_text(&report.disclosure.statement),
    );
    let _ = writeln!(out);

    if let Some(spec_ref) = report
        .spec_check
        .spec_ref
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = writeln!(out, "**Spec reference:** {}", escape_md_text(spec_ref));
        let _ = writeln!(out);
    }

    if report.spec_check.criteria.is_empty() {
        let _ = writeln!(
            out,
            "- [ ] Verify behavioral intent against the Issue/PR acceptance criteria (mutation score does not prove specification compliance)."
        );
    } else {
        for item in &report.spec_check.criteria {
            let mark = if item.verified { "x" } else { " " };
            let req = escape_md_text(&item.requirement);
            match item
                .evidence
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(ev) => {
                    let _ = writeln!(out, "- [{mark}] {req} — {}", escape_md_text(ev));
                }
                None => {
                    let _ = writeln!(out, "- [{mark}] {req}");
                }
            }
        }
    }
}

fn format_score(score: Option<f64>) -> String {
    match score {
        Some(pct) if pct.is_finite() => format!("{pct:.1}%"),
        _ => "N/A".to_string(),
    }
}

fn format_elapsed(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else {
        let tenths = ms.saturating_add(50) / 100;
        format!("{}.{}s", tenths / 10, tenths % 10)
    }
}

fn format_runners(runners: &[String]) -> String {
    let ordered: BTreeSet<String> = runners
        .iter()
        .map(|r| r.trim())
        .filter(|r| !r.is_empty())
        .map(format_inline_code)
        .collect();
    if ordered.is_empty() {
        "none".to_string()
    } else {
        ordered.into_iter().collect::<Vec<_>>().join(", ")
    }
}

fn format_target(target: &DiffTarget) -> String {
    match target {
        DiffTarget::WorkingTree => "`working_tree`".to_string(),
        DiffTarget::Staged => "`staged`".to_string(),
        DiffTarget::BaseRef { base } => format!("`base_ref` ({})", format_inline_code(base)),
    }
}

fn severity_label(severity: SmellSeverity) -> &'static str {
    match severity {
        SmellSeverity::High => "HIGH",
        SmellSeverity::Warning => "WARNING",
        SmellSeverity::Info => "INFO",
    }
}

fn normalize_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Escape untrusted text for safe inclusion in Markdown tables, list items, and blockquotes.
///
/// Neutralizes raw HTML tags (`<`, `>`, `&`), table separators (`|` -> `&#124;`), backslashes,
/// Markdown links/images (`[`, `]`, `(`, `)`, `!`), backticks, and line breaks (`\r`, `\n`).
fn escape_md_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' => out.push(' '),
            '\\' => out.push_str("\\\\"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '|' => out.push_str("&#124;"),
            '`' => out.push_str("&#96;"),
            '[' => out.push_str("\\["),
            ']' => out.push_str("\\]"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            '!' => out.push_str("\\!"),
            other => out.push(other),
        }
    }
    out
}

/// Format an untrusted code snippet, identifier, or path as a safe HTML `<code>...</code>` span.
///
/// Using `<code>` with HTML entity escaping ensures operators like `>=` / `<=` render literally on
/// GitHub (CommonMark does NOT decode `&gt;` inside backticks) while preventing HTML injection,
/// backtick breakout, and GFM table column splitting.
fn format_inline_code(input: &str) -> String {
    let mut normalized = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut count = 0usize;
    let mut truncated = false;

    while let Some(ch) = chars.next() {
        if count >= MAX_INLINE_CODE_CHARS {
            truncated = true;
            break;
        }
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                normalized.push(' ');
            }
            '\n' => normalized.push(' '),
            other => normalized.push(other),
        }
        count += 1;
    }

    if truncated {
        normalized.push('…');
    }

    if normalized.is_empty() {
        return "<code>(empty)</code>".to_string();
    }

    let mut escaped = String::with_capacity(normalized.len() + 13);
    escaped.push_str("<code>");
    for ch in normalized.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '|' => escaped.push_str("&#124;"),
            '`' => escaped.push_str("&#96;"),
            other => escaped.push(other),
        }
    }
    escaped.push_str("</code>");
    escaped
}
