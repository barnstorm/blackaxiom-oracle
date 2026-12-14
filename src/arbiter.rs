//! Reference decision arbiter: hard constraints, incompatible control scopes,
//! multi-objective policies, and interruption rules (spec 13, D-18, D-19).

use crate::protocol::{DecisionResult, JobStatus};
use nexus::{Tick, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Multi-objective ranking policy (spec 13).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ArbitrationPolicy {
    #[default]
    PriorityWithCommitment,
    Lexicographic,
    WeightedNormalized,
    Pareto,
}

/// Interruption policy for active commitments (spec 13, D-19).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum InterruptionPolicy {
    #[default]
    Interruptible,
    SafePointOnly,
    Uninterruptible,
}

/// A proposal submitted to arbitration with its declared scope, constraints, and claims.
#[derive(Clone, Debug)]
pub struct ProposalClaim {
    pub result: DecisionResult,
    pub subject_id: String,
    pub control_scope: String,
    pub priority_class: i64,
    pub hard_constraints_ok: bool,
    pub resource_needs: BTreeMap<String, i64>,
    pub exclusive_group: Option<String>,
    pub interruption_policy: InterruptionPolicy,
    /// Multi-objective score vector for Lexicographic / Pareto policies.
    pub objectives: Vec<i64>,
}

