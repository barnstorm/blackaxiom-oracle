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
                outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "INVALID_STATUS".into() });
                continue;
            }
            if c.result.status == JobStatus::Partial {
                // Spec 10: "Only dispatch a partial plan when the consumer policy explicitly permits its executable prefix".
                if !self.permit_partial_prefix {
                    outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "PARTIAL_NOT_PERMITTED".into() });
                    continue;
                }
                let has_prefix = c.result.proposal.get("executable_prefix").and_then(Value::as_list).is_some_and(|steps| !steps.is_empty());
                if !has_prefix {
                    outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "NO_EXECUTABLE_PREFIX".into() });
                    continue;
                }
            }
            if c.result.valid_until_tick.map_or(false, |vt| tick > vt) {
                outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "EXPIRED".into() });
                continue;
            }
            if !c.hard_constraints_ok {
                // Hard constraints never become score penalties (D-18).
                outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "HARD_CONSTRAINT_FAILED".into() });
                continue;
            }
            if let Some(active) = self.active_commitments.get(&c.control_scope) {
                match active.policy {
                    InterruptionPolicy::Uninterruptible => {
                        outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "UNINTERRUPTIBLE_COMMITMENT".into() });
                        continue;
                    }
                    InterruptionPolicy::SafePointOnly if !active.safe_point_acknowledged => {
                        outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "AWAITING_SAFE_POINT".into() });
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
        let mut used_scopes: BTreeSet<String> = BTreeSet::new();
        let mut used_groups: BTreeSet<String> = BTreeSet::new();
        let mut remaining = self.available_resources.clone();

        for c in eligible {
            if used_scopes.contains(&c.control_scope) {
                outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "SCOPE_CONFLICT".into() });
                continue;
            }
            if let Some(g) = &c.exclusive_group {
                if used_groups.contains(g) {
                    outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "EXCLUSIVE_GROUP_CONFLICT".into() });
                    continue;
                }
            }
            if !remaining.is_empty() && c.resource_needs.iter().any(|(r, need)| remaining.get(r).copied().unwrap_or(0) < *need) {
                outcome.rejected.push(RejectedProposal { result_id: c.result.result_id, reason_code: "RESOURCE_BUDGET_EXCEEDED".into() });
                continue;
            }
            for (r, need) in &c.resource_needs {
                if let Some(avail) = remaining.get_mut(r) {
                    *avail -= need;
                }
            }
            used_scopes.insert(c.control_scope);
            if let Some(g) = c.exclusive_group {
                used_groups.insert(g);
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
