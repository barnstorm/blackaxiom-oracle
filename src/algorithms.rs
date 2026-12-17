//! Independently consumable generic decision algorithms (spec 16, D-03, D-13, D-14, D-22, D-23).
//! Every algorithm can be called directly without `DecisionRuntime`, or used through `DecisionProvider`.

use crate::model::{add_within_limits, BranchRng, HypotheticalModel};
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
                        factors.insert(k.to_string(), i);
                    }
                }
            }
            let payload = rc.get("payload").cloned().unwrap_or(Value::Map(BTreeMap::new().into()));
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

    /// The jobs' contexts (spec 19: "job contexts"): a utility job is evaluated from its context alone.
    fn export_state(&self) -> Value {
        Value::map([("contexts", crate::provider::contexts_to_value(&self.contexts))])
    }

    fn restore_state(&mut self, state: &Value) -> Result<()> {
        self.contexts = crate::provider::contexts_from_value(state.get("contexts"))?;
        Ok(())
    }

    fn boxed_clone(&self) -> Box<dyn DecisionProvider> {
        Box::new(self.clone())
    }
}

// ============================================================================
// 2. GOAP (Goal-Oriented Action Planning) with resumable A* search (spec 16, D-13, D-14, D-23)
// ============================================================================

pub type GoapState = BTreeMap<nexus::Text, Value>;

/// An ordered comparison between two integer facts (OR-01.T2: "A plan can evaluate a relation between two
/// permitted state values").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompareOp {
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Equal,
    NotEqual,
}

impl CompareOp {
    /// Whether `left op right` holds.
    pub fn holds(self, left: i64, right: i64) -> bool {
        match self {
            CompareOp::Less => left < right,
            CompareOp::LessOrEqual => left <= right,
            CompareOp::Greater => left > right,
            CompareOp::GreaterOrEqual => left >= right,
            CompareOp::Equal => left == right,
            CompareOp::NotEqual => left != right,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            CompareOp::Less => "less",
            CompareOp::LessOrEqual => "less_or_equal",
            CompareOp::Greater => "greater",
            CompareOp::GreaterOrEqual => "greater_or_equal",
            CompareOp::Equal => "equal",
            CompareOp::NotEqual => "not_equal",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        [
            CompareOp::Less,
            CompareOp::LessOrEqual,
            CompareOp::Greater,
            CompareOp::GreaterOrEqual,
            CompareOp::Equal,
            CompareOp::NotEqual,
        ]
        .into_iter()
        .find(|op| op.as_str() == s)
        .ok_or_else(|| bad(&format!("unknown comparison {s:?}")))
    }
}

/// One condition on a state (spec 16; OR-01.T1, T2). `Is` is the exact equality the library has always had:
/// the fact is present and equals the value. The others are ordered comparisons of integer facts, with a literal
/// (`AtLeast`, `AtMost`: a numeric threshold) or with another fact (`Compare`).
///
/// Unknown values have a defined behaviour (OR-01.T2): a comparison is false when a fact it names is absent from
/// the state, holds `Value::Unknown`, or is not an integer. A fact that is read as a number here is refused, with
/// `InvalidSchema`, when the problem gives it another type anywhere (`GoapSearch::new`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Condition {
    Is(String, Value),
    AtLeast(String, i64),
    AtMost(String, i64),
    Compare(String, CompareOp, String),
}

impl Condition {
    /// Whether the condition holds on `state`.
    pub fn holds(&self, state: &GoapState) -> bool {
        match self {
            Condition::Is(fact, value) => state.get(fact.as_str()) == Some(value),
            Condition::AtLeast(fact, than) => integer(state, fact).is_some_and(|n| n >= *than),
            Condition::AtMost(fact, than) => integer(state, fact).is_some_and(|n| n <= *than),
            Condition::Compare(left, op, right) => match (integer(state, left), integer(state, right)) {
                (Some(l), Some(r)) => op.holds(l, r),
                _ => false,
            },
        }
    }

    /// The facts this condition reads as numbers.
    fn numeric_facts(&self) -> Vec<&str> {
        match self {
            Condition::Is(..) => Vec::new(),
            Condition::AtLeast(fact, _) | Condition::AtMost(fact, _) => vec![fact.as_str()],
            Condition::Compare(left, _, right) => vec![left.as_str(), right.as_str()],
        }
    }

    fn describe(&self) -> String {
        match self {
            Condition::Is(fact, value) => format!("Is({fact}, {value:?})"),
            Condition::AtLeast(fact, than) => format!("AtLeast({fact}, {than})"),
            Condition::AtMost(fact, than) => format!("AtMost({fact}, {than})"),
            Condition::Compare(left, op, right) => format!("Compare({left}, {}, {right})", op.as_str()),
        }
    }

    /// As data: `{fact, value}` for `Is`, `{fact, at_least}` or `{fact, at_most}`, `{left, op, right}`.
    pub fn to_value(&self) -> Value {
        match self {
            Condition::Is(fact, value) => Value::map([("fact", fact.as_str().into()), ("value", value.clone())]),
            Condition::AtLeast(fact, than) => Value::map([("fact", fact.as_str().into()), ("at_least", Value::Int(*than))]),
            Condition::AtMost(fact, than) => Value::map([("fact", fact.as_str().into()), ("at_most", Value::Int(*than))]),
            Condition::Compare(left, op, right) => {
                Value::map([("left", left.as_str().into()), ("op", op.as_str().into()), ("right", right.as_str().into())])
            }
        }
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        let fact = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        if let (Some(left), Some(op), Some(right)) = (fact("left"), v.get("op").and_then(Value::as_str), fact("right")) {
            return Ok(Condition::Compare(left, CompareOp::parse(op)?, right));
        }
        match (fact("fact"), v.get("at_least").and_then(Value::as_int), v.get("at_most").and_then(Value::as_int), v.get("value")) {
            (Some(f), Some(n), _, _) => Ok(Condition::AtLeast(f, n)),
            (Some(f), _, Some(n), _) => Ok(Condition::AtMost(f, n)),
            (Some(f), None, None, Some(value)) => Ok(Condition::Is(f, value.clone())),
            _ => Err(bad(&format!("not a condition: {v:?}"))),
        }
    }
}

/// A goal: the conditions that must all hold on a state for a plan to have reached it. From a `GoapState`
/// (the compatible mode: each entry an exact `Is`) or from a list of `Condition`s.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Goal(pub Vec<Condition>);

impl From<GoapState> for Goal {
    fn from(state: GoapState) -> Self {
        Goal(state.into_iter().map(|(fact, value)| Condition::Is(fact.to_string(), value)).collect())
    }
}

impl From<Vec<Condition>> for Goal {
    fn from(conditions: Vec<Condition>) -> Self {
        Goal(conditions)
    }
}

impl Goal {
    /// The conditions, all of which must hold.
    pub fn conditions(&self) -> &[Condition] {
        &self.0
    }
}

/// The integer a fact holds, when it holds a known one.
fn integer(state: &GoapState, fact: &str) -> Option<i64> {
    match state.get(fact) {
        Some(Value::Int(n)) => Some(*n),
        _ => None,
    }
}

/// One effect of an action on a state (spec 16; OR-01.T1). `Set` is the assignment the library has always had.
/// `Add` is an arithmetic transformation: the fact's integer plus `delta` within the declared limits, by
/// `model::add_within_limits`, the one definition the hypothetical model's `FactChange::Add` uses too: the sum
/// saturates at the integer type's bounds, is held at a declared maximum, and is refused below a declared minimum
/// (`PreconditionFailed`); a minimum above the maximum is refused (`InvalidSchema`).
///
/// Unknown values have a defined behaviour (OR-01.T2; spec 5: "Distinguish unknown, absent, null, false, and
/// zero"): an `Add` to an absent fact, or one holding `Value::Unknown`, starts from the effect's declared `default`
/// and, with none declared, is refused with `UnknownReference`, as the model refuses an Add to a fact neither
/// observed nor assumed. An unknown is never read as zero. An `Add` to a fact of another type is refused with
/// `InvalidSchema` (and a problem that can give a number's fact another type is refused by `GoapSearch::new`). A
/// refused effect leaves the state as it was; in a plan, the action is not applicable there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Set(String, Value),
    Add { fact: String, delta: i64, min: Option<i64>, max: Option<i64>, default: Option<i64> },
}

