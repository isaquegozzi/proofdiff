use crate::mutator::{Mutant, MutantCandidate, MutatorId, PriorityTier, compute_fingerprint};
use crate::traits::FilteredSkip;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;

/// Configuration controlling deterministic mutant selection and capping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionConfig {
    /// Maximum number of high-signal mutants to select across the diff (default: 24).
    pub max_mutants: usize,
}

impl Default for SelectionConfig {
    fn default() -> Self {
        Self { max_mutants: 24 }
    }
}

/// A diff-touched file skipped during planning, with an explicit reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedFile {
    pub path: PathBuf,
    pub reason: String,
}

/// Complete deterministic mutation plan produced before any test execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutationPlan {
    pub selected: Vec<Mutant>,
    pub total_candidates: usize,
    pub subsumed_count: usize,
    pub filtered_equivalent: usize,
    pub dropped_by_cap: usize,
    pub skipped_files: Vec<SkippedFile>,
    pub filtered_skips: Vec<FilteredSkip>,
}

/// Deterministically deduplicate, apply subsumption rules, prioritize, and round-robin cap
/// mutant candidates across changed files and hunks.
///
/// Invariants:
/// - Bit-for-bit identical output regardless of input vector order.
/// - Never starves a small changed file behind a massive newly added file.
/// - Drops subsumed `NEG_REMOVE` on direct `if` conditions and subsumed `RET_NULL` on returns
///   already covered by a P0/P1 mutant.
pub fn select_mutants(
    candidates: Vec<MutantCandidate>,
    config: &SelectionConfig,
    skipped_files: Vec<SkippedFile>,
    filtered_skips: Vec<FilteredSkip>,
) -> MutationPlan {
    let total_candidates = candidates.len();
    let filtered_equivalent = filtered_skips.len();

    // 1. Canonical deduplication on (file, edit_start, edit_end, replacement), keeping best score.
    let mut deduped_map: BTreeMap<(PathBuf, usize, usize, String), MutantCandidate> =
        BTreeMap::new();
    for cand in candidates {
        let key = (
            cand.file.clone(),
            cand.edit_start,
            cand.edit_end,
            cand.replacement.clone(),
        );
        match deduped_map.get(&key) {
            Some(existing) if candidate_rank_key(existing) >= candidate_rank_key(&cand) => {}
            _ => {
                deduped_map.insert(key, cand);
            }
        }
    }
    let deduped: Vec<MutantCandidate> = deduped_map.into_values().collect();

    // 2. Subsumption indices:
    //    (a) Exact condition spans already covered by CF_TRUE / CF_FALSE subsume NEG_REMOVE.
    //    (b) Return statements already covered by a P0/P1 mutant subsume RET_NULL on that return.
    let mut cf_spans: BTreeSet<(PathBuf, usize, usize)> = BTreeSet::new();
    let mut strong_returns: BTreeSet<(PathBuf, usize, usize)> = BTreeSet::new();
    for c in &deduped {
        if matches!(c.mutator, MutatorId::CfTrue | MutatorId::CfFalse) {
            cf_spans.insert((c.file.clone(), c.edit_start, c.edit_end));
        }
        if matches!(c.tier, PriorityTier::P0 | PriorityTier::P1)
            && let Some((r_start, r_end)) = c.enclosing_return
        {
            strong_returns.insert((c.file.clone(), r_start, r_end));
        }
    }

    let mut surviving = Vec::with_capacity(deduped.len());
    let mut subsumed_count = 0usize;
    for c in deduped {
        let is_subsumed_neg = c.mutator == MutatorId::NegRemove
            && cf_spans.contains(&(c.file.clone(), c.edit_start, c.edit_end));
        let is_subsumed_ret_null = c.mutator == MutatorId::RetNull
            && c.enclosing_return
                .is_some_and(|(rs, re)| strong_returns.contains(&(c.file.clone(), rs, re)));

        if is_subsumed_neg || is_subsumed_ret_null {
            subsumed_count += 1;
        } else {
            surviving.push(c);
        }
    }

    // 3. Bucket by Tier -> File -> Hunk for tier-stratified round-robin fairness.
    let mut chosen: Vec<MutantCandidate> =
        Vec::with_capacity(config.max_mutants.min(surviving.len()));
    let surviving_len = surviving.len();

    for tier in [PriorityTier::P0, PriorityTier::P1, PriorityTier::P2] {
        if chosen.len() >= config.max_mutants {
            break;
        }

        // BTreeMap guarantees lexicographic file ordering and ascending hunk_id ordering.
        let mut by_file: BTreeMap<PathBuf, BTreeMap<usize, Vec<MutantCandidate>>> = BTreeMap::new();
        for c in surviving.iter().filter(|c| c.tier == tier) {
            by_file
                .entry(c.file.clone())
                .or_default()
                .entry(c.hunk_id)
                .or_default()
                .push(c.clone());
        }

        // Sort candidates within each hunk deterministically.
        let mut file_queues: VecDeque<VecDeque<VecDeque<MutantCandidate>>> = VecDeque::new();
        for (_file, hunks) in by_file {
            let mut hunk_queues: VecDeque<VecDeque<MutantCandidate>> = VecDeque::new();
            for (_hunk_id, mut list) in hunks {
                list.sort_by(|a, b| {
                    b.guard_bonus
                        .cmp(&a.guard_bonus)
                        .then_with(|| a.edit_start.cmp(&b.edit_start))
                        .then_with(|| a.edit_end.cmp(&b.edit_end))
                        .then_with(|| a.mutator.cmp(&b.mutator))
                        .then_with(|| a.replacement.cmp(&b.replacement))
                });
                hunk_queues.push_back(VecDeque::from(list));
            }
            if !hunk_queues.is_empty() {
                file_queues.push_back(hunk_queues);
            }
        }

        // Round-robin across files, and within each file round-robin across hunks.
        while chosen.len() < config.max_mutants {
            let Some(mut hunk_queues) = file_queues.pop_front() else {
                break;
            };
            if let Some(mut hunk_queue) = hunk_queues.pop_front() {
                if let Some(cand) = hunk_queue.pop_front() {
                    chosen.push(cand);
                }
                if !hunk_queue.is_empty() {
                    hunk_queues.push_back(hunk_queue);
                }
            }
            if !hunk_queues.is_empty() {
                file_queues.push_back(hunk_queues);
            }
        }
    }

    let dropped_by_cap = surviving_len.saturating_sub(chosen.len());

    // 4. Final presentation order: highest priority first, then file & location, with stable IDs.
    chosen.sort_by(|a, b| {
        (b.tier.score() + b.guard_bonus)
            .cmp(&(a.tier.score() + a.guard_bonus))
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.edit_start.cmp(&b.edit_start))
            .then_with(|| a.mutator.cmp(&b.mutator))
            .then_with(|| a.replacement.cmp(&b.replacement))
    });

    let width = chosen.len().max(10).to_string().len();
    let selected = chosen
        .into_iter()
        .enumerate()
        .map(|(idx, c)| {
            let id = format!("M{:0width$}", idx + 1, width = width);
            let fingerprint = compute_fingerprint(
                &c.file,
                c.line,
                c.column,
                c.mutator,
                &c.original,
                &c.replacement,
            );
            let score = c.tier.score().saturating_add(c.guard_bonus);
            Mutant {
                id,
                fingerprint,
                file: c.file,
                language: c.language,
                hunk_id: c.hunk_id,
                mutator: c.mutator,
                category: c.mutator.category(),
                tier: c.tier,
                score,
                edit_start: c.edit_start,
                edit_end: c.edit_end,
                line: c.line,
                column: c.column,
                end_line: c.end_line,
                original: c.original,
                replacement: c.replacement,
                rationale: c.rationale,
            }
        })
        .collect();

    MutationPlan {
        selected,
        total_candidates,
        subsumed_count,
        filtered_equivalent,
        dropped_by_cap,
        skipped_files,
        filtered_skips,
    }
}

