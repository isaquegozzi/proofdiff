//! ProofDiff CLI orchestration library (`plan`, `scan`, `run`, and `mcp` backend).

use anyhow::Result;
use owo_colors::OwoColorize;
use proofdiff_core::{
    DiffTarget, FileMutationContext, FileSmellContext, FileStatus, IsolationPolicy, Language,
    LanguageAdapter, LineIndex, MutantStatus, MutationEngineConfig, MutationPlan,
    MutationRunReport, PriorityTier, ReportDisclosure, SelectionConfig, SkippedFile, SmellFinding,
    SmellScanReport, SmellSeverity, SpecCheckSection, TestRunner, run_mutation_plan,
    select_mutants,
};
use proofdiff_git::{collect_diff, read_target_bytes, repo_root};
use proofdiff_mcp::{McpBackend, MutateDiffRequest, ScanDiffSmellsRequest};
use proofdiff_py::{PytestRunner, PythonAdapter};
use proofdiff_ts::{JestRunner, TypeScriptAdapter, VitestRunner};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Complete M0 planning report serialized by `proofdiff plan --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanReport {
    pub target: DiffTarget,
    pub elapsed_ms: u64,
    pub changed_files_count: usize,
    pub analyzed_files_count: usize,
    pub plan: MutationPlan,
    pub isolation_policy: IsolationPolicy,
    pub disclosure: ReportDisclosure,
    pub spec_check: SpecCheckSection,
}

/// Run the M0 deterministic diff-to-AST planning pipeline (strictly read-only).
pub fn plan_diff_mutations(
    repo_path: &Path,
    target: &DiffTarget,
    config: &SelectionConfig,
) -> Result<PlanReport> {
    let started = Instant::now();
    let root = repo_root(repo_path)?;
    let built = build_mutation_plan_and_overlays(&root, target, config)?;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    Ok(PlanReport {
        target: target.clone(),
        elapsed_ms,
        changed_files_count: built.changed_files_count,
        analyzed_files_count: built.analyzed_files_count,
        plan: built.plan,
        isolation_policy: IsolationPolicy::default(),
        disclosure: ReportDisclosure::default(),
        spec_check: SpecCheckSection::default(),
    })
}

/// Run the M1 instant (<100ms) deterministic AI Test Smell & Slop Scanner (strictly read-only).
pub fn scan_diff_smells(repo_path: &Path, target: &DiffTarget) -> Result<SmellScanReport> {
    let started = Instant::now();
    let root = repo_root(repo_path)?;
    let changed_files = collect_diff(&root, target)?;
    let adapters: [&dyn LanguageAdapter; 2] = [&TypeScriptAdapter, &PythonAdapter];

    let mut findings: Vec<SmellFinding> = Vec::new();
    let mut files_scanned = 0usize;

    for file in &changed_files {
        if file.status == FileStatus::Deleted
            || file.is_binary
            || Language::is_type_stub(&file.path)
            || file.hunks.is_empty()
        {
            continue;
        }
        let Some(language) = Language::from_path(&file.path) else {
            continue;
        };
        let Some(adapter) = adapters.iter().copied().find(|a| a.supports(language)) else {
            continue;
        };

        let source = read_target_bytes(&root, target, &file.path)?;
        let line_index = LineIndex::new(&source);
        let changed_spans = line_index.hunks_to_byte_spans(&file.hunks);

        // Note: pure-deletion hunks in test files have empty `changed_spans` but non-empty `hunks`
        // (`deleted_lines`), which `RemovedAssertionInRefactor` inspects directly.
        if changed_spans.is_empty() && !Language::is_test_file(&file.path) {
            continue;
        }

        let ctx = FileSmellContext {
            path: &file.path,
            language,
            source: &source,
            line_index: &line_index,
            hunks: &file.hunks,
            changed_spans: &changed_spans,
        };
        files_scanned += 1;
        findings.extend(adapter.scan_smells(&ctx)?);
    }

    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.column.cmp(&b.column))
            .then_with(|| a.kind.cmp(&b.kind))
    });
    findings.dedup();

    Ok(SmellScanReport {
        target: target.clone(),
        elapsed_ms: started.elapsed().as_millis() as u64,
        files_scanned,
        findings,
    })
}

/// Run the full M2 diff-scoped mutation engine (with optional embedded M1 smell scan)
/// inside isolated Strategy A shadow workspaces. Strictly zero-write on `repo_path`.
pub fn run_diff_mutations(
    repo_path: &Path,
    target: &DiffTarget,
    selection: &SelectionConfig,
    isolation: &IsolationPolicy,
    spec_ref: Option<String>,
    include_smells: bool,
) -> Result<MutationRunReport> {
    let root = repo_root(repo_path)?;
    let smells = if include_smells {
        scan_diff_smells(&root, target)?.findings
    } else {
        Vec::new()
    };

    let built = build_mutation_plan_and_overlays(&root, target, selection)?;

    let runners: [&dyn TestRunner; 3] = [&VitestRunner, &JestRunner, &PytestRunner];
    let engine_cfg = MutationEngineConfig {
        isolation: isolation.clone(),
        spec_ref,
        smells,
    };

    let report = run_mutation_plan(
        &root,
        target,
        built.plan,
        &built.overlays,
        &runners,
        &engine_cfg,
    )?;
    Ok(report)
}

/// CLI-backed `McpBackend` powering `proofdiff mcp` for coding agents.
pub struct CliMcpBackend {
    default_repo: PathBuf,
}

impl CliMcpBackend {
    pub fn new(default_repo: PathBuf) -> Self {
        Self { default_repo }
    }
}

impl McpBackend for CliMcpBackend {
    fn scan_diff_smells(&self, req: ScanDiffSmellsRequest) -> Result<SmellScanReport, String> {
        let repo = req.repo_path.as_deref().unwrap_or(&self.default_repo);
        scan_diff_smells(repo, &req.target).map_err(|e| format!("{e:#}"))
    }

    fn mutate_diff(&self, req: MutateDiffRequest) -> Result<MutationRunReport, String> {
        let repo = req.repo_path.as_deref().unwrap_or(&self.default_repo);
        let selection = SelectionConfig {
            max_mutants: req.max_mutants.unwrap_or(24).clamp(1, 200),
        };
        let isolation = IsolationPolicy::default();
        run_diff_mutations(
            repo,
            &req.target,
            &selection,
            &isolation,
            req.spec_ref,
            true,
        )
        .map_err(|e| format!("{e:#}"))
    }
}

struct BuiltPlan {
    changed_files_count: usize,
    analyzed_files_count: usize,
    plan: MutationPlan,
    overlays: BTreeMap<PathBuf, Vec<u8>>,
}

fn build_mutation_plan_and_overlays(
    root: &Path,
    target: &DiffTarget,
    config: &SelectionConfig,
) -> Result<BuiltPlan> {
    let changed_files = collect_diff(root, target)?;
    let changed_files_count = changed_files.len();
    let adapters: [&dyn LanguageAdapter; 2] = [&TypeScriptAdapter, &PythonAdapter];

    let mut all_candidates = Vec::new();
    let mut all_filtered_skips = Vec::new();
    let mut skipped_files = Vec::new();
    let mut overlays: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    let mut analyzed_files_count = 0usize;

    for file in &changed_files {
        if file.status == FileStatus::Deleted {
            skipped_files.push(SkippedFile {
                path: file.path.clone(),
                reason: "deleted file".into(),
            });
            continue;
        }
        if file.is_binary {
            skipped_files.push(SkippedFile {
                path: file.path.clone(),
                reason: "binary file".into(),
            });
            continue;
        }

        // Capture exact target-consistent bytes for ALL changed non-binary files (including test files)
        // so `--staged` / `--base` shadow mirrors match the diffed revision exactly.
        let target_bytes = read_target_bytes(root, target, &file.path)?;
        overlays.insert(file.path.clone(), target_bytes.clone());

        if Language::is_type_stub(&file.path) {
            skipped_files.push(SkippedFile {
                path: file.path.clone(),
                reason: "type declaration stub".into(),
            });
            continue;
        }
        if Language::is_test_file(&file.path) {
            skipped_files.push(SkippedFile {
                path: file.path.clone(),
                reason: "test file (scanned by M1 smell scanner, not mutated)".into(),
            });
            continue;
        }
        let Some(language) = Language::from_path(&file.path) else {
            skipped_files.push(SkippedFile {
                path: file.path.clone(),
                reason: "unsupported extension in v0.1".into(),
            });
            continue;
        };
        let Some(adapter) = adapters.iter().copied().find(|a| a.supports(language)) else {
            skipped_files.push(SkippedFile {
                path: file.path.clone(),
                reason: "no adapter registered".into(),
            });
            continue;
        };

        let has_added_lines = file.hunks.iter().any(|h| h.new_span.is_some());
        if !has_added_lines {
            skipped_files.push(SkippedFile {
                path: file.path.clone(),
                reason: "no added/modified lines (pure rename or pure deletion)".into(),
            });
            continue;
        }

        let line_index = LineIndex::new(&target_bytes);
        let changed_spans = line_index.hunks_to_byte_spans(&file.hunks);
        if changed_spans.is_empty() {
            continue;
        }

        let ctx = FileMutationContext {
            path: &file.path,
            language,
            source: &target_bytes,
            line_index: &line_index,
            changed_spans: &changed_spans,
        };
        let generated = adapter.generate_mutants(&ctx)?;
        analyzed_files_count += 1;
        all_candidates.extend(generated.candidates);
        all_filtered_skips.extend(generated.filtered_skips);
    }

    let plan = select_mutants(all_candidates, config, skipped_files, all_filtered_skips);
    Ok(BuiltPlan {
        changed_files_count,
        analyzed_files_count,
        plan,
        overlays,
    })
}

/// Format a clean, colored terminal summary of the M0 mutation plan.
pub fn format_plan_terminal(report: &PlanReport, show_filtered: bool) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} {} ({} ms)\n",
        "ProofDiff".bold().cyan(),
        "Diff-Scoped Mutation Plan".bold(),
        report.elapsed_ms
    ));
    out.push_str(&format!(
        "Files: {} changed, {} analyzed, {} skipped | Candidates: {} -> {} selected ({} subsumed, {} filtered equiv, {} capped)\n\n",
        report.changed_files_count,
        report.analyzed_files_count,
        report.plan.skipped_files.len(),
        report.plan.total_candidates,
        report.plan.selected.len().to_string().bold().green(),
        report.plan.subsumed_count,
        report.plan.filtered_equivalent,
        report.plan.dropped_by_cap,
    ));

    if report.plan.selected.is_empty() {
        out.push_str("No high-signal diff-scoped mutants found.\n");
    } else {
        for m in &report.plan.selected {
            let tier_label = format_tier(m.tier);
            out.push_str(&format!(
                "  {} [{} {:>3}] {:<10} {}:{}  `{}` -> `{}`\n      {}\n",
                m.id.bold(),
                tier_label,
                m.score,
                m.mutator.code().cyan(),
                m.file.display(),
                m.line,
                m.original.replace('\n', " "),
                m.replacement.replace('\n', " "),
                m.rationale.dimmed(),
            ));
        }
    }

    if show_filtered && !report.plan.filtered_skips.is_empty() {
        out.push_str(&format!("\n{}\n", "Filtered Anti-Equivalent Skips:".bold()));
        for skip in &report.plan.filtered_skips {
            out.push_str(&format!(
                "  - {}:{} [{}] {}\n",
                skip.file.display(),
                skip.line,
                skip.rule.yellow(),
                skip.snippet.dimmed(),
            ));
        }
    }

    out.push_str(&format!(
        "\n{}: {}\n",
        report.disclosure.title.bold(),
        report.disclosure.statement.dimmed()
    ));

    out
}

/// Format a clean, colored terminal summary of the M1 AI Test Smell scan.
pub fn format_smells_terminal(report: &SmellScanReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} {} ({} ms, {} files scanned)\n",
        "ProofDiff".bold().cyan(),
        "AI Test Smell & Slop Scan".bold(),
        report.elapsed_ms,
        report.files_scanned,
    ));

    if report.findings.is_empty() {
        out.push_str(&format!(
            "{}\n",
            "No test smells or diff slop detected.".green().bold()
        ));
        return out;
    }

    out.push_str(&format!(
        "Findings: {}\n\n",
        report.findings.len().to_string().red().bold()
    ));
    for f in &report.findings {
        let sev = match f.severity {
            SmellSeverity::High => "HIGH".red().bold().to_string(),
            SmellSeverity::Warning => "WARN".yellow().bold().to_string(),
            SmellSeverity::Info => "INFO".blue().bold().to_string(),
        };
        out.push_str(&format!(
            "  [{}] {:<24} {}:{}:{}\n      {}\n      {}\n",
            sev,
            f.kind.code().cyan(),
            f.file.display(),
            f.line,
            f.column,
            f.message,
            f.snippet.dimmed(),
        ));
    }
    out
}

/// Format a rich, colored terminal report of the M2 diff-scoped mutation run.
pub fn format_run_terminal(report: &MutationRunReport) -> String {
    let mut out = String::new();
    let score_str = match report.diff_mutation_score_pct {
        Some(pct) if pct >= 80.0 => format!("{pct:.1}%").green().bold().to_string(),
        Some(pct) if pct >= 60.0 => format!("{pct:.1}%").yellow().bold().to_string(),
        Some(pct) => format!("{pct:.1}%").red().bold().to_string(),
        None => "N/A".dimmed().bold().to_string(),
    };
    let runners = if report.runners_used.is_empty() {
        "none".to_string()
    } else {
        report.runners_used.join(", ")
    };

    out.push_str(&format!(
        "{} {} ({} ms | runners: {})\n",
        "ProofDiff".bold().cyan(),
        "Diff-Scoped Mutation Report".bold(),
        report.elapsed_ms,
        runners
    ));
    out.push_str(&format!(
        "Diff Mutation Score: {}  |  {} killed, {} survived, {} timeout, {} compile_err, {} no_cov\n",
        score_str,
        report.killed.to_string().green().bold(),
        if report.survived > 0 {
            report.survived.to_string().red().bold().to_string()
        } else {
            report.survived.to_string().green().bold().to_string()
        },
        report.timeout.to_string().yellow(),
        report.compile_error.to_string().dimmed(),
        report.no_coverage.to_string().dimmed(),
    ));
    out.push_str(&format!(
        "Blast Radius: {} source file(s), {} affected test file(s), {} P0 guard(s) ({} surviving)\n",
        report.blast_radius.changed_source_files,
        report.blast_radius.affected_test_files,
        report.blast_radius.p0_guard_mutants,
        report.blast_radius.surviving_p0_mutants,
    ));

    if !report.smells.is_empty() {
        out.push_str(&format!(
            "\n{} ({}):\n",
            "AI Test Smells Detected".yellow().bold(),
            report.smells.len()
        ));
        for f in &report.smells {
            out.push_str(&format!(
                "  - [{}] {}:{}: {} — {}\n",
                f.kind.code().yellow(),
                f.file.display(),
                f.line,
                f.message,
                f.snippet.dimmed()
            ));
        }
    }

    let survivors: Vec<_> = report
        .results
        .iter()
        .filter(|r| r.status == MutantStatus::Survived)
        .collect();
    if survivors.is_empty() {
        out.push_str(&format!(
            "\n{}\n",
            "All scored mutants were killed or timed out!"
                .green()
                .bold()
        ));
    } else {
        out.push_str(&format!(
            "\n{} ({}):\n",
            "Surviving Mutants (Actionable Regression Gaps)"
                .red()
                .bold(),
            survivors.len()
        ));
        for r in survivors {
            let m = &r.mutant;
            out.push_str(&format!(
                "  {} [{}] {:<10} {}:{}  `{}` -> `{}` ({} ms)\n      Why: {}\n",
                m.id.red().bold(),
                format_tier(m.tier),
                m.mutator.code().cyan(),
                m.file.display(),
                m.line,
                m.original.replace('\n', " "),
                m.replacement.replace('\n', " "),
                r.duration_ms,
                m.rationale.dimmed(),
            ));
        }
    }

    let no_cov: Vec<_> = report
        .results
        .iter()
        .filter(|r| r.status == MutantStatus::NoCoverage)
        .collect();
    if !no_cov.is_empty() {
        out.push_str(&format!(
            "\n{} ({} mutant(s) had no mapped test file)\n",
            "Uncovered Diff Mutants:".yellow().bold(),
            no_cov.len()
        ));
    }

    out.push_str(&format!(
        "\n{}: {}\n",
        report.disclosure.title.bold(),
        report.disclosure.statement.dimmed()
    ));

    out
}

fn format_tier(tier: PriorityTier) -> String {
    match tier {
        PriorityTier::P0 => tier.as_str().red().bold().to_string(),
        PriorityTier::P1 => tier.as_str().yellow().bold().to_string(),
        PriorityTier::P2 => tier.as_str().blue().bold().to_string(),
    }
}
