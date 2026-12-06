//! BA-CAR-001, build lane `oracle-tests`: tests of the ORACLE library and the reference arbiter as they
//! stood (no line under `src/` changed for OR-02 and OR-03; OR-01.T3's heuristic was corrected under D9 in lane
//! ORACLE-1, and the actions here are written in the typed form that lane gave the library). OR-02: decisions
//! under uncertainty (spec 16.1 MCTS, spec 15, spec 15.1). OR-03: temporal and resource feasibility (spec 13,
//! spec 16.1 dispositions).

use nexus::{json, Value};
use oracle::algorithms::*;
use oracle::arbiter::{Arbiter, ArbitrationOutcome, ArbitrationPolicy, ProposalClaim};
use oracle::model::{BranchRng, CardGameModel, HypotheticalModel};
use oracle::protocol::*;
use oracle::provider::DecisionProvider;
use std::collections::{BTreeMap, BTreeSet};

/// OR-02.T1 (spec 16.1: "MCTS shall define selection, expansion, simulation, and backup policies").
/// A decision fixture evaluates two actions with different outcome distributions. Player 0 plays one card
/// against the opponent's [3, 4]: the opponent's reply, drawn by the search's random playout, decides the
/// trick. Playing 10 wins it by 3 or 4 points (13000 or 14000); playing 2 loses it by 3 or 4 (-5000 or
/// -6000). The search returns only the best root action, so each action is evaluated on its own, against
/// the same opponent hand and under the same seed: each estimate is the mean of its distribution and lies
/// inside it, and the two differ with the expected signs.
#[test]
fn a_decision_fixture_evaluates_two_actions_with_different_outcome_distributions() {
    // The two outcomes of each action, read from the model itself: which card the opponent plays decides the trick.
    let outcomes = |card: i64| -> [i64; 2] {
        let mut root = CardGameModel::new(7, vec![card], vec![3, 4], vec![]);
        root.apply(&card).unwrap();
        [3, 4].map(|reply| {
            let mut branch = root.fork("reply");
            branch.apply(&reply).unwrap();
            branch.evaluate(0)
        })
    };
    let ten_outcomes = outcomes(10);
    let two_outcomes = outcomes(2);
    assert_eq!(ten_outcomes, [13000, 14000]);
    assert_eq!(two_outcomes, [-5000, -6000]);

    let play_ten = mcts_search(&CardGameModel::new(7, vec![10], vec![3, 4], vec![]), 99, 60);
    let play_two = mcts_search(&CardGameModel::new(7, vec![2], vec![3, 4], vec![]), 99, 60);
    assert_eq!(play_ten.best_action, Some(10));
    assert_eq!(play_two.best_action, Some(2));
    // Each estimate is the mean of its distribution: never below its lower outcome, never above its upper one.
    assert!(
        play_ten.score >= ten_outcomes.iter().min().copied().unwrap() && play_ten.score <= ten_outcomes.iter().max().copied().unwrap(),
        "play 10: {} outside {:?}",
        play_ten.score,
        ten_outcomes
    );
    assert!(
        play_two.score >= two_outcomes.iter().min().copied().unwrap() && play_two.score <= two_outcomes.iter().max().copied().unwrap(),
        "play 2: {} outside {:?}",
        play_two.score,
        two_outcomes
    );
    assert!(play_ten.score > 0, "play 10: {}", play_ten.score);
    assert!(play_two.score < 0, "play 2: {}", play_two.score);
    assert_ne!(play_ten.score, play_two.score);
}

/// OR-02.T2 (spec 16.1: "MCTS shall define selection, expansion, simulation, and backup policies";
/// spec 15: "A branch shall not modify its parent or send live requests"; spec 15.1: "Hypothetical sampling
/// shall not advance the live world's random stream"). Two searches under one seed select the same action
/// and report the same result; after each, the model is as it was before: its state, its hash and its rng.
/// `HypotheticalModel` has no `hash` operation (spec 15 lists one; not built), so the hash here is a
/// fingerprint of the whole model, private fields included, through its `Debug` rendering.
#[test]
fn the_same_seed_selects_the_same_action_and_the_search_changes_no_authoritative_state() {
    let model = CardGameModel::new(123, vec![2, 7, 10], vec![3, 6, 9], vec![1, 4, 5, 8]);
    let before = model.clone();
    let hash_before = json::hash(&Value::Str(format!("{model:?}")));
    let rng_before = model.rng.clone();

    let first = mcts_search(&model, 99, 60);
    assert!(first.best_action.is_some());
    assert_eq!(model, before);
    assert_eq!(json::hash(&Value::Str(format!("{model:?}"))), hash_before);
    assert_eq!(model.rng, rng_before);
    assert_eq!(model.rng.draws, 0);

    let second = mcts_search(&model, 99, 60);
    assert_eq!(first, second, "two searches under one seed disagree");
    assert_eq!(model, before);
    assert_eq!(json::hash(&Value::Str(format!("{model:?}"))), hash_before);
    assert_eq!(model.rng, rng_before);
    assert_eq!(model.rng.draws, 0);

    // The fingerprint is not blind: a model that did change hashes differently.
    let mut moved = before.clone();
    moved.apply(&2).unwrap();
    assert_ne!(json::hash(&Value::Str(format!("{moved:?}"))), hash_before);
}