impl Effect {
    /// Applies the effect to `state` in place, or refuses it and leaves `state` as it was.
    pub fn apply(&self, state: &mut GoapState) -> Result<()> {
        match self {
            Effect::Set(fact, value) => {
                state.insert(fact.into(), value.clone());
            }
            Effect::Add { fact, delta, min, max, default } => {
                let base = match state.get(fact.as_str()) {
                    Some(Value::Int(n)) => *n,
                    None | Some(Value::Unknown) => default.ok_or_else(|| {
                        NexusError::new(ErrorCode::UnknownReference, format!("Add({fact}, {delta}): {fact} is unknown and the effect declares no default"))
                    })?,
                    Some(other) => return Err(bad(&format!("Add({fact}, {delta}): {fact} holds {other:?}, not an integer"))),
                };
                let next = add_within_limits(base, *delta, *min, *max)
                    .map_err(|e| NexusError::new(e.code, format!("Add({fact}, {delta}): {}", e.message)))?;
                state.insert(fact.into(), Value::Int(next));
            }
        }
        Ok(())
    }

    /// The facts this effect reads or writes as numbers.
    fn numeric_facts(&self) -> Vec<&str> {
        match self {
            Effect::Set(..) => Vec::new(),
            Effect::Add { fact, .. } => vec![fact.as_str()],
        }
    }

    fn describe(&self) -> String {
        match self {
            Effect::Set(fact, value) => format!("Set({fact}, {value:?})"),
            Effect::Add { fact, delta, .. } => format!("Add({fact}, {delta})"),
        }
    }

    /// As data: `{fact, set}` for `Set`, `{fact, add, min?, max?, default?}` for `Add`.
    pub fn to_value(&self) -> Value {
        match self {
            Effect::Set(fact, value) => Value::map([("fact", fact.as_str().into()), ("set", value.clone())]),
            Effect::Add { fact, delta, min, max, default } => {
                let mut m = vec![("fact", Value::from(fact.as_str())), ("add", Value::Int(*delta))];
                if let Some(lo) = min {
                    m.push(("min", Value::Int(*lo)));
                }
                if let Some(hi) = max {
                    m.push(("max", Value::Int(*hi)));
                }
                if let Some(d) = default {
                    m.push(("default", Value::Int(*d)));
                }
                Value::map(m)
            }
        }
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        let fact = v.get("fact").and_then(Value::as_str).ok_or_else(|| bad(&format!("an effect names its fact: {v:?}")))?;
        let bound = |k: &str| -> Result<Option<i64>> {
            match v.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Int(n)) => Ok(Some(*n)),
                Some(other) => Err(bad(&format!("effect on {fact}: {k} must be an integer, not {other:?}"))),
            }
        };
        match (v.get("set"), v.get("add")) {
            (Some(value), None) => Ok(Effect::Set(fact.into(), value.clone())),
            (None, Some(Value::Int(delta))) => Ok(Effect::Add { fact: fact.into(), delta: *delta, min: bound("min")?, max: bound("max")?, default: bound("default")? }),
            _ => Err(bad(&format!("not an effect (one of set, or add with an integer): {v:?}"))),
        }
    }
}

/// One planning action. `preconditions` are the `Condition`s that must all hold for the action to apply, and
/// `effects` the `Effect`s it applies in order; the action applies only where every effect is defined (an `Add`
/// to an unknown with no declared default, or one that would cross its minimum, makes it not applicable).
/// `requires_present` declares that the action applies only where every fact it compares or adds to is present,
/// so that not even an `Add`'s declared default stands in for an unknown (OR-01.T2).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GoapAction {
    pub id: String,
    pub cost: i64,
    pub preconditions: Vec<Condition>,
    pub effects: Vec<Effect>,
    pub requires_present: bool,
}

impl GoapAction {
    /// An action in the compatible mode: each precondition entry an exact `Is`, each effect entry a `Set`.
    pub fn exact(id: &str, cost: i64, preconditions: GoapState, effects: GoapState) -> Self {
        GoapAction {
            id: id.into(),
            cost,
            preconditions: preconditions.into_iter().map(|(fact, value)| Condition::Is(fact.to_string(), value)).collect(),
            effects: effects.into_iter().map(|(fact, value)| Effect::Set(fact.to_string(), value)).collect(),
            requires_present: false,
        }
    }

    pub fn applicable(&self, state: &GoapState) -> bool {
        self.successor(state).is_some()
    }

    /// The state after the action's effects, in order, or the refusal of the first effect that is not defined there
    /// (`Effect::apply`). The input is not mutated. Preconditions are not checked here: see `applicable`.
    pub fn apply(&self, state: &GoapState) -> Result<GoapState> {
        let mut next = state.clone();
        for e in &self.effects {
            e.apply(&mut next)?;
        }
        Ok(next)
    }

    /// The state the action leads to from `state`, when it is applicable there.
    fn successor(&self, state: &GoapState) -> Option<GoapState> {
        let ready = self.preconditions.iter().all(|c| c.holds(state))
            && (!self.requires_present || self.numeric_facts().iter().all(|f| integer(state, f).is_some()));
        if ready {
            self.apply(state).ok()
        } else {
            None
        }
    }

    /// As data: `{id, cost, preconditions, effects, requires_present}`, each condition and effect in its own data form.
    pub fn to_value(&self) -> Value {
        Value::map([
            ("id", self.id.as_str().into()),
            ("cost", Value::Int(self.cost)),
            ("preconditions", Value::List(self.preconditions.iter().map(Condition::to_value).collect())),
            ("effects", Value::List(self.effects.iter().map(Effect::to_value).collect())),
            ("requires_present", Value::Bool(self.requires_present)),
        ])
    }

    /// From `to_value`'s form. `preconditions`, `effects` and `requires_present` may be omitted (none, none, false).
    pub fn from_value(v: &Value) -> Result<Self> {
        let id = v.get("id").and_then(Value::as_str).ok_or_else(|| bad(&format!("a GOAP action names its id: {v:?}")))?;
        let cost = v.get("cost").and_then(Value::as_int).ok_or_else(|| bad(&format!("GOAP action {id} declares an integer cost")))?;
        let list = |k: &str| -> Result<&[Value]> {
            match v.get(k) {
                None | Some(Value::Null) => Ok(&[]),
                Some(Value::List(items)) => Ok(items),
                Some(other) => Err(bad(&format!("GOAP action {id}: {k} must be a list, not {other:?}"))),
            }
        };
        let requires_present = match v.get("requires_present") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(other) => return Err(bad(&format!("GOAP action {id}: requires_present must be a Boolean, not {other:?}"))),
        };
        Ok(GoapAction {
            id: id.into(),
            cost,
            preconditions: list("preconditions")?.iter().map(Condition::from_value).collect::<Result<_>>()?,
            effects: list("effects")?.iter().map(Effect::from_value).collect::<Result<_>>()?,
            requires_present,
        })
    }

    /// The facts this action compares or adds to.
    pub fn numeric_facts(&self) -> Vec<&str> {
        let mut facts: Vec<&str> = self.preconditions.iter().flat_map(Condition::numeric_facts).collect();
        facts.extend(self.effects.iter().flat_map(Effect::numeric_facts));
        facts
    }
}