fn candidate_rank_key(c: &MutantCandidate) -> (u16, u16) {
    (c.tier.score(), c.guard_bonus)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::language::Language;

    fn make_cand(
        file: &str,
        hunk_id: usize,
        mutator: MutatorId,
        start: usize,
        end: usize,
        repl: &str,
    ) -> MutantCandidate {
        MutantCandidate {
            file: PathBuf::from(file),
            language: Language::TypeScript,
            hunk_id,
            mutator,
            tier: mutator.default_tier(),
            guard_bonus: 0,
            edit_start: start,
            edit_end: end,
            line: 1,
            column: start + 1,
            end_line: 1,
            original: "orig".into(),
            replacement: repl.into(),
            rationale: "test".into(),
            enclosing_return: None,
        }
    }

    #[test]
    fn round_robin_prevents_large_file_from_starving_small_file() {
        let mut cands = Vec::new();
        // 10 P1 candidates in big.ts
        for i in 0..10 {
            cands.push(make_cand(
                "src/big.ts",
                0,
                MutatorId::Boundary,
                i * 10,
                i * 10 + 2,
                "<=",
            ));
        }
        // 2 P1 candidates in small.ts
        cands.push(make_cand(
            "src/small.ts",
            0,
            MutatorId::Boundary,
            0,
            2,
            "<=",
        ));
        cands.push(make_cand(
            "src/small.ts",
            0,
            MutatorId::Boundary,
            10,
            12,
            ">=",
        ));

        let plan = select_mutants(cands, &SelectionConfig { max_mutants: 4 }, vec![], vec![]);
        assert_eq!(plan.selected.len(), 4);
        assert_eq!(plan.dropped_by_cap, 8);
        let small_count = plan
            .selected
            .iter()
            .filter(|m| m.file == std::path::Path::new("src/small.ts"))
            .count();
        assert_eq!(small_count, 2, "small file must get fair round-robin slots");
    }

    #[test]
    fn subsumes_neg_remove_and_ret_null_cleanly() {
        let mut ret_null = make_cand("src/a.ts", 0, MutatorId::RetNull, 0, 15, "return null");
        ret_null.enclosing_return = Some((0, 15));
        let mut inner_eq = make_cand("src/a.ts", 0, MutatorId::EqFlip, 7, 10, "!==");
        inner_eq.enclosing_return = Some((0, 15));

        let cf_true = make_cand("src/a.ts", 0, MutatorId::CfTrue, 20, 28, "true");
        let neg_rem = make_cand("src/a.ts", 0, MutatorId::NegRemove, 20, 28, "isAdmin");

        let plan = select_mutants(
            vec![ret_null, inner_eq, cf_true, neg_rem],
            &SelectionConfig::default(),
            vec![],
            vec![],
        );
        assert_eq!(plan.subsumed_count, 2);
        assert_eq!(plan.selected.len(), 2);
        assert!(
            plan.selected
                .iter()
                .all(|m| matches!(m.mutator, MutatorId::EqFlip | MutatorId::CfTrue))
        );
    }

    #[test]
    fn selection_is_order_independent_and_deterministic() {
        let a = make_cand("src/b.ts", 0, MutatorId::EqFlip, 4, 7, "!==");
        let b = make_cand("src/a.ts", 0, MutatorId::Boundary, 1, 2, "<=");
        let c = make_cand("src/a.ts", 1, MutatorId::CfFalse, 10, 20, "false");

        let p1 = select_mutants(
            vec![a.clone(), b.clone(), c.clone()],
            &SelectionConfig::default(),
            vec![],
            vec![],
        );
        let p2 = select_mutants(vec![c, b, a], &SelectionConfig::default(), vec![], vec![]);
        assert_eq!(p1.selected, p2.selected);
    }

    #[test]
    fn dedup_keeps_highest_priority_and_intra_file_hunks_round_robin() {
        // Dedup must retain the higher-priority/higher-bonus duplicate regardless of order.
        let mut low = make_cand("src/a.ts", 0, MutatorId::Boundary, 10, 12, "<=");
        low.guard_bonus = 0;
        let mut high = make_cand("src/a.ts", 0, MutatorId::Boundary, 10, 12, "<=");
        high.guard_bonus = 150;
        let plan_a = select_mutants(
            vec![low.clone(), high.clone()],
            &SelectionConfig::default(),
            vec![],
            vec![],
        );
        let plan_b = select_mutants(vec![high, low], &SelectionConfig::default(), vec![], vec![]);
        assert_eq!(plan_a.selected.len(), 1);
        assert_eq!(plan_a.selected[0].score, 350);
        assert_eq!(plan_a.selected, plan_b.selected);

        // Multi-hunk intra-file round-robin: hunk 0 has 3 mutants, hunk 1 has 2 mutants, cap = 3.
        // Hunk 1 must get at least 1 slot (hunk 0 must not monopolize all 3).
        let h0a = make_cand("src/a.ts", 0, MutatorId::Boundary, 1, 2, "<=");
        let h0b = make_cand("src/a.ts", 0, MutatorId::Boundary, 3, 4, "<=");
        let h0c = make_cand("src/a.ts", 0, MutatorId::Boundary, 5, 6, "<=");
        let h1a = make_cand("src/a.ts", 1, MutatorId::Boundary, 20, 21, ">=");
        let h1b = make_cand("src/a.ts", 1, MutatorId::Boundary, 25, 26, ">=");
        let capped = select_mutants(
            vec![h0a, h0b, h0c, h1a, h1b],
            &SelectionConfig { max_mutants: 3 },
            vec![],
            vec![],
        );
        assert_eq!(capped.selected.len(), 3);
        let from_hunk1 = capped.selected.iter().filter(|m| m.hunk_id == 1).count();
        assert_eq!(
            from_hunk1, 1,
            "intra-file hunks must share budget round-robin"
        );
    }
}