/// OR-03.T2 (spec 13: "Select a compatible set within its resource and dispatch budget"; "Record selected
/// and rejected proposal IDs with reason codes"). Competing proposals never take more than the arbiter's
/// resource budget, and each rejected proposal is named with its conflict: control scope, exclusive group
/// or resource budget (`src/arbiter.rs:136-152`).
#[test]
fn competing_proposals_do_not_exceed_the_resource_budget_and_the_result_names_the_conflict() {
    // (result id, score, control scope, exclusive group, gold needed). The arbiter ranks by score.
    const CLAIMS: [(&str, i64, &str, Option<&str>, i64); 6] = [
        ("res:keep-high", 30, "scope:alpha", None, 3),
        ("res:group-first", 28, "scope:beta", Some("group:forge"), 1),
        ("res:scope-clash", 25, "scope:alpha", None, 0),
        ("res:over-budget", 20, "scope:gamma", None, 3),
        ("res:group-clash", 15, "scope:delta", Some("group:forge"), 0),
        ("res:keep-low", 10, "scope:epsilon", None, 1),
    ];
    let gold_of = |id: &str| CLAIMS.iter().find(|c| c.0 == id).map(|c| c.4).unwrap();
    let claims = || -> Vec<ProposalClaim> {
        let ctx = DecisionContext::new("j:arb", "agent:1", DecisionStage::ActionSelection, 10, 1);
        CLAIMS
            .iter()
            .map(|(id, score, scope, group, gold)| {
                let mut result = DecisionResult::completed(&ctx, id, ResultKind::ActionProposal, Value::Null);
                result.score = Some(Score { scale: "demo:utility@1".into(), value: *score });
                let mut claim = ProposalClaim::from_result(result, "agent:1", scope);
                claim.resource_needs = BTreeMap::from([("gold".into(), *gold)]);
                claim.exclusive_group = group.map(str::to_string);
                claim
            })
            .collect()
    };
    fn selected(out: &ArbitrationOutcome) -> Vec<&str> {
        out.selected.iter().map(|r| r.result_id.as_str()).collect()
    }
    fn reason<'a>(out: &'a ArbitrationOutcome, id: &str) -> Option<&'a str> {
        out.rejected.iter().find(|r| r.result_id == id).map(|r| r.reason_code.as_str())
    }

    let mut arbiter = Arbiter::new(ArbitrationPolicy::PriorityWithCommitment);
    arbiter.available_resources = BTreeMap::from([("gold".into(), 5)]);
    let out = arbiter.arbitrate(10, claims());

    // Ranked 30, 28, 25, 20, 15, 10: keep-high takes 3 of 5 gold, group-first 1, scope-clash shares
    // keep-high's scope, over-budget wants 3 of the 1 left, group-clash shares group-first's group,
    // keep-low takes the last 1.
    assert_eq!(selected(&out), ["res:keep-high", "res:group-first", "res:keep-low"]);
    let spent: i64 = out.selected.iter().map(|r| gold_of(&r.result_id)).sum();
    assert_eq!(spent, 5, "the selected set spends the whole budget and no more");
    assert_eq!(reason(&out, "res:scope-clash"), Some("SCOPE_CONFLICT"));
    assert_eq!(reason(&out, "res:over-budget"), Some("RESOURCE_BUDGET_EXCEEDED"));
    assert_eq!(reason(&out, "res:group-clash"), Some("EXCLUSIVE_GROUP_CONFLICT"));
    assert_eq!(out.selected.len() + out.rejected.len(), CLAIMS.len(), "every proposal is accounted for once");
    assert_eq!(arbiter.available_resources, BTreeMap::from([("gold".into(), 5)]), "the budget is spent per outcome");

    // Control: with 8 gold the proposal that was over budget is selected; the two conflicts stay.
    let mut roomy = Arbiter::new(ArbitrationPolicy::PriorityWithCommitment);
    roomy.available_resources = BTreeMap::from([("gold".into(), 8)]);
    let out8 = roomy.arbitrate(10, claims());
    assert_eq!(selected(&out8), ["res:keep-high", "res:group-first", "res:over-budget", "res:keep-low"]);
    assert_eq!(reason(&out8, "res:scope-clash"), Some("SCOPE_CONFLICT"));
    assert_eq!(reason(&out8, "res:group-clash"), Some("EXCLUSIVE_GROUP_CONFLICT"));
    assert!(!out8.rejected.iter().any(|r| r.reason_code == "RESOURCE_BUDGET_EXCEEDED"));
}