/// Refuses what the defined behaviour cannot make sense of, before any step is spent: a negative cost, an `Add`
/// whose minimum exceeds its maximum, and a fact read as a number that the problem gives another type (OR-01.T2:
/// "a type mismatch ... is refused when the action is defined or validated, with a named code"). A fact is given a
/// type by the initial state or by any action's assignment; a number's fact must be an integer or `Unknown`
/// there. The code is `InvalidSchema` and the message names the action or goal, the condition or effect, the
/// fact and the type held.
fn validate_problem(initial: &GoapState, goal: &[Condition], actions: &[GoapAction]) -> Result<()> {
    let mut assigned: Vec<(&str, &Value, &str)> = Vec::new();
    let is_integer_or_unknown = |v: &Value| matches!(v, Value::Int(_) | Value::Unknown);
    for a in actions {
        if a.cost < 0 {
            return Err(bad(&format!("GOAP action {} has negative cost {}", a.id, a.cost)));
        }
        for e in &a.effects {
            match e {
                Effect::Set(fact, value) => assigned.push((fact.as_str(), value, a.id.as_str())),
                Effect::Add { fact, min: Some(lo), max: Some(hi), .. } if lo > hi => {
                    return Err(bad(&format!("GOAP action {}: Add to {fact} has minimum {lo} above maximum {hi}", a.id)));
                }
                _ => {}
            }
        }
    }
    let check = |owner: &str, what: &str, fact: &str| -> Result<()> {
        if let Some(v) = initial.get(fact) {
            if !is_integer_or_unknown(v) {
                return Err(bad(&format!("GOAP {owner}: {what} needs an integer fact, but {fact} holds {v:?} in the initial state")));
            }
        }
        for (f, v, setter) in &assigned {
            if *f == fact && !is_integer_or_unknown(v) {
                return Err(bad(&format!("GOAP {owner}: {what} needs an integer fact, but action {setter} assigns {v:?} to {fact}")));
            }
        }
        Ok(())
    };
    for a in actions {
        let owner = format!("action {}", a.id);
        for c in &a.preconditions {
            for f in c.numeric_facts() {
                check(&owner, &c.describe(), f)?;
            }
        }
        for e in &a.effects {
            for f in e.numeric_facts() {
                check(&owner, &e.describe(), f)?;
            }
        }
    }
    for c in goal {
        for f in c.numeric_facts() {
            check("goal", &c.describe(), f)?;
        }
    }
    Ok(())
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
    goal: Goal,
    /// Priority queue: (f_cost, g_cost, path, state)
    open: BTreeSet<(i64, i64, Vec<String>, GoapState)>,
    best_g: BTreeMap<GoapState, i64>,
    pub expansions: u64,
    finished: Option<GoapOutcome>,
}

impl GoapSearch {
    /// A search from `initial` to a state that holds every goal condition: a `Goal`, from a `GoapState`
    /// whose entries are exact equalities (the compatible mode) or from a list of `Condition`s. The actions
    /// and the goal are validated against the problem first (`validate_problem`).
    pub fn new(initial: GoapState, goal: impl Into<Goal>, mut actions: Vec<GoapAction>) -> Result<Self> {
        let goal = goal.into();
        validate_problem(&initial, goal.conditions(), &actions)?;
        actions.sort_by(|a, b| a.id.cmp(&b.id));
        let h = heuristic(&initial, &goal);
        let mut open = BTreeSet::new();
        open.insert((h, 0, Vec::new(), initial.clone()));
        let mut best_g = BTreeMap::new();
        best_g.insert(initial, 0);
        Ok(GoapSearch { actions, goal, open, best_g, expansions: 0, finished: None })
    }

    /// Advances the search by at most `slice_expansions` node expansions, the documented safe point being between
    /// two expansions. A slice that ends with nothing left to expand (only entries a cheaper path has superseded) has
    /// finished the proof: the outcome is `ProvenInfeasible` with no further expansion spent.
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
            if self.goal.conditions().iter().all(|c| c.holds(&state)) {
                let res = GoapOutcome::Solved { plan: path, cost: g, expansions: self.expansions };
                self.finished = Some(res.clone());
                return res;
            }
            for act in &self.actions {
                let Some(next) = act.successor(&state) else {
                    continue;
                };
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
        while let Some((_, g, _, state)) = self.open.first() {
            if self.best_g.get(state).map_or(false, |&bg| *g > bg) {
                self.open.pop_first();
            } else {
                break;
            }
        }
        if self.open.is_empty() {
            let res = GoapOutcome::ProvenInfeasible { expansions: self.expansions };
            self.finished = Some(res.clone());
            return res;
        }
        GoapOutcome::BudgetExhausted { expansions: self.expansions }
    }
}

impl GoapOutcome {
    /// As data: `{kind: solved, plan, cost, expansions}`, `{kind: proven_infeasible, expansions}` or
    /// `{kind: budget_exhausted, expansions}`.
    pub fn to_value(&self) -> Value {
        match self {
            GoapOutcome::Solved { plan, cost, expansions } => Value::map([
                ("kind", "solved".into()),
                ("plan", Value::List(plan.iter().map(|s| s.as_str().into()).collect())),
                ("cost", Value::Int(*cost)),
                ("expansions", Value::Int(*expansions as i64)),
            ]),
            GoapOutcome::ProvenInfeasible { expansions } => {
                Value::map([("kind", "proven_infeasible".into()), ("expansions", Value::Int(*expansions as i64))])
            }
            GoapOutcome::BudgetExhausted { expansions } => {
                Value::map([("kind", "budget_exhausted".into()), ("expansions", Value::Int(*expansions as i64))])
            }
        }
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        let expansions = count(v, "expansions")?;
        match v.get("kind").and_then(Value::as_str) {
            Some("solved") => Ok(GoapOutcome::Solved {
                plan: strings(v.get("plan"), "a solved outcome's plan")?,
                cost: v.get("cost").and_then(Value::as_int).ok_or_else(|| bad("a solved outcome has an integer cost"))?,
                expansions,
            }),
            Some("proven_infeasible") => Ok(GoapOutcome::ProvenInfeasible { expansions }),
            Some("budget_exhausted") => Ok(GoapOutcome::BudgetExhausted { expansions }),
            _ => Err(bad(&format!("not a GOAP outcome: {v:?}"))),
        }
    }
}

/// A non-negative integer under `key`.
fn count(v: &Value, key: &str) -> Result<u64> {
    match v.get(key) {
        Some(Value::Int(n)) if *n >= 0 => Ok(*n as u64),
        other => Err(bad(&format!("{key} must be a non-negative integer, not {other:?}"))),
    }
}

/// A list of strings, or the refusal naming `what`.
fn strings(v: Option<&Value>, what: &str) -> Result<Vec<String>> {
    v.and_then(Value::as_list)
        .ok_or_else(|| bad(&format!("{what} is a list of strings")))?
        .iter()
        .map(|s| s.as_str().map(str::to_string).ok_or_else(|| bad(&format!("{what} is a list of strings"))))
        .collect()
}

/// A GOAP state as data: the map of its facts.
fn state_from_value(v: Option<&Value>) -> Result<GoapState> {
    v.and_then(Value::as_map).cloned().ok_or_else(|| bad("a GOAP state is a map of facts"))
}

