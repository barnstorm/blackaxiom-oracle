//! Hypothetical model contract and lightweight reference models (spec 15, 28.3, D-20, D-21).
//!
//! Branch operations (`fork`, `apply`, `sample`) never mutate live state or advance parent RNG streams.

use nexus::{json, ErrorCode, Fact, Frontier, NexusError, Observer, Provider, Result, SharedQuery, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCapabilities {
    pub branchable: bool,
    pub reversible: bool,
    pub stochastic: bool,
    pub hidden_information: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelDescriptor {
    pub id: String,
    pub version: String,
    pub capabilities: ModelCapabilities,
}

/// Deterministic branch-local RNG (SplitMix64) so hypothetical sampling never advances live RNG (D-21).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchRng {
    pub state: u64,
    pub draws: u64,
}

impl BranchRng {
    pub fn seeded(seed: u64, branch_tag: &str) -> Self {
        let mut h = Sha256::new();
        h.update(b"oracle.branch.rng.v1");
        h.update(seed.to_le_bytes());
        h.update(branch_tag.as_bytes());
        let d = h.finalize();
        BranchRng { state: u64::from_le_bytes(d[..8].try_into().unwrap()), draws: 0 }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.draws += 1;
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        let zone = u64::MAX - (u64::MAX % bound);
        loop {
            let x = self.next_u64();
            if x < zone {
                return x % bound;
            }
        }
    }
}

/// Hypothetical model interface for search and sampling algorithms (spec 15).
pub trait HypotheticalModel: Clone {
    type Action: Clone + Ord + std::fmt::Debug;

    fn describe_model(&self) -> ModelDescriptor;

    /// Constructs a root model handle from an authorized provider view at `frontier` (spec 15, 15.1).
    fn create_root(
        _provider: &dyn Provider,
        _observer: &Observer,
        _frontier: &Frontier,
        _assumptions: &Assumptions,
    ) -> Result<Self>
    where
        Self: Sized,
    {
        Err(NexusError::new(ErrorCode::Unsupported, "create_root not supported"))
    }

    /// Alias for `create_root`: builds a hypothetical model from permitted facts through the contract (OR-04).
    fn from_permitted(
        provider: &dyn Provider,
        observer: &Observer,
        frontier: &Frontier,
        assumptions: &Assumptions,
    ) -> Result<Self>
    where
        Self: Sized,
    {
        Self::create_root(provider, observer, frontier, assumptions)
    }

    fn current_player(&self) -> usize;
    fn enumerate_actions(&self, limit: usize) -> Vec<Self::Action>;
    fn fork(&self, branch_tag: &str) -> Self;
    fn apply(&mut self, action: &Self::Action) -> Result<()>;
    fn undo(&mut self) -> Result<()> {
        Err(NexusError::new(ErrorCode::Unsupported, "undo not supported"))
    }
    /// Hypothetical stochastic outcome drawn from the model's isolated random stream (spec 15, 15.1).
    fn sample(&mut self) -> Result<Value> {
        Err(NexusError::new(ErrorCode::Unsupported, "sample not supported"))
    }
    /// Perspective-scoped observation: hidden state of other players must be concealed (D-10).
    fn observe(&self, player: usize) -> Value;
    /// Evaluation score from `perspective` player's point of view (fixed-point integer).
    fn evaluate(&self, perspective: usize) -> i64;
    fn is_terminal(&self) -> bool;
    /// Terminal state and permitted result when terminal (spec 15).
    fn terminal_result(&self) -> Option<Value> {
        if self.is_terminal() {
            Some(Value::Int(self.evaluate(self.current_player())))
        } else {
            None
        }
    }
    /// Canonical model identity hash for equivalence testing (spec 15).
    fn hash(&self) -> String {
        json::hash(&self.observe(self.current_player()))
    }
    /// Releases model resources (spec 15).
    fn release(&mut self) {}
}

/// Reference lightweight two-player abstract card game with hidden hands and isolated branch RNG (spec 28.3).
/// Proves ORACLE operates independently of EDICT and enforces D-10, D-20, D-21.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardGameModel {
    pub hands: [Vec<i64>; 2],
    pub scores: [i64; 2],
    pub deck: Vec<i64>,
    pub turn: usize,
    pub table_card: Option<i64>,
    pub rng: BranchRng,
    history: Vec<(usize, i64, Option<i64>, [i64; 2])>,
}