impl ProposalClaim {
    pub fn from_result(result: DecisionResult, subject_id: &str, control_scope: &str) -> Self {
        let score = result.score.as_ref().map(|s| s.value).unwrap_or(0);
        ProposalClaim {
            result,
            subject_id: subject_id.into(),
            control_scope: control_scope.into(),
            priority_class: 0,
            hard_constraints_ok: true,
            resource_needs: BTreeMap::new(),
            exclusive_group: None,
            interruption_policy: InterruptionPolicy::Interruptible,
            objectives: vec![score],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedProposal {
    pub result_id: String,
    pub reason_code: String,
    /// The selected proposals this one is incompatible with (spec 13, OR-03.T2: "The result identifies incompatible
    /// claims"): the holder of its control scope (`SCOPE_CONFLICT`), the holder of its exclusive group
    /// (`EXCLUSIVE_GROUP_CONFLICT`), or the selected proposals that took a resource it was short of
    /// (`RESOURCE_BUDGET_EXCEEDED`), sorted. Empty for a rejection that is not a conflict between proposals.
    pub conflicts_with: Vec<String>,
}

impl RejectedProposal {
    pub fn new(result_id: String, reason_code: &str) -> Self {
        RejectedProposal { result_id, reason_code: reason_code.into(), conflicts_with: Vec::new() }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ArbitrationOutcome {
    pub selected: Vec<DecisionResult>,
    pub rejected: Vec<RejectedProposal>,
}

/// Active commitment tracked by the arbiter for interruption validation (D-19).
#[derive(Clone, Debug)]
pub struct ActiveCommitment {
    pub scope: String,
    pub policy: InterruptionPolicy,
    pub safe_point_acknowledged: bool,
}

/// Reference 8-step arbiter (spec 13).
#[derive(Clone, Debug, Default)]
pub struct Arbiter {
    pub policy: ArbitrationPolicy,
    pub available_resources: BTreeMap<String, i64>,
    pub active_commitments: BTreeMap<String, ActiveCommitment>,
    pub objective_weights: Vec<i64>,
    /// The consumer policy for partial plans (spec 10: "Only dispatch a partial plan when the consumer policy
    /// explicitly permits its executable prefix"). False by default: a `partial` result is rejected
    /// `PARTIAL_NOT_PERMITTED`. When true, a partial result is eligible only if its proposal names a nonempty
    /// `executable_prefix`; otherwise it is rejected `NO_EXECUTABLE_PREFIX`.
    pub permit_partial_prefix: bool,
}

impl Arbiter {
    pub fn new(policy: ArbitrationPolicy) -> Self {
        Arbiter { policy, ..Self::default() }
    }

    pub fn arbitrate(&self, tick: Tick, claims: Vec<ProposalClaim>) -> ArbitrationOutcome {
        let mut outcome = ArbitrationOutcome::default();
        let mut eligible: Vec<ProposalClaim> = Vec::new();

        // Steps 1 & 2: filter invalid, expired, non-actionable, hard-constraint failures, and uninterruptible commitments.
        for c in claims {
            if !matches!(c.result.status, JobStatus::Completed | JobStatus::Partial) {
                outcome.rejected.push(RejectedProposal::new(c.result.result_id, "INVALID_STATUS"));
                continue;
            }
            if c.result.status == JobStatus::Partial {
                // Spec 10: "Only dispatch a partial plan when the consumer policy explicitly permits its executable prefix".
                if !self.permit_partial_prefix {
                    outcome.rejected.push(RejectedProposal::new(c.result.result_id, "PARTIAL_NOT_PERMITTED"));
                    continue;
                }
                let has_prefix = c.result.proposal.get("executable_prefix").and_then(Value::as_list).is_some_and(|steps| !steps.is_empty());
                if !has_prefix {
                    outcome.rejected.push(RejectedProposal::new(c.result.result_id, "NO_EXECUTABLE_PREFIX"));
                    continue;
                }
            }
            if c.result.valid_until_tick.map_or(false, |vt| tick > vt) {
                outcome.rejected.push(RejectedProposal::new(c.result.result_id, "EXPIRED"));
                continue;
            }
            if !c.hard_constraints_ok {
                // Hard constraints never become score penalties (D-18).
                outcome.rejected.push(RejectedProposal::new(c.result.result_id, "HARD_CONSTRAINT_FAILED"));
                continue;
            }
            if let Some(active) = self.active_commitments.get(&c.control_scope) {
                match active.policy {
                    InterruptionPolicy::Uninterruptible => {
                        outcome.rejected.push(RejectedProposal::new(c.result.result_id, "UNINTERRUPTIBLE_COMMITMENT"));
                        continue;
                    }
                    InterruptionPolicy::SafePointOnly if !active.safe_point_acknowledged => {
                        outcome.rejected.push(RejectedProposal::new(c.result.result_id, "AWAITING_SAFE_POINT"));
                        continue;
                    }
                    _ => {}
                }
            }
            eligible.push(c);
        }

        // Steps 4 & 5: rank with configured policy and deterministic tie-break by result_id.
        eligible.sort_by(|a, b| self.compare_claims(b, a));

        // Steps 3, 6 & 7: select compatible set respecting control scope, exclusive groups, and resource budget.
        let mut used_scopes: BTreeMap<String, String> = BTreeMap::new();
        let mut used_groups: BTreeMap<String, String> = BTreeMap::new();
        let mut remaining = self.available_resources.clone();
        let mut takers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

        for c in eligible {
            if let Some(holder) = used_scopes.get(&c.control_scope) {
                let mut r = RejectedProposal::new(c.result.result_id, "SCOPE_CONFLICT");
                r.conflicts_with = vec![holder.clone()];
                outcome.rejected.push(r);
                continue;
            }
            if let Some(holder) = c.exclusive_group.as_ref().and_then(|g| used_groups.get(g)) {
                let mut r = RejectedProposal::new(c.result.result_id, "EXCLUSIVE_GROUP_CONFLICT");
                r.conflicts_with = vec![holder.clone()];
                outcome.rejected.push(r);
                continue;
            }
            let short: Vec<&String> = c
                .resource_needs
                .iter()
                .filter(|(res, need)| remaining.get(*res).copied().unwrap_or(0) < **need)
                .map(|(res, _)| res)
                .collect();
            if !remaining.is_empty() && !short.is_empty() {
                let mut r = RejectedProposal::new(c.result.result_id, "RESOURCE_BUDGET_EXCEEDED");
                let holders: BTreeSet<String> = short.iter().filter_map(|res| takers.get(*res)).flatten().cloned().collect();
                r.conflicts_with = holders.into_iter().collect();
                outcome.rejected.push(r);
                continue;
            }
            for (res, need) in &c.resource_needs {
                if let Some(avail) = remaining.get_mut(res) {
                    *avail -= need;
                    if *need > 0 {
                        takers.entry(res.clone()).or_default().insert(c.result.result_id.clone());
                    }
                }
            }
            used_scopes.insert(c.control_scope, c.result.result_id.clone());
            if let Some(g) = c.exclusive_group {
                used_groups.insert(g, c.result.result_id.clone());
            }
            outcome.selected.push(c.result);
        }

        outcome
    }

    fn compare_claims(&self, a: &ProposalClaim, b: &ProposalClaim) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        let primary = match self.policy {
            ArbitrationPolicy::PriorityWithCommitment => {
                let sa = a.result.score.as_ref().map(|s| s.value).unwrap_or(0);
                let sb = b.result.score.as_ref().map(|s| s.value).unwrap_or(0);
                a.priority_class.cmp(&b.priority_class).then(sa.cmp(&sb))
            }
            ArbitrationPolicy::Lexicographic => a.objectives.cmp(&b.objectives),
            ArbitrationPolicy::WeightedNormalized => {
                let wa: i64 = a
                    .objectives
                    .iter()
                    .enumerate()
                    .map(|(i, v)| v * self.objective_weights.get(i).copied().unwrap_or(1))
                    .sum();
                let wb: i64 = b
                    .objectives
                    .iter()
                    .enumerate()
                    .map(|(i, v)| v * self.objective_weights.get(i).copied().unwrap_or(1))
                    .sum();
                wa.cmp(&wb)
            }
            ArbitrationPolicy::Pareto => {
                let a_dom = !a.objectives.is_empty()
                    && a.objectives.len() == b.objectives.len()
                    && a.objectives.iter().zip(&b.objectives).all(|(x, y)| x >= y)
                    && a.objectives.iter().zip(&b.objectives).any(|(x, y)| x > y);
                let b_dom = !a.objectives.is_empty()
                    && a.objectives.len() == b.objectives.len()
                    && b.objectives.iter().zip(&a.objectives).all(|(x, y)| x >= y)
                    && b.objectives.iter().zip(&a.objectives).any(|(x, y)| x > y);
                match (a_dom, b_dom) {
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    _ => a.objectives.iter().sum::<i64>().cmp(&b.objectives.iter().sum::<i64>()),
                }
            }
        };
        // Stable tie-break: smaller result_id wins (note: we sort descending, so reverse id comparison).
        primary.then_with(|| b.result.result_id.cmp(&a.result.result_id))
    }
}
