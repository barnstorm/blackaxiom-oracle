//! Independently consumable generic decision algorithms (spec 16, D-03, D-13, D-14, D-22, D-23).
//! Every algorithm can be called directly without `DecisionRuntime`, or used through `DecisionProvider`.

use crate::model::{BranchRng, HypotheticalModel};
use crate::protocol::{
    bad, DecisionContext, DecisionResult, DecisionStage, JobStatus, ProviderDescriptor, ResultKind, Score, WorkBudget,
};
use crate::provider::DecisionProvider;
use nexus::{ErrorCode, NexusError, Result, Value};
use std::collections::{BTreeMap, BTreeSet};

// ============================================================================
// 1. Utility AI (spec 16, Phase 3)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UtilityCandidate {
    pub id: String,
    pub eligible: bool,
    /// Factor name -> normalized score (default scale 1000).
    pub factors: BTreeMap<String, i64>,
    pub payload: Value,
}

#[derive(Clone, Debug, Default)]
pub struct UtilityEvaluator {
    pub weights: BTreeMap<String, i64>,
    pub min_score: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UtilityRanking {
    pub ranked: Vec<(String, i64, Value)>,
    pub evaluated: u64,
    pub budget_exhausted: bool,
}

impl UtilityEvaluator {
    pub fn evaluate(&self, candidates: &[UtilityCandidate], budget: u64) -> UtilityRanking {
        let mut ranked = Vec::new();
        let mut evaluated = 0u64;
        let mut exhausted = false;
        for c in candidates {
            if evaluated >= budget {
                exhausted = true;
                break;
            }
            evaluated += 1;
            if !c.eligible {
                continue;
            }
            let total: i64 = c
                .factors
                .iter()
                .map(|(k, v)| v * self.weights.get(k).copied().unwrap_or(1))
                .sum();
            if total >= self.min_score {
                ranked.push((c.id.clone(), total, c.payload.clone()));
            }
        }
        // Highest score first; stable tie-break by lowest canonical id.
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        UtilityRanking { ranked, evaluated, budget_exhausted: exhausted }
    }
}

/// Utility AI wrapped as a `DecisionProvider`.
#[derive(Clone)]
pub struct UtilityProvider {
    desc: ProviderDescriptor,
    pub evaluator: UtilityEvaluator,
    contexts: BTreeMap<String, DecisionContext>,
}

impl UtilityProvider {
    pub fn new(id: &str, evaluator: UtilityEvaluator) -> Result<Self> {
        let mut desc = ProviderDescriptor::new(id, "1.0.0", &[DecisionStage::GoalSelection, DecisionStage::Evaluation, DecisionStage::ActionSelection])?;
        desc.work_units = vec!["candidate_evaluation".into()];
        Ok(UtilityProvider { desc, evaluator, contexts: BTreeMap::new() })
    }
}

impl DecisionProvider for UtilityProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        self.desc.clone()
    }

    fn begin(&mut self, ctx: &DecisionContext) -> Result<()> {
        self.contexts.insert(ctx.job_id.clone(), ctx.clone());
        Ok(())
    }

    fn advance(&mut self, job_id: &str, slice: &WorkBudget) -> Result<DecisionResult> {
        let ctx = self
            .contexts
            .get(job_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
        let raw_cands = ctx.payload.get("candidates").and_then(Value::as_list).unwrap_or(&[]);
        let mut cands = Vec::new();
        for rc in raw_cands {
            let id = rc.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let eligible = rc.get("eligible").and_then(Value::as_bool).unwrap_or(true);
            let mut factors = BTreeMap::new();
            if let Some(fm) = rc.get("factors").and_then(Value::as_map) {
                for (k, v) in fm {
                    if let Some(i) = v.as_int() {
                        factors.insert(k.clone(), i);
                    }
                }
            }
            let payload = rc.get("payload").cloned().unwrap_or(Value::Map(BTreeMap::new()));
            cands.push(UtilityCandidate { id, eligible, factors, payload });
        }
        let limit = slice.limit_for("candidate_evaluation").max(1);
        let ranking = self.evaluator.evaluate(&cands, limit);
        let mut work = BTreeMap::new();
        work.insert("candidate_evaluation".into(), ranking.evaluated);
        if let Some((best_id, best_score, best_payload)) = ranking.ranked.first() {
            let mut r = DecisionResult::completed(
                ctx,
                &format!("res:utility:{job_id}"),
                ResultKind::ActionProposal,
                Value::map([("action_type", best_id.as_str().into()), ("parameters", best_payload.clone())]),
            );
            r.score = Some(Score { scale: "oracle:utility@1".into(), value: *best_score });
            r.work_used = work;
            r.reason_code = if ranking.budget_exhausted { "PARTIAL_BUDGET_BEST" } else { "HIGHEST_UTILITY" }.into();
            Ok(r)
        } else {
            let mut r = DecisionResult::no_decision(ctx, &format!("res:utility:{job_id}"), "NO_ELIGIBLE_CANDIDATE");
            r.work_used = work;
            if ranking.budget_exhausted {
                r.status = JobStatus::BudgetExhausted;
            }
            Ok(r)
        }
    }

    fn cancel(&mut self, job_id: &str) -> Result<()> {
        self.contexts.remove(job_id);
        Ok(())
    }

    fn boxed_clone(&self) -> Box<dyn DecisionProvider> {
        Box::new(self.clone())
    }
}