impl CardGameModel {
    pub fn new(seed: u64, hand0: Vec<i64>, hand1: Vec<i64>, deck: Vec<i64>) -> Self {
        CardGameModel {
            hands: [hand0, hand1],
            scores: [0, 0],
            deck,
            turn: 0,
            table_card: None,
            rng: BranchRng::seeded(seed, "root"),
            history: Vec::new(),
        }
    }

    /// Samples a hypothetical opponent hand using this branch's isolated RNG without touching the parent (D-21).
    pub fn sample_hidden_draw(&mut self) -> Option<i64> {
        if self.deck.is_empty() {
            return None;
        }
        let idx = self.rng.below(self.deck.len() as u64) as usize;
        Some(self.deck.remove(idx))
    }
}

impl HypotheticalModel for CardGameModel {
    type Action = i64; // card value played from current player's hand

    fn describe_model(&self) -> ModelDescriptor {
        ModelDescriptor {
            id: "reference:abstract_card_game".into(),
            version: "1.0.0".into(),
            capabilities: ModelCapabilities {
                branchable: true,
                reversible: true,
                stochastic: true,
                hidden_information: true,
            },
        }
    }

    fn current_player(&self) -> usize {
        self.turn
    }

    fn enumerate_actions(&self, limit: usize) -> Vec<i64> {
        let mut unique: BTreeSet<i64> = self.hands[self.turn].iter().copied().collect();
        let mut out = Vec::new();
        while let Some(c) = unique.pop_first() {
            out.push(c);
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    fn fork(&self, branch_tag: &str) -> Self {
        let mut child = self.clone();
        // Branch gets an independent RNG stream derived from parent state + branch_tag (D-21).
        child.rng = BranchRng::seeded(self.rng.state ^ self.rng.draws, branch_tag);
        child
    }

    fn apply(&mut self, action: &i64) -> Result<()> {
        let pos = self.hands[self.turn]
            .iter()
            .position(|c| c == action)
            .ok_or_else(|| NexusError::new(ErrorCode::PreconditionFailed, format!("player {} does not hold card {action}", self.turn)))?;
        self.history.push((self.turn, *action, self.table_card, self.scores));
        let card = self.hands[self.turn].remove(pos);
        match self.table_card.take() {
            None => {
                self.table_card = Some(card);
            }
            Some(first) => {
                let prev = 1 - self.turn;
                if card > first {
                    self.scores[self.turn] += card + first;
                } else if first > card {
                    self.scores[prev] += card + first;
                }
            }
        }
        self.turn = 1 - self.turn;
        Ok(())
    }

    fn undo(&mut self) -> Result<()> {
        let (player, card, prev_table, prev_scores) = self
            .history
            .pop()
            .ok_or_else(|| NexusError::new(ErrorCode::InvalidTransition, "nothing to undo"))?;
        self.turn = player;
        self.hands[player].push(card);
        self.table_card = prev_table;
        self.scores = prev_scores;
        Ok(())
    }

    fn observe(&self, player: usize) -> Value {
        let mut m = BTreeMap::new();
        m.insert("player".into(), (player as i64).into());
        m.insert("my_hand".into(), Value::List(self.hands[player].iter().map(|c| Value::Int(*c)).collect()));
        // Opponent's cards are concealed — only count is visible (D-10).
        m.insert("opponent_hand_count".into(), (self.hands[1 - player].len() as i64).into());
        m.insert("scores".into(), Value::List(vec![self.scores[0].into(), self.scores[1].into()]));
        m.insert("table_card".into(), self.table_card.map_or(Value::Null, Value::Int));
        m.insert("turn".into(), (self.turn as i64).into());
        Value::Map(m.into())
    }

    fn evaluate(&self, perspective: usize) -> i64 {
        let me = self.scores[perspective];
        let opp = self.scores[1 - perspective];
        (me - opp) * 1000
    }

    fn is_terminal(&self) -> bool {
        self.hands[0].is_empty() && self.hands[1].is_empty()
    }

    fn sample(&mut self) -> Result<Value> {
        Ok(self.sample_hidden_draw().map_or(Value::Null, Value::Int))
    }

    fn hash(&self) -> String {
        let state = Value::map([
            ("hands0", Value::List(self.hands[0].iter().map(|c| Value::Int(*c)).collect())),
            ("hands1", Value::List(self.hands[1].iter().map(|c| Value::Int(*c)).collect())),
            ("scores", Value::List(vec![self.scores[0].into(), self.scores[1].into()])),
            ("deck", Value::List(self.deck.iter().map(|c| Value::Int(*c)).collect())),
            ("turn", (self.turn as i64).into()),
            ("table_card", self.table_card.map_or(Value::Null, Value::Int)),
        ]);
        json::hash(&state)
    }

    fn release(&mut self) {
        self.hands[0].clear();
        self.hands[1].clear();
        self.deck.clear();
        self.history.clear();
        self.table_card = None;
    }
}

/// The one definition of an integer `Add` with declared limits, used by GOAP's `Effect::Add` and by the model's
/// `FactChange::Add` (rule 2: one operation, one meaning; OR-01, the correction: "Define arithmetic limits").
/// The sum saturates at the integer type's bounds and never wraps. A declared maximum is a capacity: a sum above it
/// is held at it. A declared minimum is a floor the Add may not cross: a sum below it is refused with
/// `PreconditionFailed`. A minimum above the maximum is refused with `InvalidSchema`. On a refusal nothing is
/// written by the caller: the value stays as it was.
pub fn add_within_limits(current: i64, delta: i64, min: Option<i64>, max: Option<i64>) -> Result<i64> {
    if let (Some(lo), Some(hi)) = (min, max) {
        if lo > hi {
            return Err(NexusError::new(ErrorCode::InvalidSchema, format!("an Add's minimum {lo} is above its maximum {hi}")));
        }
    }
    let mut next = current.saturating_add(delta);
    if let Some(lo) = min {
        if next < lo {
            return Err(NexusError::new(ErrorCode::PreconditionFailed, format!("{current} {delta:+} = {next} is below the minimum {lo}")));
        }
    }
    if let Some(hi) = max {
        next = next.min(hi);
    }
    Ok(next)
}

/// Whether the address holds no observed value: no fact, or one fact holding `Value::Unknown`.
fn is_unknown_at(facts: &BTreeMap<FactKey, Vec<Value>>, key: &FactKey) -> bool {
    matches!(facts.get(key).map(Vec::as_slice), None | Some([]) | Some([Value::Unknown]))
}

/// How a hypothetical action transforms a fact inside a `ProviderModel` (spec 15, OR-04).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FactChange {
    /// Assign an exact value.
    Set(Value),
    /// Add a signed integer delta with `add_within_limits` (the definition GOAP's `Effect::Add` shares: saturating,
    /// refused below `min`, held at `max`), starting from the fact's observed value or, for an unknown, its sample
    /// (`effective_value`). An Add to a fact that is neither observed nor covered by an assumption is refused with
    /// `UnknownReference`: no implicit zero (OR-04.T2), as GOAP refuses one with no declared default.
    Add { delta: i64, min: Option<i64>, max: Option<i64> },
}

/// The address of one fact in a `ProviderModel`: the NEXUS `Fact`'s subject, predicate and arguments. Facts that
/// differ only in their arguments (a predicate of cardinality many) are different facts (OR-04.T1).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FactKey {
    pub subject: String,
    pub predicate: String,
    pub arguments: Vec<Value>,
}