impl GoapSearch {
    /// The search's continuation as data (spec 19: a checkpoint holds the "continuation state"): the actions in the
    /// order the search tries them, the goal, the open set in its order (`{f, g, path, state}` each), the best cost
    /// found to each state (`{state, g}` each), the expansions spent and the outcome once there is one. `from_value`
    /// reads it back into a search that continues exactly where this one stands: the same expansions in the same
    /// order, so a restored search reaches the plan, the proof or the exhaustion the uninterrupted one reaches.
    pub fn to_value(&self) -> Value {
        Value::map([
            ("actions", Value::List(self.actions.iter().map(GoapAction::to_value).collect())),
            ("goal", Value::List(self.goal.conditions().iter().map(Condition::to_value).collect())),
            (
                "open",
                Value::List(
                    self.open
                        .iter()
                        .map(|(f, g, path, state)| {
                            Value::map([
                                ("f", Value::Int(*f)),
                                ("g", Value::Int(*g)),
                                ("path", Value::List(path.iter().map(|s| s.as_str().into()).collect())),
                                ("state", Value::Map(state.clone().into())),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "best_g",
                Value::List(self.best_g.iter().map(|(state, g)| Value::map([("state", Value::Map(state.clone().into())), ("g", Value::Int(*g))])).collect()),
            ),
            ("expansions", Value::Int(self.expansions as i64)),
            ("finished", self.finished.as_ref().map_or(Value::Null, GoapOutcome::to_value)),
        ])
    }

    /// From `to_value`'s form. The actions and the goal are validated as `GoapSearch::new` validates them; anything
    /// malformed is refused with `InvalidSchema`.
    pub fn from_value(v: &Value) -> Result<Self> {
        let list = |k: &str| v.get(k).and_then(Value::as_list).ok_or_else(|| bad(&format!("a GOAP search's {k} is a list")));
        let actions = list("actions")?.iter().map(GoapAction::from_value).collect::<Result<Vec<_>>>()?;
        let goal = Goal(list("goal")?.iter().map(Condition::from_value).collect::<Result<Vec<_>>>()?);
        let int = |e: &Value, k: &str| e.get(k).and_then(Value::as_int).ok_or_else(|| bad(&format!("a GOAP search entry's {k} is an integer")));
        let mut open = BTreeSet::new();
        for e in list("open")? {
            open.insert((int(e, "f")?, int(e, "g")?, strings(e.get("path"), "a GOAP search entry's path")?, state_from_value(e.get("state"))?));
        }
        let mut best_g = BTreeMap::new();
        for e in list("best_g")? {
            best_g.insert(state_from_value(e.get("state"))?, int(e, "g")?);
        }
        validate_problem(&GoapState::new(), goal.conditions(), &actions)?;
        let finished = match v.get("finished") {
            None | Some(Value::Null) => None,
            Some(o) => Some(GoapOutcome::from_value(o)?),
        };
        Ok(GoapSearch { actions, goal, open, best_g, expansions: count(v, "expansions")?, finished })
    }
}

/// The admissible heuristic (spec 16.1: "bounded search with an admissible heuristic when optimality is
/// requested"): zero, so the search is uniform-cost by action cost and the first goal state popped is a
/// minimum-cost one, with zero-cost actions and with actions that take several goal facts at once. A count
/// of unsatisfied goal facts is not admissible in either case (OR-01.T3). A typed goal has no distance to
/// measure either: a threshold or a relation between two facts is met or not.
fn heuristic(_state: &GoapState, _goal: &Goal) -> i64 {
    0
}

/// Direct one-shot GOAP planning helper (D-03).
pub fn plan_goap(initial: GoapState, goal: impl Into<Goal>, actions: Vec<GoapAction>, max_expansions: u64) -> Result<GoapOutcome> {
    let mut s = GoapSearch::new(initial, goal, actions)?;
    Ok(s.step(max_expansions))
}

/// The goal as data in a context payload: a map of fact values (the compatible mode, each entry an exact `Is`),
/// or a list of conditions in `Condition::to_value`'s form.
fn goal_from_value(v: Option<&Value>) -> Result<Goal> {
    match v {
        None | Some(Value::Null) => Ok(Goal::default()),
        Some(Value::Map(m)) => Ok(Goal::from(m.clone().into_inner())),
        Some(Value::List(items)) => Ok(Goal(items.iter().map(Condition::from_value).collect::<Result<_>>()?)),
        Some(other) => Err(bad(&format!("GOAP goal must be a map of fact values or a list of conditions, not {other:?}"))),
    }
}

/// The context schema `GoapProvider` declares: what a planning job's context holds, and how time and resource
/// constraints enter it (a `clock` fact set to the logical tick, durations as Adds to it, a deadline as `AtMost(clock,
/// tick)`; a resource as a fact spent by an Add with `min: 0`). Published in `schemas/goap_planning_context.md`.
pub const GOAP_PLANNING_CONTEXT: &str = "oracle:goap_planning_context@1";

/// The schema of `GoapProvider`'s exported state (spec 7: a descriptor's `state_schema`): `{schema, jobs: [{context,
/// search}]}`, each job's context and its search's continuation (`GoapSearch::to_value`).
pub const GOAP_PROVIDER_STATE: &str = "oracle:goap_state@1";

/// Resumable GOAP `DecisionProvider` (Phase 3 / D-14). Its context is `GOAP_PLANNING_CONTEXT`. Its jobs survive a
/// checkpoint (spec 19, D-26): `export_state` writes each job's context and search continuation, and `restore_state`
/// reads them back, so a job mid-search at a checkpoint continues after a restore to the disposition it would have
/// reached.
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
        desc.context_schemas = vec![GOAP_PLANNING_CONTEXT.into()];
        desc.state_schema = Some(GOAP_PROVIDER_STATE.into());
        Ok(GoapProvider { desc, actions, jobs: BTreeMap::new() })
    }
}

impl DecisionProvider for GoapProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        self.desc.clone()
    }

    /// The job plans over the provider's configured actions and any the context gives as data (`payload.actions`, a
    /// list in `GoapAction::to_value`'s form). An action id given twice is refused with `DuplicateConflict`; the
    /// problem is then validated as a whole (`GoapSearch::new`).
    fn begin(&mut self, ctx: &DecisionContext) -> Result<()> {
        let init = ctx.payload.get("initial").and_then(Value::as_map).cloned().unwrap_or_default();
        let goal = goal_from_value(ctx.payload.get("goal"))?;
        let mut actions = self.actions.clone();
        match ctx.payload.get("actions") {
            None | Some(Value::Null) => {}
            Some(Value::List(items)) => {
                for item in items {
                    let a = GoapAction::from_value(item)?;
                    if actions.iter().any(|known| known.id == a.id) {
                        return Err(NexusError::new(ErrorCode::DuplicateConflict, format!("GOAP action {} is defined twice", a.id)));
                    }
                    actions.push(a);
                }
            }
            Some(other) => return Err(bad(&format!("GOAP actions must be a list of actions, not {other:?}"))),
        }
        let search = GoapSearch::new(init, goal, actions)?;
        self.jobs.insert(ctx.job_id.clone(), (ctx.clone(), search));
        Ok(())
    }

    fn advance(&mut self, job_id: &str, slice: &WorkBudget) -> Result<DecisionResult> {
        let (ctx, search) = self
            .jobs
            .get_mut(job_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
        // Spec 12: "A provider shall stop at a documented safe point before exceeding a hard work limit." The job's
        // budget (its context's `node_expansion`) and the budget left that the slice carries are hard limits; the
        // slice's per-call limit (at least one) is spent only within them.
        let unit = "node_expansion";
        let total = ctx.budget.limit_for(unit);
        let mut job_left = slice.remaining_for(unit);
        if total > 0 {
            let own = total.saturating_sub(search.expansions);
            job_left = Some(job_left.map_or(own, |left| left.min(own)));
        }
        let per_call = slice.limit_for(unit).max(1);
        let allowed = job_left.map_or(per_call, |left| per_call.min(left));
        let before = search.expansions;
        let outcome = search.step(allowed);
        let left_after = job_left.map(|left| left.saturating_sub(search.expansions - before));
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
                let mut r = DecisionResult::completed(ctx, &format!("res:goap:{job_id}"), ResultKind::Wait, Value::Null);
                r.work_used = work;
                if left_after == Some(0) {
                    r.status = JobStatus::BudgetExhausted;
                    r.reason_code = "BUDGET_EXHAUSTED_NO_PROOF".into();
                } else {
                    // Spec 10: "A partial result shall identify its completeness, dependencies, validity, and
                    // required continuation." A search in progress has no plan yet, so no executable prefix; its
                    // validity is the context's frontier, which the result carries.
                    r.status = JobStatus::Partial;
                    r.reason_code = "SLICE_COMPLETE".into();
                    let mut progress = vec![
                        ("expansions", Value::Int(search.expansions as i64)),
                        ("work_unit", "node_expansion".into()),
                        ("continuation", crate::protocol::messages::ADVANCE.into()),
                        ("executable_prefix", Value::List(Vec::new())),
                    ];
                    if let Some(left) = left_after {
                        progress.push(("remaining_budget", Value::Int(left as i64)));
                    }
                    r.proposal = Value::map(progress);
                }
                Ok(r)
            }
        }
    }