/// OR-03.T3 (spec 16.1: "Constraint and optimization modules shall distinguish a feasible result, proven
/// infeasibility, proven optimum, and exhausted search without proof"; "Budget exhaustion shall not
/// establish impossibility"). A proven-infeasible result is one disposition and an exhausted budget
/// another, in the direct CSP API and at the provider level (status and reason code).
#[test]
fn an_infeasible_result_is_distinct_from_a_budget_exhausted_one() {
    // CSP. One step is not a proof: the same infeasible problem is BudgetExhausted at a step budget of 1
    // and ProvenInfeasible only once the assignments run out.
    let infeasible = CspProblem {
        domains: BTreeMap::from([("a".into(), vec![5]), ("b".into(), vec![2])]),
        constraints: vec![Constraint::LessThan("a".into(), "b".into())],
    };
    assert!(matches!(solve_csp(&infeasible, 1).unwrap(), CspOutcome::BudgetExhausted { .. }));
    assert!(matches!(solve_csp(&infeasible, 100).unwrap(), CspOutcome::ProvenInfeasible { .. }));
    // A feasible problem is BudgetExhausted at one step too: an exhausted budget says nothing about feasibility.
    let feasible = CspProblem {
        domains: BTreeMap::from([("a".into(), vec![1, 2, 3]), ("b".into(), vec![1, 2, 3])]),
        constraints: vec![Constraint::LessThan("a".into(), "b".into())],
    };
    assert!(matches!(solve_csp(&feasible, 1).unwrap(), CspOutcome::BudgetExhausted { .. }));
    assert!(matches!(solve_csp(&feasible, 100).unwrap(), CspOutcome::Feasible { .. }));

    // GOAP provider. An unreachable goal ends the job: completed, no decision, the proof named.
    // A budget of one expansion stops the job short: budget exhausted, and no proof claimed.
    let actions = vec![
        GoapAction::exact("get_axe", 1, GoapState::new(), GoapState::from([("has_axe".into(), true.into())])),
        GoapAction::exact("chop_wood", 2, GoapState::from([("has_axe".into(), true.into())]), GoapState::from([("has_wood".into(), true.into())])),
        GoapAction::exact("build_fire", 1, GoapState::from([("has_wood".into(), true.into())]), GoapState::from([("warm".into(), true.into())])),
    ];
    let initial = GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]);
    let unreachable = GoapState::from([("can_fly".into(), true.into())]);
    let reachable = GoapState::from([("warm".into(), true.into())]);
    let job = |id: &str, goal: &GoapState, expansions: u64| {
        let mut ctx = DecisionContext::new(id, "agent:1", DecisionStage::Planning, 1, 1);
        ctx.payload = Value::map([("initial", Value::Map(initial.clone())), ("goal", Value::Map(goal.clone()))]);
        ctx.budget = WorkBudget::single("node_expansion", expansions);
        ctx
    };

    let mut provider = GoapProvider::new("t:goap", actions).unwrap();
    provider.begin(&job("job:unreachable", &unreachable, 100)).unwrap();
    let proof = provider.advance("job:unreachable", &WorkBudget::single("node_expansion", 100)).unwrap();
    assert_eq!(proof.status, JobStatus::Completed);
    assert_eq!(proof.kind, ResultKind::NoDecision);
    assert_eq!(proof.reason_code, "PROVEN_INFEASIBLE");

    provider.begin(&job("job:one-expansion", &reachable, 1)).unwrap();
    let halted = provider.advance("job:one-expansion", &WorkBudget::single("node_expansion", 1)).unwrap();
    assert_eq!(halted.status, JobStatus::BudgetExhausted);
    assert_eq!(halted.kind, ResultKind::Wait);
    assert_eq!(halted.reason_code, "BUDGET_EXHAUSTED_NO_PROOF");
    // Two distinct dispositions: neither the status, the kind nor the reason of the halted job claims a proof.
    assert_ne!(halted.status, proof.status);
    assert_ne!(halted.kind, proof.kind);
    assert_ne!(halted.reason_code, proof.reason_code);
}