impl FactKey {
    pub fn new(subject: &str, predicate: &str, arguments: &[Value]) -> Self {
        FactKey { subject: subject.into(), predicate: predicate.into(), arguments: arguments.to_vec() }
    }

    fn of(fact: &Fact) -> Self {
        FactKey { subject: fact.subject.clone(), predicate: fact.predicate.clone(), arguments: fact.arguments.clone() }
    }

    /// `subject.predicate`, and with arguments `subject.predicate(a, b)`, each argument in canonical JSON: the key's
    /// name in the model's observation and messages.
    pub fn label(&self) -> String {
        if self.arguments.is_empty() {
            format!("{}.{}", self.subject, self.predicate)
        } else {
            let args: Vec<String> = self.arguments.iter().map(json::encode).collect();
            format!("{}.{}({})", self.subject, self.predicate, args.join(", "))
        }
    }
}

/// The predicate a `ProviderAction` changes, with the arguments that pick out one address among those that share the
/// subject and predicate, and, where the address holds several facts (a predicate of cardinality many, served with no
/// arguments that tell them apart), the value of the one meant (`holding`). From a string it names the predicate with
/// no arguments, so `predicate: "coin".into()` addresses the fact it always did.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct FactPredicate {
    pub name: String,
    pub arguments: Vec<Value>,
    /// The value of the fact meant, among the facts at the address; `None` names the address's only fact.
    pub holding: Option<Value>,
}

