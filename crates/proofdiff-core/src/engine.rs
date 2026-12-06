//! Parallel diff-scoped mutation execution orchestrator built on `ShadowPool`.

use crate::diff::DiffTarget;
use crate::error::CoreError;
use crate::mutator::PriorityTier;
use crate::report::{
    BlastRadius, IsolationPolicy, MutantExecutionResult, MutationRunReport, ReportDisclosure,
    SpecCheckSection,
};
use crate::select::MutationPlan;
use crate::shadow::ShadowPool;
use crate::traits::{MutantStatus, ShadowRunContext, SmellFinding, TestRunner};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Configuration for executing a planned set of diff-scoped mutations.
#[derive(Debug, Clone, Default)]
pub struct MutationEngineConfig {
    pub isolation: IsolationPolicy,
    pub spec_ref: Option<String>,
    pub smells: Vec<SmellFinding>,
}

/// Execute a deterministic `MutationPlan` across isolated parallel shadow workspaces.
///
/// - `target_overlays`: exact target-consistent file bytes for every changed file (`disk`, index, or `HEAD`)
/// - `runners`: detected `TestRunner`s (e.g. Vitest, Jest, Pytest)
///
/// Guarantees:
/// - Zero writes to `orig_root`.
/// - Baseline tests are timed and verified on unmutated shadow before mutating.
/// - Per-mutant timeout is `max(policy.min_timeout_ms, 3 * baseline_ms)`.
/// - Mutants with 0 mapped tests are reported as `NoCoverage` without spawning a runner.
/// - `CompileError` and `NoCoverage` are excluded from the mutation score denominator.
pub fn run_mutation_plan(
    orig_root: &Path,
    target: &DiffTarget,
    plan: MutationPlan,
    target_overlays: &BTreeMap<PathBuf, Vec<u8>>,
    runners: &[&dyn TestRunner],
    config: &MutationEngineConfig,
) -> Result<MutationRunReport, CoreError> {
    let started = Instant::now();
    let canonical_orig = orig_root.canonicalize()?;

    // 1. Collect unique source files touched by selected mutants.
    let changed_sources: BTreeSet<PathBuf> = plan.selected.iter().map(|m| m.file.clone()).collect();
    let p0_guard_mutants = plan
        .selected
        .iter()
        .filter(|m| m.tier == PriorityTier::P0)
        .count();

    // 2. For each selected mutant's file, choose a detected runner preserving caller priority
    //    order (e.g. Vitest before Jest in migrated TS repos).
    let active_runners: Vec<&dyn TestRunner> = runners
        .iter()
        .copied()
        .filter(|r| r.detect(&canonical_orig))
        .collect();

    // Map each file -> (runner_idx, affected_tests).
    let mut file_dispatch: BTreeMap<PathBuf, (usize, Vec<PathBuf>)> = BTreeMap::new();
    let mut all_affected_tests: BTreeSet<PathBuf> = BTreeSet::new();
    let mut used_runner_indices: BTreeSet<usize> = BTreeSet::new();

    for m in &plan.selected {
        if file_dispatch.contains_key(&m.file) {
            continue;
        }
        for (r_idx, runner) in active_runners.iter().enumerate() {
            if !runner.supports(m.language) {
                continue;
            }
            let mapped =
                runner.map_affected_tests(&canonical_orig, std::slice::from_ref(&m.file))?;
            if !mapped.is_empty() {
                for t in &mapped {
                    all_affected_tests.insert(t.clone());
                }
                used_runner_indices.insert(r_idx);
                file_dispatch.insert(m.file.clone(), (r_idx, mapped));
                break;
            }
        }
    }

    let runners_used: Vec<String> = used_runner_indices
        .iter()
        .map(|&idx| active_runners[idx].name().to_string())
        .collect();

    // Fast path: no mutants or no mapped tests -> no need to materialize shadow pool.
    if plan.selected.is_empty() || used_runner_indices.is_empty() {
        let results: Vec<MutantExecutionResult> = plan
            .selected
            .iter()
            .cloned()
            .map(|m| MutantExecutionResult {
                mutant: m,
                status: MutantStatus::NoCoverage,
                duration_ms: 0,
                tests_run: Vec::new(),
                detail: "No affected test file mapped for this module".into(),
            })
            .collect();
        let no_coverage = results.len();
        return Ok(MutationRunReport {
            target: target.clone(),
            runners_used,
            baseline_ms: 0,
            timeout_ms: config.isolation.min_timeout_ms,
            elapsed_ms: started.elapsed().as_millis() as u64,
            diff_mutation_score_pct: None,
            killed: 0,
            survived: 0,
            timeout: 0,
            compile_error: 0,
            no_coverage,
            plan,
            results,
            smells: config.smells.clone(),
            blast_radius: BlastRadius {
                changed_source_files: changed_sources.len(),
                affected_test_files: 0,
                affected_tests: Vec::new(),
                p0_guard_mutants,
                surviving_p0_mutants: 0,
            },
            disclosure: ReportDisclosure::default(),
            spec_check: SpecCheckSection {
                spec_ref: config.spec_ref.clone(),
                criteria: Vec::new(),
            },
        });
    }

    // 3. Determine optimal worker count K = min(max_workers, nproc, runnable_mutants).
    let runnable_count = plan
        .selected
        .iter()
        .filter(|m| file_dispatch.contains_key(&m.file))
        .count();
    let nproc = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    let worker_count = config
        .isolation
        .max_workers
        .min(nproc)
        .min(runnable_count.max(1))
        .max(1);

    let pool = ShadowPool::create(
        &canonical_orig,
        target_overlays,
        worker_count,
        &config.isolation,
    )?;

    // 4. Baseline verification & timing on unmutated worker 0 per used runner.
    let mut max_baseline_ms = 0u64;
    let mut uncovered_runners: BTreeSet<usize> = BTreeSet::new();
    let baseline_timeout = Duration::from_millis(config.isolation.min_timeout_ms.max(30_000));
    for &r_idx in &used_runner_indices {
        let runner = active_runners[r_idx];
        let mut runner_tests: BTreeSet<PathBuf> = BTreeSet::new();
        for (mapped_r, tests) in file_dispatch.values() {
            if *mapped_r == r_idx {
                for t in tests {
                    runner_tests.insert(t.clone());
                }
            }
        }
        let test_vec: Vec<PathBuf> = runner_tests.into_iter().collect();
        let ctx = ShadowRunContext {
            orig_root: &canonical_orig,
            shadow_root: pool.workers()[0].path(),
            tests: &test_vec,
            timeout: baseline_timeout,
            kill_grace_ms: config.isolation.kill_grace_ms,
            active_pgids: pool.active_pgids(),
        };
        let outcome = runner.run_tests(&ctx)?;
        match outcome.status {
            MutantStatus::Survived => {
                // `Survived` means tests exited 0 (passed) on the unmutated code.
                max_baseline_ms = max_baseline_ms.max(outcome.duration_ms);
            }
            MutantStatus::NoCoverage => {
                // Runner collected 0 tests (e.g. pytest exit code 5); degrade cleanly to NoCoverage.
                uncovered_runners.insert(r_idx);
            }
            _ => {
                return Err(CoreError::BaselineTestsFailed {
                    runner: runner.name().to_string(),
                    summary: outcome.summary,
                });
            }
        }
    }
    if !uncovered_runners.is_empty() {
        file_dispatch.retain(|_, (r_idx, _)| !uncovered_runners.contains(r_idx));
    }

    let timeout_ms = config
        .isolation
        .min_timeout_ms
        .max(max_baseline_ms.saturating_mul(3));
    let per_mutant_timeout = Duration::from_millis(timeout_ms);

    // 5. Execute all mutants in parallel across K dedicated worker shadow directories.
    let total = plan.selected.len();
    let slots: Vec<Mutex<Option<MutantExecutionResult>>> =
        (0..total).map(|_| Mutex::new(None)).collect();
    let next_idx = AtomicUsize::new(0);
    let first_error: Mutex<Option<CoreError>> = Mutex::new(None);

    std::thread::scope(|scope| {
        for worker in pool.workers() {
            let slots_ref = &slots;
            let next_ref = &next_idx;
            let err_ref = &first_error;
            let plan_ref = &plan;
            let dispatch_ref = &file_dispatch;
            let runners_ref = &active_runners;
            let orig_ref = &canonical_orig;
            let overlays_ref = target_overlays;
            let pgids_ref = pool.active_pgids();
            let kill_grace_ms = config.isolation.kill_grace_ms;

            scope.spawn(move || {
                loop {
                    if pgids_ref.is_cancelled() || err_ref.lock().is_ok_and(|g| g.is_some()) {
                        break;
                    }
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= total {
                        break;
                    }
                    let mutant = &plan_ref.selected[idx];
                    let res = match dispatch_ref.get(&mutant.file) {
                        None => Ok(MutantExecutionResult {
                            mutant: mutant.clone(),
                            status: MutantStatus::NoCoverage,
                            duration_ms: 0,
                            tests_run: Vec::new(),
                            detail: "No affected test file mapped for this module".into(),
                        }),
                        Some((r_idx, tests)) => {
                            let runner = runners_ref[*r_idx];
                            let orig_bytes_res: Result<Vec<u8>, CoreError> = if let Some(b) =
                                overlays_ref.get(&mutant.file)
                            {
                                Ok(b.clone())
                            } else {
                                std::fs::read(orig_ref.join(&mutant.file)).map_err(CoreError::Io)
                            };
                            orig_bytes_res.and_then(|orig_bytes| {
                                worker.with_mutant(mutant, &orig_bytes, |shadow_path| {
                                    let ctx = ShadowRunContext {
                                        orig_root: orig_ref,
                                        shadow_root: shadow_path,
                                        tests,
                                        timeout: per_mutant_timeout,
                                        kill_grace_ms,
                                        active_pgids: pgids_ref,
                                    };
                                    let outcome = runner.run_tests(&ctx)?;
                                    Ok(MutantExecutionResult {
                                        mutant: mutant.clone(),
                                        status: outcome.status,
                                        duration_ms: outcome.duration_ms,
                                        tests_run: tests.clone(),
                                        detail: outcome.summary,
                                    })
                                })
                            })
                        }
                    };

                    match res {
                        Ok(exec_res) => {
                            if let Ok(mut slot) = slots_ref[idx].lock() {
                                *slot = Some(exec_res);
                            }
                        }
                        Err(err) => {
                            if let Ok(mut e) = err_ref.lock()
                                && e.is_none()
                            {
                                *e = Some(err);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });

    if let Ok(mut err_guard) = first_error.lock()
        && let Some(err) = err_guard.take()
    {
        return Err(err);
    }
    if pool.active_pgids().is_cancelled() {
        return Err(CoreError::Cancelled);
    }

    // 6. Reassemble deterministic M01..Mn order & compute score.
    let mut results = Vec::with_capacity(total);
    let (mut killed, mut survived, mut timeout, mut compile_error, mut no_coverage) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut surviving_p0_mutants = 0usize;

    for slot in slots {
        if let Some(res) = slot.into_inner().ok().flatten() {
            match res.status {
                MutantStatus::Killed => killed += 1,
                MutantStatus::Survived => {
                    survived += 1;
                    if res.mutant.tier == PriorityTier::P0 {
                        surviving_p0_mutants += 1;
                    }
                }
                MutantStatus::Timeout => timeout += 1,
                MutantStatus::CompileError => compile_error += 1,
                MutantStatus::NoCoverage => no_coverage += 1,
            }
            results.push(res);
        }
    }

    // Timeout counts as detected (killed-equivalent) or separate? Standard mutation testing
    // scores `(killed + timeout) / (killed + survived + timeout)` while surfacing `timeout` explicitly.
    let scored_total = killed + survived + timeout;
    let diff_mutation_score_pct = if scored_total == 0 {
        None
    } else {
        let pct = ((killed + timeout) as f64 / scored_total as f64) * 100.0;
        Some((pct * 10.0).round() / 10.0)
    };

    let affected_tests: Vec<PathBuf> = all_affected_tests.into_iter().collect();

    Ok(MutationRunReport {
        target: target.clone(),
        runners_used,
        baseline_ms: max_baseline_ms,
        timeout_ms,
        elapsed_ms: started.elapsed().as_millis() as u64,
        diff_mutation_score_pct,
        killed,
        survived,
        timeout,
        compile_error,
        no_coverage,
        plan,
        results,
        smells: config.smells.clone(),
        blast_radius: BlastRadius {
            changed_source_files: changed_sources.len(),
            affected_test_files: affected_tests.len(),
            affected_tests,
            p0_guard_mutants,
            surviving_p0_mutants,
        },
        disclosure: ReportDisclosure::default(),
        spec_check: SpecCheckSection {
            spec_ref: config.spec_ref.clone(),
            criteria: Vec::new(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language::Language;
    use crate::mutator::{Mutant, MutatorCategory, MutatorId};
    use crate::traits::TestRunOutcome;
    use std::sync::atomic::AtomicBool;
    use tempfile::TempDir;

    struct SlowBaselineMockRunner {
        baseline_ms: u64,
        cancel_after_baseline: bool,
        saw_baseline: AtomicBool,
    }

    impl TestRunner for SlowBaselineMockRunner {
        fn name(&self) -> &'static str {
            "mock-ts"
        }
        fn supports(&self, lang: Language) -> bool {
            lang == Language::TypeScript
        }
        fn detect(&self, _repo_root: &Path) -> bool {
            true
        }
        fn map_affected_tests(
            &self,
            _repo_root: &Path,
            _changed_files: &[PathBuf],
        ) -> Result<Vec<PathBuf>, CoreError> {
            Ok(vec![PathBuf::from("src/a.test.ts")])
        }
        fn run_tests(&self, ctx: &ShadowRunContext<'_>) -> Result<TestRunOutcome, CoreError> {
            let is_baseline = !self.saw_baseline.swap(true, Ordering::SeqCst);
            if is_baseline {
                if self.cancel_after_baseline {
                    ctx.active_pgids.cancel();
                }
                Ok(TestRunOutcome {
                    status: MutantStatus::Survived,
                    duration_ms: self.baseline_ms,
                    exit_code: Some(0),
                    summary: "baseline ok".into(),
                })
            } else {
                Ok(TestRunOutcome {
                    status: MutantStatus::Killed,
                    duration_ms: 10,
                    exit_code: Some(1),
                    summary: "killed".into(),
                })
            }
        }
    }

    fn make_plan_and_repo() -> (TempDir, MutationPlan, BTreeMap<PathBuf, Vec<u8>>) {
        let tmp = TempDir::new().unwrap();
        let src = b"export const f = (x: number) => x >= 1;\n";
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/a.ts"), src).unwrap();
        let mutant = Mutant {
            id: "M01".into(),
            fingerprint: "deadbeef".into(),
            file: PathBuf::from("src/a.ts"),
            language: Language::TypeScript,
            hunk_id: 0,
            mutator: MutatorId::Boundary,
            category: MutatorCategory::Boundary,
            tier: PriorityTier::P1,
            score: 200,
            edit_start: 34,
            edit_end: 36,
            line: 1,
            column: 35,
            end_line: 1,
            original: ">=".into(),
            replacement: ">".into(),
            rationale: "flip".into(),
        };
        let plan = MutationPlan {
            selected: vec![mutant],
            total_candidates: 1,
            subsumed_count: 0,
            filtered_equivalent: 0,
            dropped_by_cap: 0,
            skipped_files: Vec::new(),
            filtered_skips: Vec::new(),
        };
        let mut overlays = BTreeMap::new();
        overlays.insert(PathBuf::from("src/a.ts"), src.to_vec());
        (tmp, plan, overlays)
    }

    #[test]
    fn scales_timeout_to_3x_baseline_and_propagates_mid_run_cancellation() {
        let (tmp, plan, overlays) = make_plan_and_repo();
        let runner = SlowBaselineMockRunner {
            baseline_ms: 2_500,
            cancel_after_baseline: false,
            saw_baseline: AtomicBool::new(false),
        };
        let cfg = MutationEngineConfig {
            isolation: IsolationPolicy {
                min_timeout_ms: 1_000,
                ..IsolationPolicy::default()
            },
            ..Default::default()
        };
        let report = run_mutation_plan(
            tmp.path(),
            &DiffTarget::WorkingTree,
            plan.clone(),
            &overlays,
            &[&runner],
            &cfg,
        )
        .unwrap();
        assert_eq!(
            report.timeout_ms, 7_500,
            "timeout must scale to 3 * baseline_ms"
        );
        assert_eq!(report.killed, 1);

        let cancel_runner = SlowBaselineMockRunner {
            baseline_ms: 50,
            cancel_after_baseline: true,
            saw_baseline: AtomicBool::new(false),
        };
        let err = run_mutation_plan(
            tmp.path(),
            &DiffTarget::WorkingTree,
            plan,
            &overlays,
            &[&cancel_runner],
            &cfg,
        )
        .unwrap_err();
        assert!(matches!(err, CoreError::Cancelled));
    }
}