    fn cancel(&mut self, job_id: &str) -> Result<()> {
        self.jobs.remove(job_id);
        Ok(())
    }

    /// `{schema: GOAP_PROVIDER_STATE, jobs: [{context, search}]}` (spec 19: "job contexts ..., continuation state").
    fn export_state(&self) -> Value {
        Value::map([
            ("schema", GOAP_PROVIDER_STATE.into()),
            (
                "jobs",
                Value::List(self.jobs.values().map(|(ctx, search)| Value::map([("context", ctx.to_value()), ("search", search.to_value())])).collect()),
            ),
        ])
    }

    /// Reads `export_state`'s form whole before replacing the jobs, so a malformed state changes nothing. A state of
    /// another schema is refused with `InvalidSchema` (spec 19: "A provider shall support explicit state migration or
    /// rejection of incompatible checkpoints"); `Null`, a checkpoint with no GOAP state, restores no jobs.
    fn restore_state(&mut self, state: &Value) -> Result<()> {
        if *state == Value::Null {
            self.jobs.clear();
            return Ok(());
        }
        match state.get("schema").and_then(Value::as_str) {
            Some(GOAP_PROVIDER_STATE) => {}
            other => return Err(bad(&format!("GOAP provider state of schema {other:?} is not {GOAP_PROVIDER_STATE}"))),
        }
        let mut jobs = BTreeMap::new();
        for j in state.get("jobs").and_then(Value::as_list).ok_or_else(|| bad("GOAP provider state lists its jobs"))? {
            let ctx = DecisionContext::from_value(j.get("context").ok_or_else(|| bad("a GOAP job has its context"))?)?;
            let search = GoapSearch::from_value(j.get("search").ok_or_else(|| bad("a GOAP job has its search"))?)?;
            jobs.insert(ctx.job_id.clone(), (ctx, search));
        }
        self.jobs = jobs;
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
            if state.get(key.as_str()) == Some(expected) {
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

/// One root action's estimate and visit statistics from `mcts_estimates` (spec 16: MCTS gives "Candidate
/// estimates and visit statistics"). `outcomes` is the distribution the rollouts observed: each evaluated outcome,
/// from the root player's perspective, with the number of rollouts that ended in it. `mean` is the integer mean of
/// those outcomes (rounded toward zero), `None` when the action was never evaluated. `refused` is true when the model
/// refused the action at the root (it is then never evaluated).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateEstimate<A> {
    pub action: A,
    pub visits: u64,
    pub total: i64,
    pub mean: Option<i64>,
    pub outcomes: BTreeMap<i64, u64>,
    pub refused: bool,
}

impl<A> CandidateEstimate<A> {
    /// The candidate's value under `policy`, `None` when it was never evaluated.
    pub fn value(&self, policy: RiskPolicy) -> Option<i64> {
        match policy {
            RiskPolicy::Mean => self.mean,
            RiskPolicy::WorstOutcome => self.outcomes.keys().next().copied(),
        }
    }
}

/// How the estimates of uncertain alternatives are compared (OR-02, the correction: "Define work limits, risk
/// evaluation and the treatment of incomplete results"). Declared by the caller; neither is a scoring formula of the
/// model's, both read only the outcome distribution the rollouts observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiskPolicy {
    /// Risk-neutral: the highest mean outcome.
    Mean,
    /// Risk-averse: the highest worst observed outcome (maximin over the observed distribution).
    WorstOutcome,
}

impl RiskPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            RiskPolicy::Mean => "mean",
            RiskPolicy::WorstOutcome => "worst_outcome",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "mean" => Ok(RiskPolicy::Mean),
            "worst_outcome" => Ok(RiskPolicy::WorstOutcome),
            other => Err(bad(&format!("unknown risk policy {other:?} (mean or worst_outcome)"))),
        }
    }
}

/// What an MCTS evaluation established (spec 16.1: "Every algorithm shall return a disposition that reflects the
/// actual search result"; "Return a best-known result only when a valid candidate exists").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MctsDisposition {
    /// Every root action was evaluated, or refused by the model, and at least one was evaluated.
    Evaluated,
    /// The rollouts ran out before every root action the model takes was evaluated: the estimates are incomplete; a
    /// best-known candidate exists only if some action was evaluated.
    BudgetExhausted,
    /// No root action can be evaluated: the model has none, or refuses every one. There is no candidate.
    NoValidCandidate,
}

impl MctsDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            MctsDisposition::Evaluated => "evaluated",
            MctsDisposition::BudgetExhausted => "budget_exhausted",
            MctsDisposition::NoValidCandidate => "no_valid_candidate",
        }
    }
}

/// Every root action's estimate, in the model's enumeration order, the rollouts spent and the disposition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MctsEstimates<A> {
    pub candidates: Vec<CandidateEstimate<A>>,
    pub rollouts: u64,
    pub disposition: MctsDisposition,
}

impl<A: Clone> MctsEstimates<A> {
    /// The candidate with the highest mean; the first in enumeration order on a tie.
    pub fn best(&self) -> Option<&CandidateEstimate<A>> {
        self.best_by(RiskPolicy::Mean)
    }

    /// The evaluated candidate with the highest value under `policy`; the first in enumeration order on a tie. `None`
    /// when no candidate was evaluated: a best-known result only when a valid candidate exists.
    pub fn best_by(&self, policy: RiskPolicy) -> Option<&CandidateEstimate<A>> {
        let mut best: Option<(&CandidateEstimate<A>, i64)> = None;
        for c in &self.candidates {
            if let Some(v) = c.value(policy) {
                if best.map_or(true, |(_, b)| v > b) {
                    best = Some((c, v));
                }
            }
        }
        best.map(|(c, _)| c)
    }
}

/// Seeded flat Monte Carlo evaluation of each root action (spec 16.1: "MCTS shall define selection, expansion,
/// simulation, and backup policies"). Selection: the root actions in turn (round robin), so each gets an equal
/// share of `rollouts`. Expansion: the chosen root action applied to a fork of the model. Simulation: random
/// legal moves drawn from the search's own `BranchRng` (never the model's or a live stream), up to 32 moves or a
/// terminal state. Backup: the final state's evaluation for the root player is added to that action's total and
/// its outcome distribution. A root action the model refuses is marked `refused` and not evaluated (its rollout is
/// spent). Work limit: `rollouts`, the number of rollouts, each one root action. The model is never mutated: every
/// rollout runs on a fork. The disposition says whether every action was evaluated, the rollouts ran out first, or
/// no action can be evaluated.
pub fn mcts_estimates<M: HypotheticalModel>(model: &M, seed: u64, rollouts: u64) -> MctsEstimates<M::Action> {
    let mut search = MctsSearch::new(model, seed);
    search.step(model, rollouts);
    search.estimates()
}

/// `mcts_estimates` as a resumable search (D-14: "Sliced search produces equivalent result to unsliced search with the
/// same total work"): `step` runs more rollouts where the last one stopped, with the same selection order, the same
/// forks and the same random stream, so rollouts spent in slices of any size give the estimates of one call with
/// their total. The model is the caller's, passed to each step and never mutated; the search holds only its own
/// continuation (the root actions, their statistics, its stream and the rollouts done), which `to_value` writes and
/// `from_value` reads back against the same model.
#[derive(Clone, Debug)]
pub struct MctsSearch<A> {
    root_player: usize,
    candidates: Vec<CandidateEstimate<A>>,
    rng: BranchRng,
    /// The rollouts done so far.
    pub rollouts: u64,
}