// ============================================================================
// 2. GOAP (Goal-Oriented Action Planning) with resumable A* search (spec 16, D-13, D-14, D-23)
// ============================================================================

pub type GoapState = BTreeMap<String, Value>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoapAction {
    pub id: String,
    pub cost: i64,
    pub preconditions: GoapState,
    pub effects: GoapState,
}

impl GoapAction {
    pub fn applicable(&self, state: &GoapState) -> bool {
        self.preconditions.iter().all(|(k, v)| state.get(k) == Some(v))
    }

    pub fn apply(&self, state: &GoapState) -> GoapState {
        let mut next = state.clone();
        for (k, v) in &self.effects {
            next.insert(k.clone(), v.clone());
        }
        next
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GoapOutcome {
    Solved { plan: Vec<String>, cost: i64, expansions: u64 },
    /// Proven infeasible: open set exhausted without reaching goal (D-23).
    ProvenInfeasible { expansions: u64 },
    /// Work budget reached without proof of infeasibility (D-23).
    BudgetExhausted { expansions: u64 },
}

/// Resumable A* GOAP search job (D-14: sliced search equals unsliced search for identical total work).
#[derive(Clone, Debug)]
pub struct GoapSearch {
    actions: Vec<GoapAction>,
    goal: GoapState,
    /// Priority queue: (f_cost, g_cost, path, state)
    open: BTreeSet<(i64, i64, Vec<String>, GoapState)>,
    best_g: BTreeMap<GoapState, i64>,
    pub expansions: u64,
    finished: Option<GoapOutcome>,
}

impl GoapSearch {
    pub fn new(initial: GoapState, goal: GoapState, mut actions: Vec<GoapAction>) -> Result<Self> {
        for a in &actions {
            if a.cost < 0 {
                return Err(bad(&format!("GOAP action {} has negative cost {}", a.id, a.cost)));
            }
        }
        actions.sort_by(|a, b| a.id.cmp(&b.id));
        let h = heuristic(&initial, &goal);
        let mut open = BTreeSet::new();
        open.insert((h, 0, Vec::new(), initial.clone()));
        let mut best_g = BTreeMap::new();
        best_g.insert(initial, 0);
        Ok(GoapSearch { actions, goal, open, best_g, expansions: 0, finished: None })
    }

    /// Advances the search by at most `slice_expansions` node expansions.
    pub fn step(&mut self, slice_expansions: u64) -> GoapOutcome {
        if let Some(done) = &self.finished {
            return done.clone();
        }
        let mut used = 0u64;
        while used < slice_expansions {
            let Some((_, g, path, state)) = self.open.pop_first() else {
                let res = GoapOutcome::ProvenInfeasible { expansions: self.expansions };
                self.finished = Some(res.clone());
                return res;
            };
            if self.best_g.get(&state).map_or(false, |&bg| g > bg) {
                continue;
            }
            self.expansions += 1;
            used += 1;
            if self.goal.iter().all(|(k, v)| state.get(k) == Some(v)) {
                let res = GoapOutcome::Solved { plan: path, cost: g, expansions: self.expansions };
                self.finished = Some(res.clone());
                return res;
            }
            for act in &self.actions {
                if !act.applicable(&state) {
                    continue;
                }
                let next = act.apply(&state);
                let ng = g + act.cost;
                if self.best_g.get(&next).map_or(true, |&bg| ng < bg) {
                    self.best_g.insert(next.clone(), ng);
                    let mut np = path.clone();
                    np.push(act.id.clone());
                    let f = ng + heuristic(&next, &self.goal);
                    self.open.insert((f, ng, np, next));
                }
            }
        }
        GoapOutcome::BudgetExhausted { expansions: self.expansions }
    }
}

/// The admissible heuristic (spec 16.1: "bounded search with an admissible heuristic when optimality is
/// requested"): zero, so the search is uniform-cost by action cost and the first goal state popped is a
/// minimum-cost one, with zero-cost actions and with actions that take several goal facts at once. A count
/// of unsatisfied goal facts is not admissible in either case (OR-01.T3).
fn heuristic(_state: &GoapState, _goal: &GoapState) -> i64 {
    0
}

/// Direct one-shot GOAP planning helper (D-03).
pub fn plan_goap(initial: GoapState, goal: GoapState, actions: Vec<GoapAction>, max_expansions: u64) -> Result<GoapOutcome> {
    let mut s = GoapSearch::new(initial, goal, actions)?;
    Ok(s.step(max_expansions))
}

/// Resumable GOAP `DecisionProvider` (Phase 3 / D-14).
#[derive(Clone)]
pub struct GoapProvider {
    desc: ProviderDescriptor,
    actions: Vec<GoapAction>,
    jobs: BTreeMap<String, (DecisionContext, GoapSearch)>,
}

impl GoapProvider {
    pub fn new(id: &str, actions: Vec<GoapAction>) -> Result<Self> {
        let mut desc = ProviderDescriptor::new(id, "1.0.0", &[DecisionStage::Planning])?;
        desc.resumable = true;
        desc.work_units = vec!["node_expansion".into()];
        Ok(GoapProvider { desc, actions, jobs: BTreeMap::new() })
    }
}

impl DecisionProvider for GoapProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        self.desc.clone()
    }