impl FactPredicate {
    pub fn with_arguments(name: &str, arguments: Vec<Value>) -> Self {
        FactPredicate { name: name.into(), arguments, holding: None }
    }

    /// The fact at this address that holds `value`.
    pub fn holding(mut self, value: Value) -> Self {
        self.holding = Some(value);
        self
    }
}

impl From<&str> for FactPredicate {
    fn from(name: &str) -> Self {
        FactPredicate { name: name.into(), arguments: Vec::new(), holding: None }
    }
}

impl From<String> for FactPredicate {
    fn from(name: String) -> Self {
        FactPredicate { name, arguments: Vec::new(), holding: None }
    }
}

/// Typed hypothetical action evaluated inside a `ProviderModel`: it changes the one fact its subject and predicate
/// (with the predicate's arguments, and the value held where the address holds several facts) name. Never mutates the
/// live provider.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProviderAction {
    pub id: String,
    pub subject: String,
    pub predicate: FactPredicate,
    pub change: FactChange,
}

impl ProviderAction {
    /// The address of the fact the action changes.
    pub fn key(&self) -> FactKey {
        FactKey { subject: self.subject.clone(), predicate: self.predicate.name.clone(), arguments: self.predicate.arguments.clone() }
    }
}

/// Declared assumptions for constructing a `ProviderModel` from permitted provider facts (spec 15, 15.1, OR-04).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Assumptions {
    /// Seed for the model's isolated `BranchRng` (never advances any live world RNG).
    pub seed: u64,
    /// Model version recorded in `ModelDescriptor` and canonical hash.
    pub model_version: String,
    /// Scope passed to `Provider::get_frontier` when checking staleness.
    pub frontier_scope: String,
    /// Optional subject filter for `SharedQuery::Facts`.
    pub subject_filter: Option<String>,
    /// Optional predicate filter for `SharedQuery::Facts`.
    pub predicate_filter: Option<String>,
    /// Candidate value pools for unknown/absent facts, by the fact's address.
    pub unknown_pools: BTreeMap<FactKey, Vec<Value>>,
    /// Permitted hypothetical actions that can be enumerated and applied in the model.
    pub actions: Vec<ProviderAction>,
    /// Optional objective fact evaluated as fixed-point integer score.
    pub objective_fact: Option<FactKey>,
    /// Optional step horizon after which the model is terminal.
    pub max_steps: Option<u64>,
}

impl Assumptions {
    pub fn new(seed: u64) -> Self {
        Assumptions {
            seed,
            model_version: "1.0.0".into(),
            frontier_scope: "world".into(),
            subject_filter: None,
            predicate_filter: None,
            unknown_pools: BTreeMap::new(),
            actions: Vec::new(),
            objective_fact: None,
            max_steps: None,
        }
    }

    pub fn with_version(mut self, version: &str) -> Self {
        self.model_version = version.into();
        self
    }

    pub fn with_scope(mut self, scope: &str) -> Self {
        self.frontier_scope = scope.into();
        self
    }

    pub fn with_unknown_pool(self, subject: &str, predicate: &str, pool: Vec<Value>) -> Self {
        self.with_unknown_pool_at(subject, predicate, &[], pool)
    }

    /// A pool for the fact with these arguments.
    pub fn with_unknown_pool_at(mut self, subject: &str, predicate: &str, arguments: &[Value], pool: Vec<Value>) -> Self {
        self.unknown_pools.insert(FactKey::new(subject, predicate, arguments), pool);
        self
    }