impl<A: Clone + Ord + std::fmt::Debug> MctsSearch<A> {
    /// A search of `model`'s root actions under `seed`, no rollout done.
    pub fn new<M: HypotheticalModel<Action = A>>(model: &M, seed: u64) -> Self {
        let candidates = model
            .enumerate_actions(64)
            .into_iter()
            .map(|a| CandidateEstimate { action: a, visits: 0, total: 0, mean: None, outcomes: BTreeMap::new(), refused: false })
            .collect();
        MctsSearch { root_player: model.current_player(), candidates, rng: BranchRng::seeded(seed, "mcts_root"), rollouts: 0 }
    }

    /// Runs `rollouts` more rollouts on forks of `model`, which must be the model the search was made from. With no
    /// root action, nothing is spent.
    pub fn step<M: HypotheticalModel<Action = A>>(&mut self, model: &M, rollouts: u64) {
        if self.candidates.is_empty() {
            return;
        }
        for _ in 0..rollouts {
            let iter = self.rollouts;
            self.rollouts += 1;
            let idx = (iter as usize) % self.candidates.len();
            let mut sim = model.fork(&format!("mcts:{iter}"));
            if sim.apply(&self.candidates[idx].action).is_err() {
                self.candidates[idx].refused = true;
                continue;
            }
            let mut steps = 0;
            while !sim.is_terminal() && steps < 32 {
                let acts = sim.enumerate_actions(32);
                if acts.is_empty() {
                    break;
                }
                let pick = self.rng.below(acts.len() as u64) as usize;
                if sim.apply(&acts[pick]).is_err() {
                    break;
                }
                steps += 1;
            }
            let value = sim.evaluate(self.root_player);
            let c = &mut self.candidates[idx];
            c.total += value;
            c.visits += 1;
            *c.outcomes.entry(value).or_insert(0) += 1;
        }
    }

    /// The estimates the rollouts done so far give, with their disposition.
    pub fn estimates(&self) -> MctsEstimates<A> {
        let mut candidates = self.candidates.clone();
        for c in &mut candidates {
            c.mean = if c.visits > 0 { Some(c.total / c.visits as i64) } else { None };
        }
        let disposition = if candidates.iter().all(|c| c.refused) {
            MctsDisposition::NoValidCandidate
        } else if candidates.iter().any(|c| !c.refused && c.visits == 0) {
            MctsDisposition::BudgetExhausted
        } else {
            MctsDisposition::Evaluated
        };
        MctsEstimates { candidates, rollouts: self.rollouts, disposition }
    }