    fn begin(&mut self, ctx: &DecisionContext) -> Result<()> {
        let init = ctx.payload.get("initial").and_then(Value::as_map).cloned().unwrap_or_default();
        let goal = ctx.payload.get("goal").and_then(Value::as_map).cloned().unwrap_or_default();
        let search = GoapSearch::new(init, goal, self.actions.clone())?;
        self.jobs.insert(ctx.job_id.clone(), (ctx.clone(), search));
        Ok(())
    }

    fn advance(&mut self, job_id: &str, slice: &WorkBudget) -> Result<DecisionResult> {
        let (ctx, search) = self
            .jobs
            .get_mut(job_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
        let slice_limit = slice.limit_for("node_expansion").max(1);
        let outcome = search.step(slice_limit);
        let mut work = BTreeMap::new();
        work.insert("node_expansion".into(), search.expansions);
        match outcome {
            GoapOutcome::Solved { plan, cost, .. } => {
                let mut r = DecisionResult::completed(
                    ctx,
                    &format!("res:goap:{job_id}"),
                    ResultKind::PlanProposal,
                    Value::map([
                        ("steps", Value::List(plan.into_iter().map(Value::from).collect())),
                        ("cost", cost.into()),
                    ]),
                );
                r.score = Some(Score { scale: "oracle:goap_neg_cost@1".into(), value: -cost });
                r.work_used = work;
                r.reason_code = "PLAN_FOUND".into();
                Ok(r)
            }
            GoapOutcome::ProvenInfeasible { .. } => {
                let mut r = DecisionResult::no_decision(ctx, &format!("res:goap:{job_id}"), "PROVEN_INFEASIBLE");
                r.work_used = work;
                Ok(r)
            }
            GoapOutcome::BudgetExhausted { .. } => {
                let total_limit = ctx.budget.limit_for("node_expansion");
                let mut r = DecisionResult::completed(ctx, &format!("res:goap:{job_id}"), ResultKind::Wait, Value::Null);
                r.work_used = work;
                if total_limit > 0 && search.expansions >= total_limit {
                    r.status = JobStatus::BudgetExhausted;
                    r.reason_code = "BUDGET_EXHAUSTED_NO_PROOF".into();
                } else {
                    r.status = JobStatus::Partial;
                    r.reason_code = "SLICE_COMPLETE".into();
                }
                Ok(r)
            }
        }
    }

    fn cancel(&mut self, job_id: &str) -> Result<()> {
        self.jobs.remove(job_id);
        Ok(())
    }

    fn boxed_clone(&self) -> Box<dyn DecisionProvider> {
        Box::new(self.clone())
    }
}

// ============================================================================
// 3. HTN (Hierarchical Task Network) with decomposition limit (spec 16.1)
// ============================================================================

#[derive(Clone, Debug)]
pub struct HtnMethod {
    pub task: String,
    pub guard: GoapState,
    pub subtasks: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HtnOutcome {
    Plan(Vec<String>),
    Failed,
    DepthLimitReached,
}

pub fn decompose_htn(
    root_task: &str,
    state: &GoapState,
    primitives: &BTreeSet<String>,
    methods: &[HtnMethod],
    max_depth: usize,
) -> HtnOutcome {
    fn rec(
        task: &str,
        state: &GoapState,
        primitives: &BTreeSet<String>,
        methods: &[HtnMethod],
        depth: usize,
        max_depth: usize,
        out: &mut Vec<String>,
    ) -> std::result::Result<(), HtnOutcome> {
        if depth > max_depth {
            return Err(HtnOutcome::DepthLimitReached);
        }
        if primitives.contains(task) {
            out.push(task.to_string());
            return Ok(());
        }
        for m in methods.iter().filter(|m| m.task == task) {
            if m.guard.iter().all(|(k, v)| state.get(k) == Some(v)) {
                let saved = out.len();
                let mut ok = true;
                for sub in &m.subtasks {
                    match rec(sub, state, primitives, methods, depth + 1, max_depth, out) {
                        Ok(()) => {}
                        Err(HtnOutcome::DepthLimitReached) => return Err(HtnOutcome::DepthLimitReached),
                        Err(_) => {
                            out.truncate(saved);
                            ok = false;
                            break;
                        }
                    }
                }
                if ok {
                    return Ok(());
                }
            }
        }
        Err(HtnOutcome::Failed)
    }
    let mut plan = Vec::new();
    match rec(root_task, state, primitives, methods, 0, max_depth, &mut plan) {
        Ok(()) => HtnOutcome::Plan(plan),
        Err(e) => e,
    }
}

// ============================================================================
// 4. Rules, Finite State Machine, and Behavior Tree (spec 16.1)
// ============================================================================

#[derive(Clone, Debug)]
pub struct DecisionRule {
    pub id: String,
    pub priority: i64,
    pub conditions: GoapState,
    pub action: String,
}

pub fn evaluate_rules(rules: &[DecisionRule], state: &GoapState) -> Option<String> {
    let mut sorted: Vec<&DecisionRule> = rules.iter().collect();
    sorted.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.id.cmp(&b.id)));
    sorted
        .into_iter()
        .find(|r| r.conditions.iter().all(|(k, v)| state.get(k) == Some(v)))
        .map(|r| r.action.clone())
}