// ---------------------------------------------------------------------------------------------------------------
// OR-01.T3: GOAP minimum cost (spec 16.1)
// ---------------------------------------------------------------------------------------------------------------

/// One planning problem for the reference comparison.
struct Problem {
    initial: GoapState,
    goal: GoapState,
    actions: Vec<GoapAction>,
}

/// Brute-force reference: Dijkstra over every reachable state with the action costs and no heuristic.
/// `Some(cost)` is the least cost of a state that holds every goal fact; `None` when none is reachable.
/// The conditions and effects are read from each action's definition, not through `applicable` or `apply`,
/// so the reference stays independent of the search under test; these problems use the equality mode only.
fn reference_min_cost(initial: &GoapState, goal: &GoapState, actions: &[GoapAction]) -> Option<i64> {
    let holds_goal = |s: &GoapState| goal.iter().all(|(k, v)| s.get(k) == Some(v));
    let applicable =
        |a: &GoapAction, s: &GoapState| a.preconditions.iter().all(|c| matches!(c, Condition::Is(k, v) if s.get(k) == Some(v)));
    let mut best: BTreeMap<GoapState, i64> = BTreeMap::from([(initial.clone(), 0)]);
    let mut open: BTreeSet<(i64, GoapState)> = BTreeSet::from([(0, initial.clone())]);
    while let Some((cost, state)) = open.pop_first() {
        if best.get(&state) != Some(&cost) {
            continue; // a shorter path to this state was recorded after this entry
        }
        if holds_goal(&state) {
            return Some(cost);
        }
        for action in actions {
            if !applicable(action, &state) {
                continue;
            }
            let mut next = state.clone();
            for e in &action.effects {
                if let Effect::Set(k, v) = e {
                    next.insert(k.clone(), v.clone());
                }
            }
            let next_cost = cost + action.cost;
            if best.get(&next).map_or(true, |b| next_cost < *b) {
                best.insert(next.clone(), next_cost);
                open.insert((next_cost, next));
            }
        }
    }
    None
}

/// A bounded problem: 3 to 6 boolean facts, at most 6 actions with costs 0 to 3, and a goal of 1 to 3
/// facts. Two families, drawn per seed. The random one: 2 to 6 actions with 0 to 2 preconditions and 1 to 3
/// effects, one of which takes two or three goal facts at their goal values (one, when the goal has one
/// fact) and needs one fact outside the goal changed first. The shaped one is the hand-written case at
/// random costs: 4 to 6 facts, 1 to 3 random actions, a setup action that changes one fact outside the
/// goal, a prepared action that needs that fact and takes every goal fact at its goal value, and a direct
/// competitor that takes every goal fact at once with no preconditions. There a count of unsatisfied goal
/// facts overestimates the remaining cost, so whether the search finds the cheaper two-step route is a
/// matter of the three costs.
fn bounded_problem(rng: &mut BranchRng) -> Problem {
    let shaped = rng.below(2) == 1;
    let n_facts = if shaped { 4 + rng.below(3) } else { 3 + rng.below(4) } as usize;
    let facts: Vec<String> = (0..n_facts).map(|i| format!("f{i}")).collect();
    let flip = |rng: &mut BranchRng| Value::Bool(rng.below(2) == 1);
    let initial: GoapState = facts.iter().map(|f| (f.clone(), flip(rng))).collect();
    // A shuffled order of the facts, to pick distinct ones.
    let mut order: Vec<usize> = (0..n_facts).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below((i + 1) as u64) as usize);
    }
    let n_goal = 1 + rng.below(3) as usize;
    let goal: GoapState = order[..n_goal].iter().map(|&k| (facts[k].clone(), flip(rng))).collect();

    let n_random = if shaped { 1 + rng.below(3) } else { 2 + rng.below(5) } as usize;
    // (id, cost, preconditions, effects), the last two as the maps they are drawn as; converted to a GoapAction at the end.
    let mut actions: Vec<(String, i64, GoapState, GoapState)> = (0..n_random)
        .map(|i| {
            let n_pre = rng.below(3) as usize;
            let preconditions: GoapState = order[..n_pre].iter().map(|&k| (facts[k].clone(), flip(rng))).collect();
            let n_eff = 1 + rng.below(3) as usize;
            let effects: GoapState = (0..n_eff)
                .map(|e| {
                    let k = order[(n_pre + e) % n_facts];
                    (facts[k].clone(), flip(rng))
                })
                .collect();
            (format!("act{i}"), rng.below(4) as i64, preconditions, effects)
        })
        .collect();
    let cost = |rng: &mut BranchRng| rng.below(4) as i64;

    if shaped {
        // A fact outside the goal, at the opposite of its initial value, is what the prepared action needs.
        let outside = &facts[order[n_goal]];
        let needed = Value::Bool(initial[outside] == Value::Bool(false));
        actions.push(("setup".into(), cost(rng), GoapState::new(), GoapState::from([(outside.clone(), needed.clone())])));
        actions.push(("prepared".into(), cost(rng), GoapState::from([(outside.clone(), needed)]), goal.clone()));
        actions.push(("direct".into(), cost(rng), GoapState::new(), goal.clone()));
    } else {
        // One random action takes two or three of the goal facts at their goal values ...
        let wide = rng.below(n_random as u64) as usize;
        let n_hit = if n_goal == 1 { 1 } else { 2 + rng.below((n_goal - 1) as u64) as usize };
        for &k in &order[..n_hit] {
            actions[wide].3.insert(facts[k].clone(), goal[&facts[k]].clone());
        }
        // ... and needs one fact outside the goal changed first, when there is one.
        if let Some(&k) = order.get(n_goal) {
            let needed = Value::Bool(initial[&facts[k]] == Value::Bool(false));
            actions[wide].2.insert(facts[k].clone(), needed);
        }
    }
    let actions = actions
        .into_iter()
        .map(|(id, cost, preconditions, effects)| GoapAction::exact(&id, cost, preconditions, effects))
        .collect();
    Problem { initial, goal, actions }
}

