use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use proofdiff_cli::{
    CliMcpBackend, format_plan_terminal, format_run_terminal, format_smells_terminal,
    plan_diff_mutations, run_diff_mutations, scan_diff_smells,
};
use proofdiff_core::{DiffTarget, IsolationPolicy, SelectionConfig, SmellSeverity};
use proofdiff_mcp::{MCP_TOOLS, render_pr_proof_card, serve_stdio};
use std::fs;
use std::io;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "proofdiff",
    version,
    about = "Deterministic diff-scoped mutation testing & AI test-smell scanner"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Plan diff-scoped high-signal mutations without executing tests
    Plan {
        /// Repository path (defaults to current working directory)
        #[arg(long, default_value = ".")]
        repo: PathBuf,

        /// Inspect staged index changes (`git diff --cached`)
        #[arg(long, conflicts_with = "base")]
        staged: bool,

        /// Inspect merge-base diff `<ref>...HEAD` (ideal for PRs/CI)
        #[arg(long, conflicts_with = "staged")]
        base: Option<String>,

        /// Maximum number of high-signal mutants to select (recommended: 15-30)
        #[arg(long, default_value_t = 24)]
        max_mutants: usize,

        /// Emit deterministic machine-readable JSON output
        #[arg(long)]
        json: bool,

        /// Include anti-equivalent / noise nodes filtered out by AST guards
        #[arg(long)]
        show_filtered: bool,
    },

    /// Scan diff for AI test smells & coverage theater in <100ms
    Scan {
        /// Repository path (defaults to current working directory)
        #[arg(long, default_value = ".")]
        repo: PathBuf,

        /// Inspect staged index changes (`git diff --cached`)
        #[arg(long, conflicts_with = "base")]
        staged: bool,

        /// Inspect merge-base diff `<ref>...HEAD`
        #[arg(long, conflicts_with = "staged")]
        base: Option<String>,

        /// Emit deterministic machine-readable JSON output
        #[arg(long)]
        json: bool,

        /// Exit with non-zero status if any HIGH severity smell is detected
        #[arg(long)]
        fail_on_smells: bool,
    },

    /// Execute diff-scoped mutation testing in isolated shadow workspaces
    Run {
        /// Repository path (defaults to current working directory)
        #[arg(long, default_value = ".")]
        repo: PathBuf,

        /// Inspect staged index changes (`git diff --cached`)
        #[arg(long, conflicts_with = "base")]
        staged: bool,

        /// Inspect merge-base diff `<ref>...HEAD` (ideal for PRs/CI)
        #[arg(long, conflicts_with = "staged")]
        base: Option<String>,

        /// Maximum number of high-signal mutants to select (recommended: 15-30)
        #[arg(long, default_value_t = 24)]
        max_mutants: usize,

        /// Maximum parallel worker shadow workspaces (default: 4)
        #[arg(long, default_value_t = 4)]
        workers: usize,

        /// Minimum per-mutant timeout floor in milliseconds (default: 5000)
        #[arg(long, default_value_t = 5_000)]
        min_timeout_ms: u64,

        /// Optional Issue/Spec reference included in the Anti-Misguidance section
        #[arg(long)]
        spec_ref: Option<String>,

        /// Skip the <100ms M1 AI Test Smell scan
        #[arg(long)]
        no_smells: bool,

        /// Print machine-readable JSON report to stdout
        #[arg(long, conflicts_with = "proof_card")]
        json: bool,

        /// Print GitHub PR Proof Card Markdown to stdout
        #[arg(long, conflicts_with = "json")]
        proof_card: bool,

        /// Write JSON report to a file path (used by GitHub Action)
        #[arg(long)]
        json_out: Option<PathBuf>,

        /// Write GitHub PR Proof Card Markdown to a file path (used by GitHub Action)
        #[arg(long)]
        proof_card_out: Option<PathBuf>,

        /// Fail with non-zero exit if Diff Mutation Score is below this percentage (0..=100)
        #[arg(long)]
        fail_under: Option<f64>,
    },

    /// Start the MCP JSON-RPC 2.0 stdio server (`scan_diff_smells`, `mutate_diff`)
    Mcp {
        /// Default repository path when MCP tool requests omit `repo_path`
        #[arg(long, default_value = ".")]
        repo: PathBuf,

        /// Print registered MCP tool contracts and exit
        #[arg(long)]
        list_tools: bool,
    },
}

fn resolve_target(staged: bool, base: Option<String>) -> DiffTarget {
    if staged {
        DiffTarget::Staged
    } else if let Some(base_ref) = base {
        DiffTarget::BaseRef { base: base_ref }
    } else {
        DiffTarget::WorkingTree
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Plan {
            repo,
            staged,
            base,
            max_mutants,
            json,
            show_filtered,
        } => {
            if max_mutants == 0 || max_mutants > 200 {
                bail!("--max-mutants must be between 1 and 200");
            }
            let target = resolve_target(staged, base);
            let config = SelectionConfig { max_mutants };
            let report = plan_diff_mutations(&repo, &target, &config)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_plan_terminal(&report, show_filtered));
            }
            Ok(())
        }
        Commands::Scan {
            repo,
            staged,
            base,
            json,
            fail_on_smells,
        } => {
            let target = resolve_target(staged, base);
            let report = scan_diff_smells(&repo, &target)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_smells_terminal(&report));
            }
            if fail_on_smells
                && report
                    .findings
                    .iter()
                    .any(|f| f.severity == SmellSeverity::High)
            {
                bail!(
                    "high-severity AI test smells detected ({} finding(s))",
                    report.findings.len()
                );
            }
            Ok(())
        }
        Commands::Run {
            repo,
            staged,
            base,
            max_mutants,
            workers,
            min_timeout_ms,
            spec_ref,
            no_smells,
            json,
            proof_card,
            json_out,
            proof_card_out,
            fail_under,
        } => {
            if max_mutants == 0 || max_mutants > 200 {
                bail!("--max-mutants must be between 1 and 200");
            }
            if workers == 0 || workers > 16 {
                bail!("--workers must be between 1 and 16");
            }
            if let Some(min_pct) = fail_under
                && (!min_pct.is_finite() || !(0.0..=100.0).contains(&min_pct))
            {
                bail!("--fail-under must be between 0 and 100");
            }

            let target = resolve_target(staged, base);
            let selection = SelectionConfig { max_mutants };
            let isolation = IsolationPolicy {
                max_workers: workers,
                min_timeout_ms,
                ..IsolationPolicy::default()
            };

            let report =
                run_diff_mutations(&repo, &target, &selection, &isolation, spec_ref, !no_smells)?;

            if let Some(path) = json_out {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, serde_json::to_string_pretty(&report)?)?;
            }
            if let Some(path) = proof_card_out {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, render_pr_proof_card(&report))?;
            }

            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if proof_card {
                print!("{}", render_pr_proof_card(&report));
            } else {
                print!("{}", format_run_terminal(&report));
            }

            if let Some(threshold) = fail_under
                && let Some(score) = report.diff_mutation_score_pct
                && score < threshold
            {
                bail!(
                    "Diff Mutation Score {score:.1}% is below --fail-under threshold {threshold:.1}%"
                );
            }
            Ok(())
        }
        Commands::Mcp { repo, list_tools } => {
            if list_tools {
                println!("{}", serde_json::to_string_pretty(MCP_TOOLS)?);
                return Ok(());
            }
            let backend = CliMcpBackend::new(repo);
            let stdin = io::stdin();
            let stdout = io::stdout();
            serve_stdio(stdin.lock(), stdout.lock(), &backend)?;
            Ok(())
        }
    }
}