#[derive(Clone, Debug)]
pub struct FsmTransition {
    pub from: String,
    pub to: String,
    pub priority: i64,
    pub guard: GoapState,
}

#[derive(Clone, Debug)]
pub struct StateMachine {
    pub current: String,
    pub transitions: Vec<FsmTransition>,
}

impl StateMachine {
    pub fn step(&mut self, state: &GoapState) -> Option<String> {
        let mut cands: Vec<&FsmTransition> = self.transitions.iter().filter(|t| t.from == self.current).collect();
        cands.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.to.cmp(&b.to)));
        for t in cands {
            if t.guard.iter().all(|(k, v)| state.get(k) == Some(v)) {
                self.current = t.to.clone();
                return Some(self.current.clone());
            }
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BtStatus {
    Success,
    Failure,
    Running,
}

#[derive(Clone, Debug)]
pub enum BtNode {
    Condition { key: String, expected: Value },
    Action { id: String },
    Sequence(Vec<BtNode>),
    Selector(Vec<BtNode>),
}

pub fn tick_bt(node: &BtNode, state: &GoapState, chosen_action: &mut Option<String>) -> BtStatus {
    match node {
        BtNode::Condition { key, expected } => {
            if state.get(key) == Some(expected) {
                BtStatus::Success
            } else {
                BtStatus::Failure
            }
        }
        BtNode::Action { id } => {
            *chosen_action = Some(id.clone());
            BtStatus::Success
        }
        BtNode::Sequence(children) => {
            for ch in children {
                match tick_bt(ch, state, chosen_action) {
                    BtStatus::Success => continue,
                    other => return other,
                }
            }
            BtStatus::Success
        }
        BtNode::Selector(children) => {
            for ch in children {
                match tick_bt(ch, state, chosen_action) {
                    BtStatus::Failure => continue,
                    other => return other,
                }
            }
            BtStatus::Failure
        }
    }
}

// ============================================================================
// 5. Adversarial Search (Minimax with Alpha-Beta Pruning) (spec 16.1, D-20, D-22)
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchResult<A> {
    pub best_action: Option<A>,
    pub score: i64,
    pub nodes_visited: u64,
    pub budget_exhausted: bool,
}

pub fn alpha_beta<M: HypotheticalModel>(model: &M, max_depth: u32, node_budget: u64) -> SearchResult<M::Action> {
    let root_player = model.current_player();
    let mut visited = 0u64;
    let mut exhausted = false;

    fn ab<M: HypotheticalModel>(
        m: &M,
        depth: u32,
        mut alpha: i64,
        mut beta: i64,
        root_player: usize,
        visited: &mut u64,
        budget: u64,
        exhausted: &mut bool,
    ) -> i64 {
        if *visited >= budget {
            *exhausted = true;
            return m.evaluate(root_player);
        }
        *visited += 1;
        if depth == 0 || m.is_terminal() {
            return m.evaluate(root_player);
        }
        let actions = m.enumerate_actions(64);
        if actions.is_empty() {
            return m.evaluate(root_player);
        }
        let maximizing = m.current_player() == root_player;
        if maximizing {
            let mut best = i64::MIN / 2;
            for (i, a) in actions.iter().enumerate() {
                let mut child = m.fork(&format!("ab:{depth}:{i}"));
                if child.apply(a).is_err() {
                    continue;
                }
                let val = ab(&child, depth - 1, alpha, beta, root_player, visited, budget, exhausted);
                best = best.max(val);
                alpha = alpha.max(best);
                if beta <= alpha || *exhausted {
                    break;
                }
            }
            best
        } else {
            let mut best = i64::MAX / 2;
            for (i, a) in actions.iter().enumerate() {
                let mut child = m.fork(&format!("ab:{depth}:{i}"));
                if child.apply(a).is_err() {
                    continue;
                }
                let val = ab(&child, depth - 1, alpha, beta, root_player, visited, budget, exhausted);
                best = best.min(val);
                beta = beta.min(best);
                if beta <= alpha || *exhausted {
                    break;
                }
            }
            best
        }
    }

    let actions = model.enumerate_actions(64);
    let mut best_action = None;
    let mut best_score = i64::MIN / 2;
    let mut alpha = i64::MIN / 2;
    for (i, a) in actions.into_iter().enumerate() {
        let mut child = model.fork(&format!("root:{i}"));
        if child.apply(&a).is_err() {
            continue;
        }
        let val = ab(&child, max_depth.saturating_sub(1), alpha, i64::MAX / 2, root_player, &mut visited, node_budget, &mut exhausted);
        if best_action.is_none() || val > best_score {
            best_score = val;
            best_action = Some(a);
        }
        alpha = alpha.max(best_score);
        if exhausted {
            break;
        }
    }
    SearchResult { best_action, score: best_score, nodes_visited: visited, budget_exhausted: exhausted }
}

// ============================================================================
// 6. Monte Carlo Tree Search (seeded deterministic rollouts, isolated branch RNG) (spec 16.1, D-21)
// ============================================================================

pub fn mcts_search<M: HypotheticalModel>(model: &M, seed: u64, rollouts: u64) -> SearchResult<M::Action> {
    let root_player = model.current_player();
    let actions = model.enumerate_actions(64);
    if actions.is_empty() {
        return SearchResult { best_action: None, score: 0, nodes_visited: 0, budget_exhausted: false };
    }
    let mut totals = vec![0i64; actions.len()];
    let mut visits = vec![0u64; actions.len()];
    let mut rng = BranchRng::seeded(seed, "mcts_root");

    for iter in 0..rollouts {
        let idx = (iter as usize) % actions.len();
        let mut sim = model.fork(&format!("mcts:{iter}"));
        if sim.apply(&actions[idx]).is_err() {
            continue;
        }
        let mut steps = 0;
        while !sim.is_terminal() && steps < 32 {
            let acts = sim.enumerate_actions(32);
            if acts.is_empty() {
                break;
            }
            let pick = rng.below(acts.len() as u64) as usize;
            if sim.apply(&acts[pick]).is_err() {
                break;
            }
            steps += 1;
        }
        totals[idx] += sim.evaluate(root_player);
        visits[idx] += 1;
    }

    let mut best_idx = 0;
    let mut best_avg = i64::MIN;
    for i in 0..actions.len() {
        if visits[i] > 0 {
            let avg = totals[i] / (visits[i] as i64);
            if avg > best_avg {
                best_avg = avg;
                best_idx = i;
            }
        }
    }
    SearchResult {
        best_action: Some(actions[best_idx].clone()),
        score: best_avg,
        nodes_visited: rollouts,
        budget_exhausted: false,
    }
}

// ============================================================================
// 7. Finite-Domain Constraint Solver (CSP) (spec 16.1, D-22, D-23)
// ============================================================================

#[derive(Clone, Debug)]
pub enum Constraint {
    NotEqual(String, String),
    LessThan(String, String),
    SumAtMost(Vec<String>, i64),
}

#[derive(Clone, Debug)]
pub struct CspProblem {
    pub domains: BTreeMap<String, Vec<i64>>,
    pub constraints: Vec<Constraint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CspOutcome {
    Feasible { assignment: BTreeMap<String, i64>, steps: u64 },
    ProvenInfeasible { steps: u64 },
    BudgetExhausted { steps: u64 },
}

pub fn solve_csp(problem: &CspProblem, step_budget: u64) -> CspOutcome {
    let vars: Vec<String> = problem.domains.keys().cloned().collect();
    let mut assign: BTreeMap<String, i64> = BTreeMap::new();
    let mut steps = 0u64;

    fn consistent(assign: &BTreeMap<String, i64>, constraints: &[Constraint]) -> bool {
        for c in constraints {
            match c {
                Constraint::NotEqual(a, b) => {
                    if let (Some(va), Some(vb)) = (assign.get(a), assign.get(b)) {
                        if va == vb {
                            return false;
                        }
                    }
                }
                Constraint::LessThan(a, b) => {
                    if let (Some(va), Some(vb)) = (assign.get(a), assign.get(b)) {
                        if va >= vb {
                            return false;
                        }
                    }
                }
                Constraint::SumAtMost(vs, cap) => {
                    let sum: i64 = vs.iter().filter_map(|v| assign.get(v)).sum();
                    if sum > *cap {
                        return false;
                    }
                }
            }
        }
        true
    }

    enum Bt {
        Found,
        Fail,
        Budget,
    }

    fn backtrack(
        idx: usize,
        vars: &[String],
        problem: &CspProblem,
        assign: &mut BTreeMap<String, i64>,
        steps: &mut u64,
        budget: u64,
    ) -> Bt {
        if idx == vars.len() {
            return Bt::Found;
        }
        let var = &vars[idx];
        for &val in &problem.domains[var] {
            if *steps >= budget {
                return Bt::Budget;
            }
            *steps += 1;
            assign.insert(var.clone(), val);
            if consistent(assign, &problem.constraints) {
                match backtrack(idx + 1, vars, problem, assign, steps, budget) {
                    Bt::Found => return Bt::Found,
                    Bt::Budget => return Bt::Budget,
                    Bt::Fail => {}
                }
            }
            assign.remove(var);
        }
        Bt::Fail
    }

    match backtrack(0, &vars, problem, &mut assign, &mut steps, step_budget) {
        Bt::Found => CspOutcome::Feasible { assignment: assign, steps },
        Bt::Fail => CspOutcome::ProvenInfeasible { steps },
        Bt::Budget => CspOutcome::BudgetExhausted { steps },
    }
}