    /// The continuation as data: `{root_player, rollouts, rng: {state, draws}, candidates: [{action, visits, total,
    /// refused, outcomes: [{value, count}]}]}`, each action written by `encode`.
    pub fn to_value(&self, encode: impl Fn(&A) -> Value) -> Value {
        Value::map([
            ("root_player", Value::Int(self.root_player as i64)),
            ("rollouts", Value::Int(self.rollouts as i64)),
            ("rng", Value::map([("state", self.rng.state.to_string().into()), ("draws", Value::Int(self.rng.draws as i64))])),
            (
                "candidates",
                Value::List(
                    self.candidates
                        .iter()
                        .map(|c| {
                            Value::map([
                                ("action", encode(&c.action)),
                                ("visits", Value::Int(c.visits as i64)),
                                ("total", Value::Int(c.total)),
                                ("refused", Value::Bool(c.refused)),
                                (
                                    "outcomes",
                                    Value::List(c.outcomes.iter().map(|(v, n)| Value::map([("value", Value::Int(*v)), ("count", Value::Int(*n as i64))])).collect()),
                                ),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }

    /// Reads `to_value`'s form back against `model`, the model the search was made from: its root actions, written by
    /// `encode`, and its current player must be those the continuation names, or the continuation belongs to another
    /// model and is refused with `StaleCursor` (STALE_CONTEXT). Anything malformed is refused with `InvalidSchema`.
    pub fn from_value<M: HypotheticalModel<Action = A>>(v: &Value, model: &M, encode: impl Fn(&A) -> Value) -> Result<Self> {
        let int = |m: &Value, k: &str| m.get(k).and_then(Value::as_int).filter(|n| *n >= 0).ok_or_else(|| bad(&format!("an MCTS continuation's {k} is a non-negative integer")));
        let mut search = MctsSearch::new(model, 0);
        let stored = v.get("candidates").and_then(Value::as_list).ok_or_else(|| bad("an MCTS continuation lists its candidates"))?;
        let names: Vec<Value> = search.candidates.iter().map(|c| encode(&c.action)).collect();
        let stored_names: Vec<Value> = stored.iter().map(|c| c.get("action").cloned().unwrap_or(Value::Null)).collect();
        if names != stored_names || int(v, "root_player")? as usize != search.root_player {
            return Err(NexusError::new(
                ErrorCode::StaleCursor,
                format!("STALE_CONTEXT: the model no longer offers the root actions the search was evaluating ({stored_names:?}, now {names:?})"),
            ));
        }
        for (c, sv) in search.candidates.iter_mut().zip(stored) {
            c.visits = int(sv, "visits")? as u64;
            c.total = sv.get("total").and_then(Value::as_int).ok_or_else(|| bad("an MCTS candidate's total is an integer"))?;
            c.refused = sv.get("refused").and_then(Value::as_bool).ok_or_else(|| bad("an MCTS candidate's refused is a Boolean"))?;
            for o in sv.get("outcomes").and_then(Value::as_list).ok_or_else(|| bad("an MCTS candidate lists its outcomes"))? {
                let value = o.get("value").and_then(Value::as_int).ok_or_else(|| bad("an MCTS outcome's value is an integer"))?;
                c.outcomes.insert(value, int(o, "count")? as u64);
            }
        }
        let rng = v.get("rng").ok_or_else(|| bad("an MCTS continuation has its stream"))?;
        search.rng = BranchRng {
            state: rng.get("state").and_then(Value::as_str).and_then(|s| s.parse().ok()).ok_or_else(|| bad("an MCTS stream's state is a decimal string"))?,
            draws: int(rng, "draws")? as u64,
        };
        search.rollouts = int(v, "rollouts")? as u64;
        Ok(search)
    }
}

/// The best root action by `mcts_estimates` under the mean, with its mean as the score.
pub fn mcts_search<M: HypotheticalModel>(model: &M, seed: u64, rollouts: u64) -> SearchResult<M::Action> {
    mcts_search_with(model, seed, rollouts, RiskPolicy::Mean)
}

/// The best root action by `mcts_estimates` under `policy`, with its value as the score. `best_action` is `None` when
/// no root action was evaluated (spec 16.1: "Return a best-known result only when a valid candidate exists"), with
/// score 0; `budget_exhausted` is true when the rollouts ran out before every root action the model takes was
/// evaluated, so `None` with `budget_exhausted` false means no action can be evaluated at all.
pub fn mcts_search_with<M: HypotheticalModel>(model: &M, seed: u64, rollouts: u64, policy: RiskPolicy) -> SearchResult<M::Action> {
    let estimates = mcts_estimates(model, seed, rollouts);
    let best = estimates.best_by(policy);
    SearchResult {
        best_action: best.map(|c| c.action.clone()),
        score: best.and_then(|c| c.value(policy)).unwrap_or(0),
        nodes_visited: estimates.rollouts,
        budget_exhausted: estimates.disposition == MctsDisposition::BudgetExhausted,
    }
}

pub const MCTS_PROVIDER_STATE: &str = "oracle:mcts_state@1";

type ModelBuilder<M> = std::sync::Arc<dyn Fn(&DecisionContext) -> Result<M> + Send + Sync>;
type ActionEncoder<A> = std::sync::Arc<dyn Fn(&A) -> Value + Send + Sync>;

/// MCTS as a `DecisionProvider` (spec 16: "Each module shall expose a direct library API and an optional
/// decision-provider adapter"; spec 28.5: "Verify identical algorithm results for equivalent input supplied through
/// the provider adapter"). The host gives the provider two functions: one builds the job's model from its context (the
/// host's own model, or a `ProviderModel` read from a world), and one writes a model action as data. At `begin` the
/// model is built, so a context the host cannot model is refused there, and `payload.risk_policy` (`mean`, the default,
/// or `worst_outcome`) is read. The work unit is `rollout`, and the job is resumable (spec 11.2, 12):
/// - with a job budget of rollouts (`context.budget.rollout`), each `advance` runs as many more rollouts of one
///   `MctsSearch`, seeded with the context's `random_seed`, as the slice allows (`WorkBudget::allowed_for`: the
///   per-call limit held to the job budget left), so the job spends exactly its budget in slices of any size and ends
///   with the estimates of `mcts_estimates(model, seed, budget)`; while rollouts remain it is `partial` (kind `wait`,
///   reason `SLICE_COMPLETE`, naming its rollouts, the work unit, the budget left, the continuation and the disposition
///   so far); `work_used` is cumulative;
/// - with no job budget of rollouts, the first slice's allowance is the job's whole budget (an immediate job).
/// When the budget is spent, or no root action can be evaluated, the job's result is:
/// - every action evaluated: `completed`, an `action_proposal` `{action, risk_policy, disposition, complete,
///   estimates}`, reason `BEST_ESTIMATE`, the score the best action's value (scale `oracle:mcts_mean@1` or
///   `oracle:mcts_worst_outcome@1`);
/// - the budget ran out first: `budget_exhausted`, with the best-known proposal if an action was evaluated (reason
///   `BUDGET_EXHAUSTED_BEST_KNOWN`, `complete` false) and `no_decision` if none was (`BUDGET_EXHAUSTED_NO_CANDIDATE`);
/// - no action can be evaluated: `completed`, `no_decision`, reason `NO_VALID_CANDIDATE`.
/// That result is final: a later `advance` returns it and spends nothing. Each estimate is `{action, visits, total,
/// mean, refused, outcomes: [{value, count}]}`.
///
/// Jobs survive a checkpoint (spec 19: "job contexts or restorable references, ..., continuation state"; D-26):
/// `export_state` writes, per job, its context (the restorable reference to its model), its policy, the model's
/// `hash`, the search continuation (`MctsSearch::to_value`) and its final result if it has one, under the schema
/// `MCTS_PROVIDER_STATE`; `restore_state` rebuilds each job's model from its context with the host's function and
/// refuses, `StaleCursor` (STALE_CONTEXT), a job whose rebuilt model has another hash or other root actions.
pub struct MctsProvider<M: HypotheticalModel> {
    desc: ProviderDescriptor,
    build: ModelBuilder<M>,
    encode: ActionEncoder<M::Action>,
    jobs: BTreeMap<String, MctsJob<M>>,
}

struct MctsJob<M: HypotheticalModel> {
    ctx: DecisionContext,
    model: M,
    model_hash: String,
    policy: RiskPolicy,
    search: MctsSearch<M::Action>,
    done: Option<DecisionResult>,
}

impl<M: HypotheticalModel> Clone for MctsJob<M> {
    fn clone(&self) -> Self {
        MctsJob {
            ctx: self.ctx.clone(),
            model: self.model.clone(),
            model_hash: self.model_hash.clone(),
            policy: self.policy,
            search: self.search.clone(),
            done: self.done.clone(),
        }
    }
}

impl<M: HypotheticalModel> Clone for MctsProvider<M> {
    fn clone(&self) -> Self {
        MctsProvider { desc: self.desc.clone(), build: self.build.clone(), encode: self.encode.clone(), jobs: self.jobs.clone() }
    }
}

impl<M: HypotheticalModel> MctsProvider<M> {
    pub fn new(
        id: &str,
        build: impl Fn(&DecisionContext) -> Result<M> + Send + Sync + 'static,
        encode: impl Fn(&M::Action) -> Value + Send + Sync + 'static,
    ) -> Result<Self> {
        let mut desc = ProviderDescriptor::new(id, "1.0.0", &[DecisionStage::Evaluation, DecisionStage::ActionSelection])?;
        desc.work_units = vec!["rollout".into()];
        desc.resumable = true;
        desc.determinism = crate::protocol::Determinism::SeededDeterministic;
        desc.state_schema = Some(MCTS_PROVIDER_STATE.into());
        Ok(MctsProvider { desc, build: std::sync::Arc::new(build), encode: std::sync::Arc::new(encode), jobs: BTreeMap::new() })
    }

    /// The estimates as data, in the form the provider's results carry.
    pub fn estimates_to_value(&self, estimates: &MctsEstimates<M::Action>) -> Value {
        Value::List(
            estimates
                .candidates
                .iter()
                .map(|c| {
                    Value::map([
                        ("action", (self.encode)(&c.action)),
                        ("visits", Value::Int(c.visits as i64)),
                        ("total", Value::Int(c.total)),
                        ("mean", c.mean.map_or(Value::Null, Value::Int)),
                        ("refused", Value::Bool(c.refused)),
                        (
                            "outcomes",
                            Value::List(c.outcomes.iter().map(|(v, n)| Value::map([("value", Value::Int(*v)), ("count", Value::Int(*n as i64))])).collect()),
                        ),
                    ])
                })
                .collect(),
        )
    }
}

impl<M: HypotheticalModel + 'static> DecisionProvider for MctsProvider<M> {
    fn descriptor(&self) -> ProviderDescriptor {
        self.desc.clone()
    }

    fn begin(&mut self, ctx: &DecisionContext) -> Result<()> {
        let policy = match ctx.payload.get("risk_policy") {
            None | Some(Value::Null) => RiskPolicy::Mean,
            Some(Value::Str(p)) => RiskPolicy::parse(p)?,
            Some(other) => return Err(bad(&format!("risk_policy must be mean or worst_outcome, not {other:?}"))),
        };
        let model = (self.build)(ctx)?;
        let search = MctsSearch::new(&model, ctx.random_seed);
        let model_hash = model.hash();
        self.jobs.insert(ctx.job_id.clone(), MctsJob { ctx: ctx.clone(), model, model_hash, policy, search, done: None });
        Ok(())
    }

    fn advance(&mut self, job_id: &str, slice: &WorkBudget) -> Result<DecisionResult> {
        let encode = self.encode.clone();
        let job = self.jobs.get_mut(job_id).ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
        if let Some(r) = &job.done {
            return Ok(r.clone());
        }
        let unit = "rollout";
        let total = job.ctx.budget.limits.get(unit).copied();
        // Spec 12: the slice's per-call limit, held to the job budget left (which the runtime puts in the slice, and
        // the provider also reads from its own context and rollouts, so a direct caller is held to it too).
        let job_left = match total {
            Some(total) => {
                let own = total.saturating_sub(job.search.rollouts);
                Some(slice.remaining_for(unit).map_or(own, |left| left.min(own)))
            }
            None => None,
        };
        let allowed = job_left.map_or(slice.limit_for(unit), |left| slice.limit_for(unit).min(left));
        job.search.step(&job.model, allowed);
        let est = job.search.estimates();
        let policy = job.policy;
        let ctx = &job.ctx;
        let result_id = format!("res:mcts:{job_id}");
        let work = BTreeMap::from([(unit.to_string(), est.rollouts)]);
        // Rollouts remain in the job's budget and an action can still be evaluated: the job continues.
        let left_after = job_left.map(|left| left.saturating_sub(allowed));
        if left_after.is_some_and(|left| left > 0) && est.disposition != MctsDisposition::NoValidCandidate {
            let mut r = DecisionResult::completed(ctx, &result_id, ResultKind::Wait, Value::Null);
            r.status = JobStatus::Partial;
            r.reason_code = "SLICE_COMPLETE".into();
            r.work_used = work;
            r.proposal = Value::map([
                ("rollouts", Value::Int(est.rollouts as i64)),
                ("work_unit", unit.into()),
                ("remaining_budget", Value::Int(left_after.unwrap_or(0) as i64)),
                ("continuation", crate::protocol::messages::ADVANCE.into()),
                ("disposition", est.disposition.as_str().into()),
                ("executable_prefix", Value::List(Vec::new())),
            ]);
            return Ok(r);
        }
        let best = est.best_by(policy);
        let estimates = Value::List(
            est.candidates
                .iter()
                .map(|c| {
                    Value::map([
                        ("action", encode(&c.action)),
                        ("visits", Value::Int(c.visits as i64)),
                        ("total", Value::Int(c.total)),
                        ("mean", c.mean.map_or(Value::Null, Value::Int)),
                        ("refused", Value::Bool(c.refused)),
                        (
                            "outcomes",
                            Value::List(c.outcomes.iter().map(|(v, n)| Value::map([("value", Value::Int(*v)), ("count", Value::Int(*n as i64))])).collect()),
                        ),
                    ])
                })
                .collect(),
        );
        let proposal = |complete: bool, best: &CandidateEstimate<M::Action>| {
            Value::map([
                ("action", encode(&best.action)),
                ("risk_policy", policy.as_str().into()),
                ("disposition", est.disposition.as_str().into()),
                ("complete", Value::Bool(complete)),
                ("estimates", estimates.clone()),
            ])
        };
        let mut r = match (est.disposition, best) {
            (MctsDisposition::NoValidCandidate, _) => DecisionResult::no_decision(ctx, &result_id, "NO_VALID_CANDIDATE"),
            (MctsDisposition::Evaluated, Some(b)) => {
                let mut r = DecisionResult::completed(ctx, &result_id, ResultKind::ActionProposal, proposal(true, b));
                r.reason_code = "BEST_ESTIMATE".into();
                r
            }
            (_, Some(b)) => {
                let mut r = DecisionResult::completed(ctx, &result_id, ResultKind::ActionProposal, proposal(false, b));
                r.status = JobStatus::BudgetExhausted;
                r.reason_code = "BUDGET_EXHAUSTED_BEST_KNOWN".into();
                r
            }
            (_, None) => {
                let mut r = DecisionResult::no_decision(ctx, &result_id, "BUDGET_EXHAUSTED_NO_CANDIDATE");
                r.status = JobStatus::BudgetExhausted;
                r
            }
        };
        if let Some(b) = best {
            r.score = b.value(policy).map(|v| Score { scale: format!("oracle:mcts_{}@1", policy.as_str()), value: v });
        }
        r.work_used = work;
        job.done = Some(r.clone());
        Ok(r)
    }

    fn cancel(&mut self, job_id: &str) -> Result<()> {
        self.jobs.remove(job_id);
        Ok(())
    }

    /// `{schema: MCTS_PROVIDER_STATE, jobs: [{context, risk_policy, model_hash, search, result}]}`.
    fn export_state(&self) -> Value {
        let encode = self.encode.clone();
        Value::map([
            ("schema", MCTS_PROVIDER_STATE.into()),
            (
                "jobs",
                Value::List(
                    self.jobs
                        .values()
                        .map(|j| {
                            Value::map([
                                ("context", j.ctx.to_value()),
                                ("risk_policy", j.policy.as_str().into()),
                                ("model_hash", j.model_hash.as_str().into()),
                                ("search", j.search.to_value(|a| encode(a))),
                                ("result", j.done.as_ref().map_or(Value::Null, DecisionResult::to_value)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }

    /// Reads `export_state`'s form whole before replacing the jobs. Each job's model is rebuilt from its context by the
    /// host's function; one whose hash or root actions differ from the checkpoint's is refused `StaleCursor`
    /// (STALE_CONTEXT: the host no longer models the job as it did); another schema, or a malformed state, is refused
    /// `InvalidSchema` (spec 19: "rejection of incompatible checkpoints"). `Null` restores no jobs.
    fn restore_state(&mut self, state: &Value) -> Result<()> {
        if *state == Value::Null {
            self.jobs.clear();
            return Ok(());
        }
        match state.get("schema").and_then(Value::as_str) {
            Some(MCTS_PROVIDER_STATE) => {}
            other => return Err(bad(&format!("MCTS provider state of schema {other:?} is not {MCTS_PROVIDER_STATE}"))),
        }
        let encode = self.encode.clone();
        let mut jobs = BTreeMap::new();
        for j in state.get("jobs").and_then(Value::as_list).ok_or_else(|| bad("MCTS provider state lists its jobs"))? {
            let ctx = DecisionContext::from_value(j.get("context").ok_or_else(|| bad("an MCTS job has its context"))?)?;
            let policy = RiskPolicy::parse(j.get("risk_policy").and_then(Value::as_str).ok_or_else(|| bad("an MCTS job has its risk policy"))?)?;
            let model_hash = j.get("model_hash").and_then(Value::as_str).ok_or_else(|| bad("an MCTS job has its model's hash"))?.to_string();
            let model = (self.build)(&ctx)?;
            if model.hash() != model_hash {
                return Err(NexusError::new(
                    ErrorCode::StaleCursor,
                    format!("STALE_CONTEXT: MCTS job {} was evaluating model {model_hash}; its context now builds {}", ctx.job_id, model.hash()),
                ));
            }
            let search = MctsSearch::from_value(j.get("search").ok_or_else(|| bad("an MCTS job has its search"))?, &model, |a| encode(a))?;
            let done = match j.get("result") {
                None | Some(Value::Null) => None,
                Some(r) => Some(DecisionResult::from_value(r)?),
            };
            jobs.insert(ctx.job_id.clone(), MctsJob { ctx, model, model_hash, policy, search, done });
        }
        self.jobs = jobs;
        Ok(())
    }

    fn boxed_clone(&self) -> Box<dyn DecisionProvider> {
        Box::new(self.clone())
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

impl Constraint {
    /// The variables the constraint names.
    pub fn variables(&self) -> Vec<&str> {
        match self {
            Constraint::NotEqual(a, b) | Constraint::LessThan(a, b) => vec![a.as_str(), b.as_str()],
            Constraint::SumAtMost(vs, _) => vs.iter().map(String::as_str).collect(),
        }
    }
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

/// Solves `problem` within `step_budget` assignment steps. A constraint that names a variable outside the
/// problem's domains is refused before any step is spent, with `UnknownReference` naming the variable
/// (OR-01.T2: it used to be skipped, and the first assignment returned as if it did not exist).
pub fn solve_csp(problem: &CspProblem, step_budget: u64) -> Result<CspOutcome> {
    for c in &problem.constraints {
        for var in c.variables() {
            if !problem.domains.contains_key(var) {
                return Err(NexusError::new(
                    ErrorCode::UnknownReference,
                    format!("CSP constraint {c:?} names variable {var}, which is not in the problem's domains"),
                ));
            }
        }
    }
    let vars: Vec<String> = problem.domains.keys().cloned().collect();
    let mut assign: BTreeMap<String, i64> = BTreeMap::new();
    let mut steps = 0u64;

    /// Whether `assign` can still be extended to satisfy every constraint, by what is known so far. A relation
    /// between two variables is checked once both are assigned. A sum cap is broken only when the assigned values
    /// plus the least value each unassigned variable it names can still take exceed it: a later negative value can
    /// bring the sum back down, and cutting the branch earlier would report a false proof of infeasibility.
    fn consistent(assign: &BTreeMap<String, i64>, constraints: &[Constraint], domains: &BTreeMap<String, Vec<i64>>) -> bool {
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
                    let least: i64 = vs
                        .iter()
                        .map(|v| match assign.get(v) {
                            Some(x) => *x,
                            None => domains.get(v).and_then(|d| d.iter().min()).copied().unwrap_or(0),
                        })
                        .fold(0i64, i64::saturating_add);
                    if least > *cap {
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
            if consistent(assign, &problem.constraints, &problem.domains) {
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

    Ok(match backtrack(0, &vars, problem, &mut assign, &mut steps, step_budget) {
        Bt::Found => CspOutcome::Feasible { assignment: assign, steps },
        Bt::Fail => CspOutcome::ProvenInfeasible { steps },
        Bt::Budget => CspOutcome::BudgetExhausted { steps },
    })
}