/// One problem against the reference: same cost when a plan exists, same disposition when none does.
fn compare(problem: &Problem, label: &str, disagreements: &mut Vec<String>) {
    let reference = reference_min_cost(&problem.initial, &problem.goal, &problem.actions);
    let got = plan_goap(problem.initial.clone(), problem.goal.clone(), problem.actions.clone(), 10_000).unwrap();
    let agrees = match (&reference, &got) {
        (Some(cost), GoapOutcome::Solved { cost: found, .. }) => cost == found,
        (None, GoapOutcome::ProvenInfeasible { .. }) => true,
        _ => false,
    };
    if !agrees {
        disagreements.push(format!("{label}: reference {reference:?}, plan_goap {got:?}"));
    }
}

/// OR-01.T3, second sentence (spec 16.1: "GOAP shall support nonnegative action costs and bounded search
/// with an admissible heuristic when optimality is requested"). `plan_goap` finds a minimum-cost plan on
/// seeded bounded problems and on a hand-written case, against a brute-force reference search: the same
/// cost, or the same disposition when no plan exists.
#[test]
fn or01_t3_goap_minimum_cost_against_reference_search() {
    // The hand-written case: goal {a, b, c}; setup (1) makes ready; triple (1, needs ready) gives a, b, c;
    // direct (3) gives a, b, c. The minimum is [setup, triple] at 2.
    let goal = GoapState::from([("a".into(), true.into()), ("b".into(), true.into()), ("c".into(), true.into())]);
    let hand_written = Problem {
        initial: GoapState::from([
            ("a".into(), false.into()),
            ("b".into(), false.into()),
            ("c".into(), false.into()),
            ("ready".into(), false.into()),
        ]),
        goal: goal.clone(),
        actions: vec![
            GoapAction::exact("setup", 1, GoapState::new(), GoapState::from([("ready".into(), true.into())])),
            GoapAction::exact("triple", 1, GoapState::from([("ready".into(), true.into())]), goal.clone()),
            GoapAction::exact("direct", 3, GoapState::new(), goal.clone()),
        ],
    };

    let mut disagreements = Vec::new();
    compare(&hand_written, "the hand-written case", &mut disagreements);
    for seed in 0..1000u64 {
        let problem = bounded_problem(&mut BranchRng::seeded(seed, "or01_t3"));
        compare(&problem, &format!("seed {seed}"), &mut disagreements);
    }
    assert!(
        disagreements.is_empty(),
        "{} problem(s) disagree with the reference search (first {} shown):\n{}",
        disagreements.len(),
        disagreements.len().min(12),
        disagreements.iter().take(12).cloned().collect::<Vec<_>>().join("\n")
    );
}