    pub fn with_action(mut self, action: ProviderAction) -> Self {
        self.actions.push(action);
        self
    }

    pub fn with_objective(self, subject: &str, predicate: &str) -> Self {
        self.with_objective_at(subject, predicate, &[])
    }

    /// The objective is the fact with these arguments.
    pub fn with_objective_at(mut self, subject: &str, predicate: &str, arguments: &[Value]) -> Self {
        self.objective_fact = Some(FactKey::new(subject, predicate, arguments));
        self
    }

    pub fn with_max_steps(mut self, max_steps: u64) -> Self {
        self.max_steps = Some(max_steps);
        self
    }
}

/// Hypothetical model built exclusively from permitted facts read through the NEXUS `Provider` contract
/// at a specific `Frontier` for a specific `Observer` (spec 15, 15.1, OR-04).
///
/// Links NEXUS only (never links any world engine). Restricted facts are absent; declared unknowns are
/// sampled from `Assumptions::unknown_pools` using the model's isolated `BranchRng`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderModel {
    version: String,
    source_frontier: Frontier,
    frontier_scope: String,
    observer_id: String,
    /// Every permitted fact, by address: one value, or several where the world holds several facts at one address
    /// (in canonical order).
    facts: BTreeMap<FactKey, Vec<Value>>,
    sampled_unknowns: BTreeMap<FactKey, Value>,
    unknown_pools: BTreeMap<FactKey, Vec<Value>>,
    actions: Vec<ProviderAction>,
    objective_fact: Option<FactKey>,
    max_steps: Option<u64>,
    steps: u64,
    pub rng: BranchRng,
    history: Vec<ModelSnapshot>,
    released: bool,
}

/// What `undo` restores: the model's state before one `apply` or `sample` (spec 15: `undo` gives "Restored prior
/// state"), its stream included.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelSnapshot {
    facts: BTreeMap<FactKey, Vec<Value>>,
    sampled_unknowns: BTreeMap<FactKey, Value>,
    steps: u64,
    rng: BranchRng,
}

impl ProviderModel {
    /// Builds a hypothetical model from permitted facts via `SharedQuery::Facts` at `frontier` for `observer` (OR-04).
    /// Every fact served is kept, under its whole address, arguments included. An address the page serves several
    /// times holds several facts at one frontier (a predicate of cardinality many, which a world may serve with no
    /// arguments that tell the facts apart): the model holds them all, in canonical order, and an action names the one
    /// it changes by the value it holds (`FactPredicate::holding`). What spec 9 forbids is refused: "Do not silently
    /// combine facts from different revisions": a page whose facts carry different revisions is refused with
    /// `StaleCursor` (STALE_CONTEXT). An objective at an address holding several facts is refused with `InvalidSchema`:
    /// it has no one value to score.
    pub fn from_permitted(
        provider: &dyn Provider,
        observer: &Observer,
        frontier: &Frontier,
        assumptions: &Assumptions,
    ) -> Result<Self> {
        let query = SharedQuery::Facts {
            subject: assumptions.subject_filter.clone(),
            predicate: assumptions.predicate_filter.clone(),
        };
        let page = provider.query_at(Some(frontier), &query.to_value(), observer)?;
        let mut facts: BTreeMap<FactKey, Vec<Value>> = BTreeMap::new();
        let mut revision: Option<(String, FactKey)> = None;
        for item in &page.items {
            let fact = Fact::from_value(item)?;
            let key = FactKey::of(&fact);
            match &revision {
                Some((rev, first)) if *rev != fact.revision => {
                    return Err(NexusError::new(
                        ErrorCode::StaleCursor,
                        format!("STALE_CONTEXT: the page combines facts from revision {rev} ({}) and {} ({})", first.label(), fact.revision, key.label()),
                    ));
                }
                Some(_) => {}
                None => revision = Some((fact.revision.clone(), key.clone())),
            }
            facts.entry(key).or_default().push(fact.value);
        }
        for values in facts.values_mut() {
            values.sort();
        }

        let mut rng = BranchRng::seeded(assumptions.seed, "provider_root");
        let mut sampled_unknowns = BTreeMap::new();
        for (key, pool) in &assumptions.unknown_pools {
            if is_unknown_at(&facts, key) && !pool.is_empty() {
                let idx = rng.below(pool.len() as u64) as usize;
                sampled_unknowns.insert(key.clone(), pool[idx].clone());
            }
        }

        // The objective is evaluated from an observed value or an assumption, never from an implicit zero (OR-04.T2),
        // and from one value: an address holding several facts has none to score.
        if let Some(key) = &assumptions.objective_fact {
            if facts.get(key).is_some_and(|values| values.len() > 1) {
                return Err(NexusError::new(
                    ErrorCode::InvalidSchema,
                    format!("the objective {} holds {} facts, not one value to score", key.label(), facts[key].len()),
                ));
            }
            let observed = matches!(facts.get(key).map(Vec::as_slice), Some([v]) if *v != Value::Unknown);
            if !observed && !sampled_unknowns.contains_key(key) {
                return Err(NexusError::new(
                    ErrorCode::UnknownReference,
                    format!("the objective {} is neither observed by {} nor covered by an assumption", key.label(), observer.id),
                ));
            }
        }

        let mut actions = assumptions.actions.clone();
        actions.sort();

        Ok(ProviderModel {
            version: assumptions.model_version.clone(),
            source_frontier: page.frontier,
            frontier_scope: assumptions.frontier_scope.clone(),
            observer_id: observer.id.clone(),
            facts,
            sampled_unknowns,
            unknown_pools: assumptions.unknown_pools.clone(),
            actions,
            objective_fact: assumptions.objective_fact.clone(),
            max_steps: assumptions.max_steps,
            steps: 0,
            rng,
            history: Vec::new(),
            released: false,
        })
    }

    /// Creates a root model from an authorized provider context (spec 15).
    pub fn create_root(
        provider: &dyn Provider,
        observer: &Observer,
        frontier: &Frontier,
        assumptions: &Assumptions,
    ) -> Result<Self> {
        Self::from_permitted(provider, observer, frontier, assumptions)
    }

    /// Returns the source frontier from which this model was constructed.
    pub fn source_frontier(&self) -> &Frontier {
        &self.source_frontier
    }

    /// Returns the model version recorded in its descriptor and canonical hash.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Returns `true` if the provider's current frontier differs from `self.source_frontier()` (OR-04.T3).
    pub fn is_stale(&self, provider: &dyn Provider) -> Result<bool> {
        let current = provider.get_frontier(&self.frontier_scope)?;
        Ok(current != self.source_frontier)
    }

    /// Reads an observed permitted fact with no arguments (strictly `None` for restricted or absent facts).
    pub fn fact(&self, subject: &str, predicate: &str) -> Option<&Value> {
        self.fact_at(subject, predicate, &[])
    }

    /// Reads the observed permitted fact with these arguments: its value when the address holds one fact, `None` when
    /// it holds none or several (see `facts_at`).
    pub fn fact_at(&self, subject: &str, predicate: &str, arguments: &[Value]) -> Option<&Value> {
        match self.facts.get(&FactKey::new(subject, predicate, arguments)).map(Vec::as_slice) {
            Some([v]) => Some(v),
            _ => None,
        }
    }

    /// The values of every observed permitted fact at this address, in canonical order: one, several where the world
    /// holds several facts of the predicate for the subject, or none.
    pub fn facts_at(&self, subject: &str, predicate: &str, arguments: &[Value]) -> Vec<&Value> {
        self.facts.get(&FactKey::new(subject, predicate, arguments)).map_or_else(Vec::new, |values| values.iter().collect())
    }

    /// Reads a hypothetically sampled unknown drawn from `Assumptions::unknown_pools` (spec 15.1).
    pub fn sampled_unknown(&self, subject: &str, predicate: &str) -> Option<&Value> {
        self.sampled_unknown_at(subject, predicate, &[])
    }

    pub fn sampled_unknown_at(&self, subject: &str, predicate: &str, arguments: &[Value]) -> Option<&Value> {
        self.sampled_unknowns.get(&FactKey::new(subject, predicate, arguments))
    }

    /// Returns the observed permitted fact if known, otherwise the hypothetically sampled unknown.
    pub fn effective_value(&self, subject: &str, predicate: &str) -> Option<&Value> {
        self.effective_value_at(subject, predicate, &[])
    }

    pub fn effective_value_at(&self, subject: &str, predicate: &str, arguments: &[Value]) -> Option<&Value> {
        self.effective(&FactKey::new(subject, predicate, arguments))
    }

    /// The value of the address's one fact, or, for an unknown, its sample. `None` at an address holding several facts.
    fn effective(&self, key: &FactKey) -> Option<&Value> {
        match self.facts.get(key).map(Vec::as_slice) {
            None | Some([]) | Some([Value::Unknown]) => self.sampled_unknowns.get(key),
            Some([v]) => Some(v),
            Some(_) => None,
        }
    }

    fn snapshot(&self) -> ModelSnapshot {
        ModelSnapshot { facts: self.facts.clone(), sampled_unknowns: self.sampled_unknowns.clone(), steps: self.steps, rng: self.rng.clone() }
    }

    pub fn is_released(&self) -> bool {
        self.released
    }
}

impl HypotheticalModel for ProviderModel {
    type Action = ProviderAction;

    fn describe_model(&self) -> ModelDescriptor {
        ModelDescriptor {
            id: "oracle:provider_model".into(),
            version: self.version.clone(),
            capabilities: ModelCapabilities {
                branchable: true,
                reversible: true,
                stochastic: !self.unknown_pools.is_empty(),
                hidden_information: true,
            },
        }
    }

    fn create_root(
        provider: &dyn Provider,
        observer: &Observer,
        frontier: &Frontier,
        assumptions: &Assumptions,
    ) -> Result<Self> {
        ProviderModel::from_permitted(provider, observer, frontier, assumptions)
    }

    fn current_player(&self) -> usize {
        0
    }

    fn enumerate_actions(&self, limit: usize) -> Vec<ProviderAction> {
        if self.released || self.is_terminal() {
            return Vec::new();
        }
        self.actions.iter().take(limit).cloned().collect()
    }

    fn fork(&self, branch_tag: &str) -> Self {
        let mut child = self.clone();
        child.rng = BranchRng::seeded(self.rng.state ^ self.rng.draws, branch_tag);
        child
    }

    fn apply(&mut self, action: &ProviderAction) -> Result<()> {
        if self.released {
            return Err(NexusError::new(ErrorCode::InvalidTransition, "hypothetical model has been released"));
        }
        let key = action.key();
        // Which of the address's facts the action changes (OR-04.T1): the one holding the value it names, or, naming
        // none, the address's only fact. A named value the address does not hold is an unknown reference; naming none
        // at an address holding several facts does not say which, and is refused.
        let held = self.facts.get(&key).map_or(0, Vec::len);
        let member: Option<usize> = match &action.predicate.holding {
            Some(v) => match self.facts.get(&key).and_then(|values| values.iter().position(|x| x == v)) {
                Some(i) => Some(i),
                None => {
                    return Err(NexusError::new(
                        ErrorCode::UnknownReference,
                        format!("action {} names the {} fact holding {v:?}, which the model does not hold", action.id, key.label()),
                    ));
                }
            },
            None if held > 1 => {
                return Err(NexusError::new(
                    ErrorCode::InvalidSchema,
                    format!("action {} names {}, which holds {held} facts, without the value of the one it changes", action.id, key.label()),
                ));
            }
            None => None,
        };
        let next_val = match &action.change {
            FactChange::Set(v) => v.clone(),
            FactChange::Add { delta, min, max } => {
                // Spec 15.1, OR-04.T2: "Unknown facts use explicit assumptions or sampling." The Add starts from
                // the observed value or, for an unknown, from its sample; with neither there is no value to start
                // from, and no implicit zero is assumed.
                let named = member.map(|i| &self.facts[&key][i]);
                let cur = match named.filter(|v| **v != Value::Unknown).or_else(|| self.effective(&key)) {
                    None | Some(Value::Unknown) => {
                        return Err(NexusError::new(
                            ErrorCode::UnknownReference,
                            format!("action {} adds to {}, which is neither observed nor covered by an assumption", action.id, key.label()),
                        ));
                    }
                    Some(Value::Int(i)) => *i,
                    Some(other) => {
                        return Err(NexusError::new(
                            ErrorCode::InvalidSchema,
                            format!("action {} expects integer fact {}, found {other:?}", action.id, key.label()),
                        ));
                    }
                };
                let next = add_within_limits(cur, *delta, *min, *max)
                    .map_err(|e| NexusError::new(e.code, format!("action {} on {}: {}", action.id, key.label(), e.message)))?;
                Value::Int(next)
            }
        };
        self.history.push(self.snapshot());
        match member {
            Some(i) => {
                let values = self.facts.get_mut(&key).expect("the named fact is held");
                values[i] = next_val;
                values.sort();
            }
            None => {
                self.facts.insert(key, vec![next_val]);
            }
        }
        self.steps += 1;
        Ok(())
    }

    /// Undoes the last `apply` or `sample`: the facts, the samples, the step count and the model's stream are as they
    /// were before it (spec 15: `undo` gives "Restored prior state").
    fn undo(&mut self) -> Result<()> {
        let prev = self.history.pop().ok_or_else(|| NexusError::new(ErrorCode::InvalidTransition, "nothing to undo"))?;
        self.facts = prev.facts;
        self.sampled_unknowns = prev.sampled_unknowns;
        self.steps = prev.steps;
        self.rng = prev.rng;
        Ok(())
    }

    fn sample(&mut self) -> Result<Value> {
        if self.released {
            return Err(NexusError::new(ErrorCode::InvalidTransition, "hypothetical model has been released"));
        }
        self.history.push(self.snapshot());
        let mut drawn = BTreeMap::new();
        for (key, pool) in &self.unknown_pools {
            if is_unknown_at(&self.facts, key) && !pool.is_empty() {
                let idx = self.rng.below(pool.len() as u64) as usize;
                let val = pool[idx].clone();
                self.sampled_unknowns.insert(key.clone(), val.clone());
                drawn.insert(key.label().into(), val);
            }
        }
        Ok(Value::map([("hypothetical", true.into()), ("sampled", Value::Map(drawn.into()))]))
    }

    fn observe(&self, _player: usize) -> Value {
        let facts_map: BTreeMap<nexus::Text, Value> = self
            .facts
            .iter()
            .filter_map(|(k, v)| match v.as_slice() {
                [one] => Some((k.label().into(), one.clone())),
                _ => None,
            })
            .collect();
        // An address holding several facts, each value listed, in their own map so that no single fact's value (a
        // list) can be read as several facts.
        let multi_map: BTreeMap<nexus::Text, Value> = self
            .facts
            .iter()
            .filter(|(_, v)| v.len() > 1)
            .map(|(k, v)| (k.label().into(), Value::List(v.clone())))
            .collect();
        let unknowns_map: BTreeMap<nexus::Text, Value> = self
            .sampled_unknowns
            .iter()
            .map(|(k, v)| (k.label().into(), v.clone()))
            .collect();
        Value::map([
            ("version", self.version.as_str().into()),
            ("observer", self.observer_id.as_str().into()),
            (
                "source_frontier",
                Value::map([
                    ("revision", self.source_frontier.revision.0.as_str().into()),
                    ("cursor", (self.source_frontier.cursor as i64).into()),
                    ("tick", self.source_frontier.tick.into()),
                ]),
            ),
            ("facts", Value::Map(facts_map.into())),
            ("multi_valued_facts", Value::Map(multi_map.into())),
            ("hypothetical_unknowns", Value::Map(unknowns_map.into())),
            ("steps", (self.steps as i64).into()),
            ("released", self.released.into()),
        ])
    }

    fn evaluate(&self, _perspective: usize) -> i64 {
        if let Some(key) = &self.objective_fact {
            return self.effective(key).and_then(Value::as_int).unwrap_or(0).saturating_mul(1000);
        }
        self.facts
            .values()
            .flatten()
            .filter_map(Value::as_int)
            .fold(0i64, |acc, v| acc.saturating_add(v))
            .saturating_mul(1000)
    }

    fn is_terminal(&self) -> bool {
        self.released || self.max_steps.map_or(false, |m| self.steps >= m)
    }

    fn hash(&self) -> String {
        json::hash(&self.observe(0))
    }

    fn release(&mut self) {
        self.facts.clear();
        self.sampled_unknowns.clear();
        self.history.clear();
        self.released = true;
    }
}
