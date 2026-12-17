//! BA-CAR-001, build lane `oracle-tests`: tests of the ORACLE library and the reference arbiter as they
//! stood (no line under `src/` changed for OR-02 and OR-03; OR-01.T3's heuristic was corrected under D9 in lane
//! ORACLE-1, and the actions here are written in the typed form that lane gave the library). OR-02: decisions
//! under uncertainty (spec 16.1 MCTS, spec 15, spec 15.1). OR-03: temporal and resource feasibility (spec 13,
//! spec 16.1 dispositions).

#![cfg(feature = "algorithms")]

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

/// OR-02.T1, in one fixture (spec 16: Monte Carlo tree search gives "Candidate estimates and visit statistics").
/// One decision with two actions: the opponent has led a 5, player 0 holds [10, 2] and the opponent [2, 7]. Player
/// 0 answers with one card; the opponent then leads one of its two at random (the search's playout), player 0
/// plays the card left and the opponent the last. Read from the model itself, answering 10 ends at 15000 or 6000
/// (the 2 ties the opponent's 2, or loses to its 7), answering 2 at 5000 or 10000: two actions, two different
/// outcome distributions. `mcts_estimates` evaluates both in the one search: an equal share of the rollouts each,
/// each action's observed outcomes exactly the two its distribution holds, its mean their mean, and the
/// best action the one `mcts_search` selects. The model is unchanged.
#[test]
fn one_fixture_evaluates_two_actions_and_reports_each_ones_outcome_distribution() {
    let fixture = || {
        let mut m = CardGameModel::new(7, vec![10, 2], vec![2, 7], vec![]);
        m.table_card = Some(5);
        m
    };
    // Ground truth from the model: answer, then each opponent lead, then the forced cards.
    let distribution = |answer: i64| -> BTreeSet<i64> {
        let other_mine = if answer == 10 { 2 } else { 10 };
        [2i64, 7]
            .iter()
            .map(|&lead| {
                let mut b = fixture().fork("truth");
                b.apply(&answer).unwrap();
                b.apply(&lead).unwrap();
                b.apply(&other_mine).unwrap();
                b.apply(&(9 - lead)).unwrap();
                assert!(b.is_terminal());
                b.evaluate(0)
            })
            .collect()
    };
    assert_eq!(distribution(10), BTreeSet::from([6000, 15000]));
    assert_eq!(distribution(2), BTreeSet::from([5000, 10000]));

    let model = fixture();
    let before = model.clone();
    let est = mcts_estimates(&model, 99, 60);
    assert_eq!(model, before, "the search evaluates on forks");
    assert_eq!(est.rollouts, 60);
    let actions: Vec<i64> = est.candidates.iter().map(|c| c.action).collect();
    assert_eq!(actions, [2, 10], "both actions of the one decision are evaluated");
    for c in &est.candidates {
        assert_eq!(c.visits, 30, "card {}: an equal share of the rollouts", c.action);
        assert_eq!(c.outcomes.values().sum::<u64>(), c.visits, "card {}: every rollout is in the distribution", c.action);
        let observed: BTreeSet<i64> = c.outcomes.keys().copied().collect();
        assert_eq!(observed, distribution(c.action), "card {}: the observed outcomes are its distribution", c.action);
        let total: i64 = c.outcomes.iter().map(|(v, n)| v * *n as i64).sum();
        assert_eq!(c.total, total);
        assert_eq!(c.mean, Some(total / c.visits as i64), "card {}", c.action);
    }
    assert_ne!(est.candidates[0].outcomes.keys().collect::<Vec<_>>(), est.candidates[1].outcomes.keys().collect::<Vec<_>>());
    let best = est.best().unwrap();
    let other = est.candidates.iter().find(|c| c.action != best.action).unwrap();
    assert!(best.mean > other.mean, "{est:?}");
    let search = mcts_search(&model, 99, 60);
    assert_eq!(search.best_action, Some(best.action));
    assert_eq!(search.score, best.mean.unwrap());
    // The same seed gives the same estimates; another seed is another sample of the same two distributions.
    assert_eq!(mcts_estimates(&model, 99, 60), est);
    let again = mcts_estimates(&model, 5, 60);
    for (a, b) in again.candidates.iter().zip(&est.candidates) {
        assert_eq!(a.outcomes.keys().collect::<Vec<_>>(), b.outcomes.keys().collect::<Vec<_>>());
    }
    assert_eq!(model, before);
}

/// OR-02.T2 (spec 16.1: "MCTS shall define selection, expansion, simulation, and backup policies";
/// spec 15: "A branch shall not modify its parent or send live requests"; spec 15.1: "Hypothetical sampling
/// shall not advance the live world's random stream"). Two searches under one seed select the same action
/// and report the same result; after each, the model is as it was before: its state, its hash and its rng.
/// Besides the model's own `hash` (spec 15), which covers the model state but not its random stream, the
/// model is fingerprinted whole, private fields included, through its `Debug` rendering.
#[test]
fn the_same_seed_selects_the_same_action_and_the_search_changes_no_authoritative_state() {
    let model = CardGameModel::new(123, vec![2, 7, 10], vec![3, 6, 9], vec![1, 4, 5, 8]);
    let before = model.clone();
    let hash_before = json::hash(&Value::from(format!("{model:?}")));
    let rng_before = model.rng.clone();
    let own_hash = model.hash();

    let first = mcts_search(&model, 99, 60);
    assert!(first.best_action.is_some());
    assert_eq!(model, before);
    assert_eq!(json::hash(&Value::from(format!("{model:?}"))), hash_before);
    assert_eq!(model.rng, rng_before);
    assert_eq!(model.rng.draws, 0);

    assert_eq!(model.hash(), own_hash);
    let second = mcts_search(&model, 99, 60);
    assert_eq!(first, second, "two searches under one seed disagree");
    assert_eq!(model, before);
    assert_eq!(json::hash(&Value::from(format!("{model:?}"))), hash_before);
    assert_eq!(model.rng, rng_before);
    assert_eq!(model.rng.draws, 0);

    // The fingerprint is not blind: a model that did change hashes differently.
    let mut moved = before.clone();
    moved.apply(&2).unwrap();
    assert_ne!(json::hash(&Value::from(format!("{moved:?}"))), hash_before);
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
    // Each rejection names the selected claims it is incompatible with: the holder of the scope, the holder of the
    // group, and the selected claims that took the gold it needed.
    let with = |id: &str| out.rejected.iter().find(|r| r.result_id == id).map(|r| r.conflicts_with.clone()).unwrap();
    assert_eq!(with("res:scope-clash"), ["res:keep-high"]);
    assert_eq!(with("res:group-clash"), ["res:group-first"]);
    assert_eq!(with("res:over-budget"), ["res:group-first", "res:keep-high"]);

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
        ctx.payload = Value::map([("initial", Value::Map(initial.clone().into())), ("goal", Value::Map(goal.clone().into()))]);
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

/// OR-03.T3's other half (spec 16.1: the module "shall distinguish a feasible result, proven infeasibility ...";
/// "Every algorithm shall return a disposition that reflects the actual search result"; D-22: "Finite reference
/// domains produce verified legal solutions or accurate dispositions"). A sum cap is not broken while a variable it
/// names can still bring the sum down: x = 2 is over a cap of 1 on its own, but y = -1 brings x + y to 1. The
/// solver used to cut the branch on the partial sum, try every value, and answer proven infeasible for a problem
/// that has a solution. Each answer is checked against every assignment of the domains (a brute-force reference), on
/// the hand case and on bounded problems with negative values.
#[test]
fn a_sum_cap_is_not_proven_infeasible_while_a_later_value_can_bring_the_sum_down() {
    let problem = CspProblem {
        domains: BTreeMap::from([("x".into(), vec![2]), ("y".into(), vec![-1, 3])]),
        constraints: vec![Constraint::SumAtMost(vec!["x".into(), "y".into()], 1)],
    };
    assert_eq!(
        solve_csp(&problem, 100).unwrap(),
        CspOutcome::Feasible { assignment: BTreeMap::from([("x".into(), 2), ("y".into(), -1)]), steps: 2 }
    );

    // Bounded problems: three variables over values in [-2, 2], a sum cap, a LessThan and a NotEqual.
    let holds = |c: &Constraint, a: &BTreeMap<String, i64>| match c {
        Constraint::NotEqual(l, r) => a[l] != a[r],
        Constraint::LessThan(l, r) => a[l] < a[r],
        Constraint::SumAtMost(vs, cap) => vs.iter().map(|v| a[v]).sum::<i64>() <= *cap,
    };
    for seed in 0..300u64 {
        let mut rng = BranchRng::seeded(seed, "csp_sum");
        let names = ["a", "b", "c"];
        let domains: BTreeMap<String, Vec<i64>> = names
            .iter()
            .map(|n| (n.to_string(), (0..1 + rng.below(3)).map(|_| rng.below(5) as i64 - 2).collect()))
            .collect();
        let cap = rng.below(5) as i64 - 3;
        let constraints = vec![
            Constraint::SumAtMost(vec!["a".into(), "b".into(), "c".into()], cap),
            Constraint::LessThan(names[rng.below(3) as usize].into(), names[rng.below(3) as usize].into()),
        ];
        // Brute force over every assignment.
        let mut any = false;
        for &a in &domains["a"] {
            for &b in &domains["b"] {
                for &c in &domains["c"] {
                    let asg = BTreeMap::from([("a".to_string(), a), ("b".to_string(), b), ("c".to_string(), c)]);
                    any |= constraints.iter().all(|k| holds(k, &asg));
                }
            }
        }
        let p = CspProblem { domains: domains.clone(), constraints: constraints.clone() };
        match solve_csp(&p, 10_000).unwrap() {
            CspOutcome::Feasible { assignment, .. } => {
                assert!(any, "seed {seed}: feasible but no assignment exists");
                assert!(constraints.iter().all(|k| holds(k, &assignment)), "seed {seed}: {assignment:?} breaks {constraints:?}");
                assert!(assignment.iter().all(|(v, x)| domains[v].contains(x)), "seed {seed}");
            }
            CspOutcome::ProvenInfeasible { .. } => assert!(!any, "seed {seed}: proven infeasible, but {domains:?} under {constraints:?} has a solution"),
            CspOutcome::BudgetExhausted { .. } => panic!("seed {seed}: 10000 steps exhausted on 27 assignments"),
        }
    }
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
        |a: &GoapAction, s: &GoapState| a.preconditions.iter().all(|c| matches!(c, Condition::Is(k, v) if s.get(k.as_str()) == Some(v)));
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
                    next.insert(k.into(), v.clone());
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
    let initial: GoapState = facts.iter().map(|f| (f.into(), flip(rng))).collect();
    // A shuffled order of the facts, to pick distinct ones.
    let mut order: Vec<usize> = (0..n_facts).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below((i + 1) as u64) as usize);
    }
    let n_goal = 1 + rng.below(3) as usize;
    let goal: GoapState = order[..n_goal].iter().map(|&k| (facts[k].as_str().into(), flip(rng))).collect();

    let n_random = if shaped { 1 + rng.below(3) } else { 2 + rng.below(5) } as usize;
    // (id, cost, preconditions, effects), the last two as the maps they are drawn as; converted to a GoapAction at the end.
    let mut actions: Vec<(String, i64, GoapState, GoapState)> = (0..n_random)
        .map(|i| {
            let n_pre = rng.below(3) as usize;
            let preconditions: GoapState = order[..n_pre].iter().map(|&k| (facts[k].as_str().into(), flip(rng))).collect();
            let n_eff = 1 + rng.below(3) as usize;
            let effects: GoapState = (0..n_eff)
                .map(|e| {
                    let k = order[(n_pre + e) % n_facts];
                    (facts[k].as_str().into(), flip(rng))
                })
                .collect();
            (format!("act{i}"), rng.below(4) as i64, preconditions, effects)
        })
        .collect();
    let cost = |rng: &mut BranchRng| rng.below(4) as i64;

    if shaped {
        // A fact outside the goal, at the opposite of its initial value, is what the prepared action needs.
        let outside = &facts[order[n_goal]];
        let needed = Value::Bool(initial[outside.as_str()] == Value::Bool(false));
        actions.push(("setup".into(), cost(rng), GoapState::new(), GoapState::from([(outside.into(), needed.clone())])));
        actions.push(("prepared".into(), cost(rng), GoapState::from([(outside.into(), needed)]), goal.clone()));
        actions.push(("direct".into(), cost(rng), GoapState::new(), goal.clone()));
    } else {
        // One random action takes two or three of the goal facts at their goal values ...
        let wide = rng.below(n_random as u64) as usize;
        let n_hit = if n_goal == 1 { 1 } else { 2 + rng.below((n_goal - 1) as u64) as usize };
        for &k in &order[..n_hit] {
            actions[wide].3.insert(facts[k].as_str().into(), goal[facts[k].as_str()].clone());
        }
        // ... and needs one fact outside the goal changed first, when there is one.
        if let Some(&k) = order.get(n_goal) {
            let needed = Value::Bool(initial[facts[k].as_str()] == Value::Bool(false));
            actions[wide].2.insert(facts[k].as_str().into(), needed);
        }
    }
    let actions = actions
        .into_iter()
        .map(|(id, cost, preconditions, effects)| GoapAction::exact(&id, cost, preconditions, effects))
        .collect();
    Problem { initial, goal, actions }
}

/// What the comparison over the generated problems covered: problems whose returned plan takes a zero-cost action,
/// and problems whose returned plan takes an action whose effects meet two or more goal conditions at once.
#[derive(Default)]
struct Coverage {
    solved: usize,
    infeasible: usize,
    zero_cost_in_plan: usize,
    wide_in_plan: usize,
}

/// One problem against the reference: same cost when a plan exists, same disposition when none does. A returned
/// plan is also replayed under the reference's own reading of the actions: each step applicable where it is taken,
/// the goal holding at the end, and the costs summing to the cost reported.
fn compare(problem: &Problem, label: &str, disagreements: &mut Vec<String>, coverage: &mut Coverage) {
    let reference = reference_min_cost(&problem.initial, &problem.goal, &problem.actions);
    let got = plan_goap(problem.initial.clone(), problem.goal.clone(), problem.actions.clone(), 10_000).unwrap();
    let agrees = match (&reference, &got) {
        (Some(cost), GoapOutcome::Solved { cost: found, plan, .. }) => {
            coverage.solved += 1;
            let mut state = problem.initial.clone();
            let mut sum = 0;
            let mut legal = true;
            for id in plan {
                let a = problem.actions.iter().find(|a| &a.id == id).unwrap();
                legal &= a.preconditions.iter().all(|c| matches!(c, Condition::Is(k, v) if state.get(k.as_str()) == Some(v)));
                for e in &a.effects {
                    if let Effect::Set(k, v) = e {
                        state.insert(k.into(), v.clone());
                    }
                }
                sum += a.cost;
            }
            legal &= problem.goal.iter().all(|(k, v)| state.get(k) == Some(v));
            let plan_actions: Vec<&GoapAction> = plan.iter().map(|id| problem.actions.iter().find(|a| &a.id == id).unwrap()).collect();
            if plan_actions.iter().any(|a| a.cost == 0) {
                coverage.zero_cost_in_plan += 1;
            }
            let meets = |a: &GoapAction| {
                a.effects.iter().filter(|e| matches!(e, Effect::Set(k, v) if problem.goal.get(k.as_str()) == Some(v))).count()
            };
            if plan_actions.iter().any(|a| meets(a) >= 2) {
                coverage.wide_in_plan += 1;
            }
            cost == found && legal && sum == *found
        }
        (None, GoapOutcome::ProvenInfeasible { .. }) => {
            coverage.infeasible += 1;
            true
        }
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
    let mut coverage = Coverage::default();
    compare(&hand_written, "the hand-written case", &mut disagreements, &mut coverage);
    assert_eq!(
        plan_goap(hand_written.initial.clone(), hand_written.goal.clone(), hand_written.actions.clone(), 100).unwrap(),
        GoapOutcome::Solved { plan: vec!["setup".into(), "triple".into()], cost: 2, expansions: 3 }
    );
    for seed in 0..1000u64 {
        let problem = bounded_problem(&mut BranchRng::seeded(seed, "or01_t3"));
        compare(&problem, &format!("seed {seed}"), &mut disagreements, &mut coverage);
    }
    assert!(
        disagreements.is_empty(),
        "{} problem(s) disagree with the reference search (first {} shown):
{}",
        disagreements.len(),
        disagreements.len().min(12),
        disagreements.iter().take(12).cloned().collect::<Vec<_>>().join("
")
    );
    // The bounded cases include what the criterion names, in the plans found and not only in the problems.
    assert!(coverage.solved >= 500 && coverage.infeasible >= 20, "solved {}, infeasible {}", coverage.solved, coverage.infeasible);
    assert!(coverage.zero_cost_in_plan >= 100, "plans with a zero-cost action: {}", coverage.zero_cost_in_plan);
    assert!(coverage.wide_in_plan >= 100, "plans with an action meeting several goal conditions: {}", coverage.wide_in_plan);
}

// ---------------------------------------------------------------------------------------------------------------
// OR-01.T3 in the typed mode: thresholds, relations, arithmetic effects and unknown values (spec 16.1)
// ---------------------------------------------------------------------------------------------------------------

/// A typed problem for the reference comparison.
struct TypedProblem {
    initial: GoapState,
    goal: Vec<Condition>,
    actions: Vec<GoapAction>,
}

/// The defined behaviour, read again from the documentation of `Condition`, `Effect` and `GoapAction` and written
/// here without calling the library's `holds`, `applicable` or `apply`: a comparison on an absent or non-integer fact
/// is false; an `Add` starts from the integer held or, where the fact is unknown, from the effect's declared default,
/// and is undefined with neither; the sum saturates at the type's bounds, is refused below a declared minimum and held
/// at a declared maximum; `requires_present` asks every fact the action compares or adds to for an integer.
mod typed_reference {
    use super::*;

    fn int(s: &GoapState, f: &str) -> Option<i64> {
        match s.get(f) {
            Some(Value::Int(n)) => Some(*n),
            _ => None,
        }
    }

    pub fn holds(c: &Condition, s: &GoapState) -> bool {
        match c {
            Condition::Is(f, v) => s.get(f.as_str()) == Some(v),
            Condition::AtLeast(f, k) => int(s, f).map_or(false, |n| n >= *k),
            Condition::AtMost(f, k) => int(s, f).map_or(false, |n| n <= *k),
            Condition::Compare(l, op, r) => match (int(s, l), int(s, r)) {
                (Some(a), Some(b)) => match op {
                    CompareOp::Less => a < b,
                    CompareOp::LessOrEqual => a <= b,
                    CompareOp::Greater => a > b,
                    CompareOp::GreaterOrEqual => a >= b,
                    CompareOp::Equal => a == b,
                    CompareOp::NotEqual => a != b,
                },
                _ => false,
            },
        }
    }

    pub fn applicable(a: &GoapAction, s: &GoapState) -> bool {
        if !a.preconditions.iter().all(|c| holds(c, s)) {
            return false;
        }
        if a.requires_present {
            let mut named: Vec<&String> = Vec::new();
            for c in &a.preconditions {
                match c {
                    Condition::AtLeast(f, _) | Condition::AtMost(f, _) => named.push(f),
                    Condition::Compare(l, _, r) => named.extend([l, r]),
                    Condition::Is(..) => {}
                }
            }
            for e in &a.effects {
                if let Effect::Add { fact, .. } = e {
                    named.push(fact);
                }
            }
            if !named.iter().all(|f| int(s, f).is_some()) {
                return false;
            }
        }
        apply(a, s).is_some()
    }

    /// The documented reading of the effects, in order: an Add starts from the fact's integer or, where the fact is
    /// unknown, from the effect's declared default, and is undefined with neither; the sum saturates at the type's
    /// bounds, is held at a maximum and is undefined below a minimum. An undefined effect makes the action inapplicable.
    pub fn apply(a: &GoapAction, s: &GoapState) -> Option<GoapState> {
        let mut next = s.clone();
        for e in &a.effects {
            match e {
                Effect::Set(f, v) => {
                    next.insert(f.into(), v.clone());
                }
                Effect::Add { fact, delta, min, max, default } => {
                    let base = int(&next, fact).or(*default)?;
                    let mut n = base.checked_add(*delta).unwrap_or(if *delta > 0 { i64::MAX } else { i64::MIN });
                    if min.is_some_and(|lo| n < lo) {
                        return None;
                    }
                    if let Some(hi) = max {
                        n = n.min(*hi);
                    }
                    next.insert(fact.into(), Value::Int(n));
                }
            }
        }
        Some(next)
    }

    /// Dijkstra over every reachable state: the least cost of a state that meets every goal condition.
    pub fn min_cost(p: &TypedProblem) -> Option<i64> {
        let mut best: BTreeMap<GoapState, i64> = BTreeMap::from([(p.initial.clone(), 0)]);
        let mut open: BTreeSet<(i64, GoapState)> = BTreeSet::from([(0, p.initial.clone())]);
        while let Some((cost, state)) = open.pop_first() {
            if best.get(&state) != Some(&cost) {
                continue;
            }
            if p.goal.iter().all(|c| holds(c, &state)) {
                return Some(cost);
            }
            for a in &p.actions {
                if applicable(a, &state) {
                    let next = apply(a, &state).unwrap();
                    let c = cost + a.cost;
                    if best.get(&next).map_or(true, |b| c < *b) {
                        best.insert(next.clone(), c);
                        open.insert((c, next));
                    }
                }
            }
        }
        None
    }
}

/// A bounded typed problem: three integer facts with values in [0, 4], each absent from the initial state one time in
/// five (an unknown value); a goal of one to three conditions drawn from `AtLeast`, `AtMost`, `Compare` with any of
/// the six relations and `Is`; two to six actions of cost 0 to 3 with up to two such preconditions, one to three
/// effects (an `Add` of -2 to 2 held to [0, 4], with a declared default one time in three, or a `Set`), `requires_present` one time in four. One action is made
/// wide: it sets every fact named by a threshold or equality goal condition to a value that meets it.
fn typed_problem(rng: &mut BranchRng) -> TypedProblem {
    let facts = ["a", "b", "c"];
    let pick = |rng: &mut BranchRng| facts[rng.below(3) as usize].to_string();
    let mut initial = GoapState::new();
    for f in facts {
        if rng.below(5) != 0 {
            initial.insert(f.into(), Value::Int(rng.below(5) as i64));
        }
    }
    let ops = [CompareOp::Less, CompareOp::LessOrEqual, CompareOp::Greater, CompareOp::GreaterOrEqual, CompareOp::Equal, CompareOp::NotEqual];
    let condition = |rng: &mut BranchRng| match rng.below(4) {
        0 => Condition::AtLeast(pick(rng), rng.below(5) as i64),
        1 => Condition::AtMost(pick(rng), rng.below(5) as i64),
        2 => Condition::Compare(pick(rng), ops[rng.below(6) as usize], pick(rng)),
        _ => Condition::Is(pick(rng), Value::Int(rng.below(5) as i64)),
    };
    let goal: Vec<Condition> = (0..1 + rng.below(3)).map(|_| condition(rng)).collect();
    let n_actions = 2 + rng.below(5) as usize;
    let mut actions: Vec<GoapAction> = (0..n_actions)
        .map(|i| GoapAction {
            id: format!("act{i}"),
            cost: rng.below(4) as i64,
            preconditions: (0..rng.below(3)).map(|_| condition(rng)).collect(),
            effects: (0..1 + rng.below(3))
                .map(|_| {
                    if rng.below(3) == 0 {
                        Effect::Set(pick(rng), Value::Int(rng.below(5) as i64))
                    } else {
                        let default = if rng.below(3) == 0 { Some(rng.below(5) as i64) } else { None };
                        Effect::Add { fact: pick(rng), delta: rng.below(5) as i64 - 2, min: Some(0), max: Some(4), default }
                    }
                })
                .collect(),
            requires_present: rng.below(4) == 0,
        })
        .collect();
    let wide = rng.below(n_actions as u64) as usize;
    for c in &goal {
        let set = match c {
            Condition::AtLeast(f, k) => Some((f.clone(), (*k).min(4))),
            Condition::AtMost(f, k) => Some((f.clone(), (*k).max(0))),
            Condition::Is(f, Value::Int(k)) => Some((f.clone(), *k)),
            _ => None,
        };
        if let Some((f, k)) = set {
            actions[wide].effects.push(Effect::Set(f, Value::Int(k)));
        }
    }
    TypedProblem { initial, goal, actions }
}

/// OR-01.T3's second sentence in the typed mode (spec 16.1: "GOAP shall support nonnegative action costs and bounded
/// search with an admissible heuristic when optimality is requested"): on 1000 seeded typed problems `plan_goap`
/// gives the reference's least cost, or proves infeasibility where the reference finds no plan; each returned plan
/// replays under the reference's reading (each step applicable, the goal met at the end, the costs summing to the
/// cost reported). The problems include unknown values, declared defaults, `requires_present`, zero-cost actions and actions whose
/// effects meet several goal conditions, and the plans found use them: the counts are asserted.
#[test]
fn or01_t3_typed_goap_minimum_cost_against_reference_search() {
    // The hand-written case in the typed form: three thresholds; `setup` (cost 1) raises `ready`, `triple` (cost 1,
    // needs ready at least 1) raises all three, `direct` (cost 3) raises all three at once. The least cost is 2 by
    // [setup, triple]; a heuristic that counts unmet goal conditions pops `direct` first and returns cost 3.
    let at_least_one = |f: &str| Condition::AtLeast(f.into(), 1);
    let raise = |f: &str| Effect::Add { fact: f.into(), delta: 1, min: Some(0), max: Some(1), default: None };
    let hand = TypedProblem {
        initial: ["a", "b", "c", "ready"].iter().map(|f| (f.into(), Value::Int(0))).collect(),
        goal: vec![at_least_one("a"), at_least_one("b"), at_least_one("c")],
        actions: vec![
            GoapAction { id: "setup".into(), cost: 1, effects: vec![raise("ready")], ..Default::default() },
            GoapAction { id: "triple".into(), cost: 1, preconditions: vec![at_least_one("ready")], effects: vec![raise("a"), raise("b"), raise("c")], ..Default::default() },
            GoapAction { id: "direct".into(), cost: 3, effects: vec![raise("a"), raise("b"), raise("c")], ..Default::default() },
        ],
    };
    assert_eq!(typed_reference::min_cost(&hand), Some(2));
    assert!(
        matches!(plan_goap(hand.initial.clone(), hand.goal.clone(), hand.actions.clone(), 100).unwrap(), GoapOutcome::Solved { ref plan, cost: 2, .. } if plan == &["setup", "triple"]),
        "the typed hand-written case"
    );

    let mut disagreements = Vec::new();
    let (mut solved, mut infeasible, mut zero_cost, mut wide, mut with_unknown, mut from_default) = (0, 0, 0, 0, 0, 0);
    for seed in 0..1000u64 {
        let p = typed_problem(&mut BranchRng::seeded(seed, "or01_t3_typed"));
        let reference = typed_reference::min_cost(&p);
        let got = plan_goap(p.initial.clone(), p.goal.clone(), p.actions.clone(), 100_000).unwrap();
        let ok = match (&reference, &got) {
            (Some(cost), GoapOutcome::Solved { plan, cost: found, .. }) => {
                solved += 1;
                let steps: Vec<&GoapAction> = plan.iter().map(|id| p.actions.iter().find(|a| &a.id == id).unwrap()).collect();
                let mut state = p.initial.clone();
                let mut legal = true;
                for a in &steps {
                    legal &= typed_reference::applicable(a, &state);
                    state = match typed_reference::apply(a, &state) {
                        Some(next) => next,
                        None => break,
                    };
                }
                legal &= p.goal.iter().all(|c| typed_reference::holds(c, &state));
                if steps.iter().any(|a| a.cost == 0) {
                    zero_cost += 1;
                }
                // The goal conditions an action's assignments meet by themselves.
                let meets = |a: &GoapAction| {
                    p.goal
                        .iter()
                        .filter(|c| !matches!(c, Condition::Compare(..)))
                        .filter(|c| a.effects.iter().any(|e| matches!(e, Effect::Set(f, v) if typed_reference::holds(c, &GoapState::from([(f.into(), v.clone())])))))
                        .count()
                };
                if steps.iter().any(|a| meets(a) >= 2) {
                    wide += 1;
                }
                if p.initial.len() < 3 && !plan.is_empty() {
                    with_unknown += 1;
                }
                // A step that adds to a fact unknown where it is taken, so starts from its declared default.
                let mut s = p.initial.clone();
                let mut used_default = false;
                for a in &steps {
                    used_default |= a.effects.iter().any(|e| matches!(e, Effect::Add { fact, default: Some(_), .. } if !matches!(s.get(fact.as_str()), Some(Value::Int(_)))));
                    s = typed_reference::apply(a, &s).unwrap_or(s);
                }
                if used_default {
                    from_default += 1;
                }
                legal && cost == found && steps.iter().map(|a| a.cost).sum::<i64>() == *found
            }
            (None, GoapOutcome::ProvenInfeasible { .. }) => {
                infeasible += 1;
                true
            }
            _ => false,
        };
        if !ok {
            disagreements.push(format!("seed {seed}: reference {reference:?}, plan_goap {got:?}"));
        }
    }
    assert!(disagreements.is_empty(), "{} disagree (first shown):\n{}", disagreements.len(), disagreements.iter().take(8).cloned().collect::<Vec<_>>().join("\n"));
    assert!(solved >= 300 && infeasible >= 50, "solved {solved}, infeasible {infeasible}");
    assert!(zero_cost >= 50, "plans with a zero-cost action: {zero_cost}");
    assert!(wide >= 50, "plans with an action meeting several goal conditions: {wide}");
    assert!(with_unknown >= 50, "plans from a state with an unknown value: {with_unknown}");
    assert!(from_default >= 20, "plans whose Add starts from a declared default: {from_default}");
}


/// A two-stage gamble for the MCTS tests: the root player takes `risky` or `safe`, then chance (the rollout's own
/// random pick) gives `lose` or `win`, and the game ends. `risky` ends at -2000 or 10000, `safe` at 1000 or 2000: the
/// mean prefers `risky`, the worst outcome `safe`. A root action named in `refuse` is refused by the model.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Gamble {
    choice: Option<String>,
    won: Option<bool>,
    refuse: Vec<String>,
}

impl Gamble {
    fn new(refuse: &[&str]) -> Self {
        Gamble { choice: None, won: None, refuse: refuse.iter().map(|s| s.to_string()).collect() }
    }

    fn truth(choice: &str) -> BTreeSet<i64> {
        if choice == "risky" { BTreeSet::from([-2000, 10000]) } else { BTreeSet::from([1000, 2000]) }
    }
}

impl HypotheticalModel for Gamble {
    type Action = String;

    fn describe_model(&self) -> oracle::model::ModelDescriptor {
        oracle::model::ModelDescriptor {
            id: "test:gamble".into(),
            version: "1".into(),
            capabilities: oracle::model::ModelCapabilities { branchable: true, reversible: false, stochastic: true, hidden_information: false },
        }
    }
    fn current_player(&self) -> usize {
        0
    }
    fn enumerate_actions(&self, _limit: usize) -> Vec<String> {
        match (&self.choice, self.won) {
            (None, _) => vec!["risky".into(), "safe".into()],
            (Some(_), None) => vec!["lose".into(), "win".into()],
            _ => vec![],
        }
    }
    fn fork(&self, _tag: &str) -> Self {
        self.clone()
    }
    fn apply(&mut self, action: &String) -> nexus::Result<()> {
        match (&self.choice, self.won) {
            (None, _) if self.refuse.contains(action) => Err(nexus::NexusError::new(nexus::ErrorCode::PreconditionFailed, format!("{action} refused"))),
            (None, _) => {
                self.choice = Some(action.clone());
                Ok(())
            }
            (Some(_), None) => {
                self.won = Some(action == "win");
                Ok(())
            }
            _ => Err(nexus::NexusError::new(nexus::ErrorCode::InvalidTransition, "the game is over")),
        }
    }
    fn observe(&self, _player: usize) -> Value {
        Value::Null
    }
    fn evaluate(&self, _perspective: usize) -> i64 {
        match (self.choice.as_deref(), self.won) {
            (Some("risky"), Some(true)) => 10000,
            (Some("risky"), Some(false)) => -2000,
            (Some("safe"), Some(true)) => 2000,
            (Some("safe"), Some(false)) => 1000,
            _ => 0,
        }
    }
    fn is_terminal(&self) -> bool {
        self.won.is_some()
    }
}

/// OR-02, the correction: "Define ... the treatment of incomplete results" (spec 16.1: "Return a best-known result only
/// when a valid candidate exists"; "Every algorithm shall return a disposition that reflects the actual search
/// result"). With no rollout, no root action is evaluated: `mcts_search` selects nothing, score 0, and says the budget
/// was exhausted; the estimates' disposition is `BudgetExhausted`. With one rollout for two actions, the one evaluated
/// is a best-known result and the budget is still exhausted. When the model refuses every root action there is no
/// valid candidate: nothing is selected, the budget is not the reason (`budget_exhausted` false), the disposition is
/// `NoValidCandidate` and each candidate is marked refused. When it refuses one, the other is evaluated and selected and
/// the disposition is `Evaluated`. A model with no actions has no valid candidate either.
#[test]
fn mcts_selects_nothing_when_no_root_action_was_evaluated_and_says_why() {
    let cards = || {
        let mut m = CardGameModel::new(7, vec![10, 2], vec![2, 7], vec![]);
        m.table_card = Some(5);
        m
    };
    let none = mcts_search(&cards(), 1, 0);
    assert_eq!((none.best_action.clone(), none.score, none.budget_exhausted), (None, 0, true), "{none:?}");
    assert_eq!(mcts_estimates(&cards(), 1, 0).disposition, MctsDisposition::BudgetExhausted);
    let one = mcts_search(&cards(), 1, 1);
    assert_eq!((one.best_action.clone(), one.budget_exhausted), (Some(2), true), "the action evaluated is the best known: {one:?}");
    let all = mcts_search(&cards(), 1, 2);
    assert!(all.best_action.is_some() && !all.budget_exhausted);
    assert_eq!(mcts_estimates(&cards(), 1, 2).disposition, MctsDisposition::Evaluated);

    let refused = Gamble::new(&["risky", "safe"]);
    let r = mcts_search(&refused, 1, 10);
    assert_eq!((r.best_action.clone(), r.score, r.budget_exhausted), (None, 0, false), "{r:?}");
    let est = mcts_estimates(&refused, 1, 10);
    assert_eq!(est.disposition, MctsDisposition::NoValidCandidate);
    assert!(est.candidates.iter().all(|c| c.refused && c.visits == 0 && c.mean.is_none()));
    assert_eq!(mcts_search_with(&refused, 1, 10, RiskPolicy::WorstOutcome).best_action, None);

    let half = Gamble::new(&["risky"]);
    let r = mcts_search(&half, 1, 10);
    assert_eq!((r.best_action.as_deref(), r.budget_exhausted), (Some("safe"), false));
    let est = mcts_estimates(&half, 1, 10);
    assert_eq!(est.disposition, MctsDisposition::Evaluated);
    assert_eq!(est.candidates.iter().map(|c| (c.action.as_str(), c.refused)).collect::<Vec<_>>(), [("risky", true), ("safe", false)]);

    let mut over = Gamble::new(&[]);
    over.choice = Some("safe".into());
    over.won = Some(true);
    assert_eq!(mcts_estimates(&over, 1, 10).disposition, MctsDisposition::NoValidCandidate);
    assert_eq!(mcts_search(&over, 1, 10).best_action, None);
}

/// OR-02, the correction: "Define ... risk evaluation" (OR-02.T1: "A decision fixture evaluates at least two actions with
/// different outcome distributions"). Two actions, `risky` ending at -2000 or 10000 and `safe` at 1000 or 2000, read
/// from the model; the rollouts observe exactly those distributions. Under the declared `Mean` policy `risky` is
/// selected, its mean the score; under `WorstOutcome` (maximin over the observed outcomes) `safe` is, its worst outcome
/// the score. `best()` is the mean's choice; the same seed gives the same choice under each policy.
#[test]
fn a_declared_risk_policy_can_select_differently_from_the_mean() {
    let model = Gamble::new(&[]);
    let est = mcts_estimates(&model, 11, 80);
    for c in &est.candidates {
        assert_eq!(c.outcomes.keys().copied().collect::<BTreeSet<_>>(), Gamble::truth(&c.action), "{}", c.action);
    }
    let risky = est.candidates.iter().find(|c| c.action == "risky").unwrap();
    let safe = est.candidates.iter().find(|c| c.action == "safe").unwrap();
    assert!(risky.mean > safe.mean, "{est:?}");
    assert_eq!((risky.value(RiskPolicy::WorstOutcome), safe.value(RiskPolicy::WorstOutcome)), (Some(-2000), Some(1000)));

    let neutral = mcts_search_with(&model, 11, 80, RiskPolicy::Mean);
    let averse = mcts_search_with(&model, 11, 80, RiskPolicy::WorstOutcome);
    assert_eq!((neutral.best_action.as_deref(), neutral.score), (Some("risky"), risky.mean.unwrap()));
    assert_eq!((averse.best_action.as_deref(), averse.score), (Some("safe"), 1000));
    assert_eq!(mcts_search(&model, 11, 80), neutral);
    assert_eq!(est.best().map(|c| c.action.as_str()), Some("risky"));
    assert_eq!(est.best_by(RiskPolicy::WorstOutcome).map(|c| c.action.as_str()), Some("safe"));
    assert_eq!(mcts_search_with(&model, 11, 80, RiskPolicy::WorstOutcome), averse);
    assert_eq!(RiskPolicy::parse("worst_outcome").unwrap(), RiskPolicy::WorstOutcome);
    assert!(RiskPolicy::parse("best_case").is_err());
}

fn mcts_intent(op: &str, action_type: &str, parameters: Value) -> nexus::Intent {
    nexus::Intent {
        operation_id: op.into(),
        issuer_id: "host:test".into(),
        actor_ref: None,
        action_type: action_type.into(),
        schema_version: 1,
        effective_tick: None,
        expected_revisions: Default::default(),
        execution_epoch: None,
        parameters,
    }
}

/// OR-02 through the decision contract (spec 16: "Each module shall expose a direct library API and an optional
/// decision-provider adapter"; spec 28.5: "Verify identical algorithm results for equivalent input supplied through the
/// provider adapter"). `MctsProvider` is registered with a host function that builds the card fixture from the job's
/// context, and the job is begun and advanced through `nexus::Provider::submit` (`decision.begin`, `decision.advance`):
/// the result carries the same estimates as `mcts_estimates` called directly on the same model with the context's seed
/// and the slice's rollouts, proposes the same best action with the same score, and spends that many rollouts. A
/// declared `worst_outcome` policy in the context selects `safe` on the gamble where the mean selects `risky`. A slice of
/// one rollout gives a best-known proposal marked incomplete and the job reads `budget_exhausted`; a slice of none
/// gives no decision, budget exhausted; a model that refuses every action gives no decision, `NO_VALID_CANDIDATE`; an
/// unknown policy is refused at begin.
#[test]
fn the_mcts_provider_through_the_contract_returns_the_estimates_of_the_direct_call() {
    use nexus::{ErrorCode, Provider, Status};
    use oracle::runtime::DecisionRuntime;
    let cards = |ctx: &DecisionContext| -> nexus::Result<CardGameModel> {
        let hand = |k: &str| ctx.payload.get(k).and_then(Value::as_list).unwrap_or(&[]).iter().filter_map(Value::as_int).collect::<Vec<_>>();
        let mut m = CardGameModel::new(7, hand("mine"), hand("theirs"), vec![]);
        m.table_card = ctx.payload.get("table").and_then(Value::as_int);
        Ok(m)
    };
    let gamble = |ctx: &DecisionContext| -> nexus::Result<Gamble> {
        let refuse: Vec<&str> = ctx.payload.get("refuse").and_then(Value::as_list).unwrap_or(&[]).iter().filter_map(Value::as_str).collect();
        Ok(Gamble::new(&refuse))
    };
    let mut rt = DecisionRuntime::new(9);
    let card_provider = MctsProvider::new("native:mcts_cards", cards, |a: &i64| Value::Int(*a)).unwrap();
    rt.register_provider(Box::new(card_provider.clone())).unwrap();
    rt.register_provider(Box::new(MctsProvider::new("native:mcts_gamble", gamble, |a: &String| Value::from(a.as_str())).unwrap())).unwrap();

    let run = |rt: &mut DecisionRuntime, provider: &str, job: &str, payload: Value, rollouts: i64| -> (nexus::Receipt, Value) {
        let mut ctx = DecisionContext::new(job, "agent:1", DecisionStage::ActionSelection, 1, 1);
        ctx.random_seed = 99;
        ctx.payload = payload;
        let begun = rt.submit(&mcts_intent(&format!("op:begin:{job}"), messages::BEGIN, Value::map([("provider_id", provider.into()), ("context", ctx.to_value())]))).unwrap();
        if begun.status != Status::Accepted {
            return (begun, Value::Null);
        }
        let adv = rt
            .submit(&mcts_intent(&format!("op:adv:{job}"), messages::ADVANCE, Value::map([("job_id", job.into()), ("budget", Value::map([("rollout", Value::Int(rollouts))]))])))
            .unwrap();
        assert_eq!(adv.status, Status::Completed, "{adv:?}");
        let result = adv.details.get("oracle").and_then(|o| o.get("results")).and_then(Value::as_list).unwrap()[0].clone();
        (rt.status(&format!("op:begin:{job}")).unwrap(), result)
    };
    let field = |r: &Value, k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    let proposal = |r: &Value, k: &str| r.get("proposal").and_then(|p| p.get(k)).cloned().unwrap_or(Value::Null);

    // The same estimates as the direct call.
    let payload = Value::map([("mine", Value::List(vec![10.into(), 2.into()])), ("theirs", Value::List(vec![2.into(), 7.into()])), ("table", Value::Int(5))]);
    let (receipt, result) = run(&mut rt, "native:mcts_cards", "job:cards", payload.clone(), 60);
    let mut ctx = DecisionContext::new("job:direct", "agent:1", DecisionStage::ActionSelection, 1, 1);
    ctx.payload = payload;
    let direct_model = cards(&ctx).unwrap();
    let direct = mcts_estimates(&direct_model, 99, 60);
    assert_eq!(receipt.status, Status::Completed);
    assert_eq!(field(&result, "kind"), Value::from("action_proposal"));
    assert_eq!(proposal(&result, "estimates"), card_provider.estimates_to_value(&direct), "the provider's estimates are the direct call's");
    assert_eq!(proposal(&result, "action"), Value::Int(direct.best().unwrap().action));
    assert_eq!(proposal(&result, "disposition"), Value::from("evaluated"));
    let search = mcts_search(&direct_model, 99, 60);
    assert_eq!(result.get("score").and_then(|s| s.get("value")), Some(&Value::Int(search.score)));
    assert_eq!(result.get("work_used").and_then(|w| w.get("rollout")), Some(&Value::Int(60)));

    // A declared risk policy, through the context.
    let (_, neutral) = run(&mut rt, "native:mcts_gamble", "job:mean", Value::map([]), 80);
    let (_, averse) = run(&mut rt, "native:mcts_gamble", "job:worst", Value::map([("risk_policy", "worst_outcome".into())]), 80);
    assert_eq!((proposal(&neutral, "action"), proposal(&averse, "action")), (Value::from("risky"), Value::from("safe")));
    assert_eq!(proposal(&averse, "risk_policy"), Value::from("worst_outcome"));

    // Incomplete results, and no valid candidate.
    let (receipt, short) = run(&mut rt, "native:mcts_gamble", "job:short", Value::map([]), 1);
    assert_eq!((field(&short, "status"), field(&short, "reason_code")), (Value::from("budget_exhausted"), Value::from("BUDGET_EXHAUSTED_BEST_KNOWN")));
    assert_eq!((proposal(&short, "action"), proposal(&short, "complete")), (Value::from("risky"), Value::Bool(false)));
    assert_eq!((receipt.status, receipt.code), (Status::Failed, Some(ErrorCode::WorkLimitReached)));
    let (_, empty) = run(&mut rt, "native:mcts_gamble", "job:empty", Value::map([]), 0);
    assert_eq!((field(&empty, "status"), field(&empty, "kind"), field(&empty, "reason_code")), (Value::from("budget_exhausted"), Value::from("no_decision"), Value::from("BUDGET_EXHAUSTED_NO_CANDIDATE")));
    let (receipt, refused) = run(&mut rt, "native:mcts_gamble", "job:refused", Value::map([("refuse", Value::List(vec!["risky".into(), "safe".into()]))]), 10);
    assert_eq!((field(&refused, "status"), field(&refused, "kind"), field(&refused, "reason_code")), (Value::from("completed"), Value::from("no_decision"), Value::from("NO_VALID_CANDIDATE")));
    assert_eq!(receipt.status, Status::Completed);
    let (bad, _) = run(&mut rt, "native:mcts_gamble", "job:bad", Value::map([("risk_policy", "best_case".into())]), 10);
    assert_eq!((bad.status, bad.code), (Status::Rejected, Some(ErrorCode::InvalidSchema)));
}

/// OR-02, the correction ("Define work limits, risk evaluation and the treatment of incomplete results"), for
/// `MctsProvider`'s work limits and its continuation (spec 12: "A work slice shall include the remaining job budget and
/// a per-call limit. The provider shall report cumulative consumption"; spec 16.1: "Every algorithm shall return a
/// disposition that reflects the actual search result"; D-14: "Sliced search produces equivalent result to unsliced
/// search with the same total work"; spec 19 and D-26: a checkpoint holds "continuation state" and restore retains
/// "required jobs, budgets, provider state"; GEN-05). All through `submit`:
/// - a job whose budget is 60 rollouts, advanced with slices 1 and 59 (and 7, 13, 40; 60; 100), reads `partial`
///   (running) while rollouts remain and ends `completed`/`BEST_ESTIMATE` with the estimates, action and score of
///   `mcts_estimates(model, seed, 60)` and `work_used` 60, never above it, and a further advance spends nothing;
/// - a job whose budget is smaller than one rollout per action ends `budget_exhausted`/`BUDGET_EXHAUSTED_BEST_KNOWN`
///   only once its budget, not a slice, is spent;
/// - a job begun and advanced 25 rollouts, checkpointed through `nexus::contract::Checkpoint` (as text) and restored
///   into a fresh runtime with the provider registered again, advances to its uninterrupted twin's result with the
///   provider still `ready`; so does a job checkpointed before its first advance, and one checkpointed when done;
/// - a checkpoint whose job the host's builder no longer models as it did (a different model for the same context) is
///   refused `STALE_CURSOR` (STALE_CONTEXT), the runtime and the provider left as they were.
#[test]
fn the_mcts_provider_spends_the_job_budget_across_slices_and_its_jobs_survive_a_checkpoint() {
    use nexus::contract::Checkpoint;
    use nexus::{ErrorCode, Provider, Status};
    use oracle::runtime::DecisionRuntime;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    // The host's builder reads its own state as well as the context: once `moved` is set, the table card it models is
    // another, as when the world a host reads its model from no longer stands where the job's context says.
    let moved = Arc::new(AtomicBool::new(false));
    let world_moved = moved.clone();
    let cards = move |ctx: &DecisionContext| -> nexus::Result<CardGameModel> {
        let hand = |k: &str| ctx.payload.get(k).and_then(Value::as_list).unwrap_or(&[]).iter().filter_map(Value::as_int).collect::<Vec<_>>();
        let mut m = CardGameModel::new(7, hand("mine"), hand("theirs"), vec![]);
        m.table_card = ctx.payload.get("table").and_then(Value::as_int).map(|t| if world_moved.load(Ordering::SeqCst) { t + 1 } else { t });
        Ok(m)
    };
    let gamble = |ctx: &DecisionContext| -> nexus::Result<Gamble> {
        let refuse: Vec<&str> = ctx.payload.get("refuse").and_then(Value::as_list).unwrap_or(&[]).iter().filter_map(Value::as_str).collect();
        Ok(Gamble::new(&refuse))
    };
    let card_provider = MctsProvider::new("native:mcts_cards", cards.clone(), |a: &i64| Value::Int(*a)).unwrap();
    let gamble_provider = MctsProvider::new("native:mcts_gamble", gamble, |a: &String| Value::from(a.as_str())).unwrap();
    assert!(card_provider.descriptor().resumable);
    assert!(card_provider.descriptor().checkpoint_supported);
    assert_eq!(card_provider.descriptor().state_schema.as_deref(), Some(MCTS_PROVIDER_STATE));
    let fresh = || {
        let mut rt = DecisionRuntime::new(9);
        rt.register_provider(Box::new(card_provider.clone())).unwrap();
        rt.register_provider(Box::new(gamble_provider.clone())).unwrap();
        rt
    };
    let payload = Value::map([("mine", Value::List(vec![10.into(), 2.into()])), ("theirs", Value::List(vec![2.into(), 7.into()])), ("table", Value::Int(5))]);
    let job_ctx = |job: &str, budget: u64, payload: Value| {
        let mut ctx = DecisionContext::new(job, "agent:1", DecisionStage::ActionSelection, 1, 1);
        ctx.random_seed = 99;
        ctx.payload = payload;
        ctx.budget = WorkBudget::single("rollout", budget);
        ctx
    };
    let begin = |rt: &mut DecisionRuntime, provider: &str, ctx: &DecisionContext| {
        let r = rt.submit(&mcts_intent(&format!("op:begin:{}", ctx.job_id), messages::BEGIN, Value::map([("provider_id", provider.into()), ("context", ctx.to_value())]))).unwrap();
        assert_eq!(r.status, Status::Accepted, "{r:?}");
    };
    let mut op = 0;
    let mut advance = |rt: &mut DecisionRuntime, job: &str, slice: i64| -> Value {
        op += 1;
        let adv = rt
            .submit(&mcts_intent(&format!("op:adv:{job}:{op}"), messages::ADVANCE, Value::map([("job_id", job.into()), ("budget", Value::map([("rollout", Value::Int(slice))]))])))
            .unwrap();
        assert_eq!(adv.status, Status::Completed, "{adv:?}");
        adv.details.get("oracle").and_then(|o| o.get("results")).and_then(Value::as_list).unwrap()[0].clone()
    };
    let field = |r: &Value, k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    let proposal = |r: &Value, k: &str| r.get("proposal").and_then(|p| p.get(k)).cloned().unwrap_or(Value::Null);
    let rollouts = |r: &Value| r.get("work_used").and_then(|w| w.get("rollout")).and_then(Value::as_int).unwrap_or(0);

    let model = cards(&job_ctx("job:direct", 60, payload.clone())).unwrap();
    let direct = mcts_estimates(&model, 99, 60);
    let direct_score = mcts_search(&model, 99, 60).score;
    assert_eq!(direct.disposition, MctsDisposition::Evaluated);

    // Slices of the job budget.
    for (n, slices) in [vec![1, 59], vec![7, 13, 40], vec![60], vec![100]].into_iter().enumerate() {
        let mut rt = fresh();
        let job = format!("job:cards:{n}");
        begin(&mut rt, "native:mcts_cards", &job_ctx(&job, 60, payload.clone()));
        let mut spent = 0;
        let mut last = Value::Null;
        for (i, slice) in slices.iter().enumerate() {
            last = advance(&mut rt, &job, *slice);
            spent = (spent + slice).min(60);
            assert_eq!(rollouts(&last), spent, "slices {slices:?}: work used is cumulative and within the budget");
            if i + 1 < slices.len() {
                assert_eq!((field(&last, "status"), field(&last, "reason_code")), (Value::from("partial"), Value::from("SLICE_COMPLETE")), "slices {slices:?}");
                assert_eq!(proposal(&last, "remaining_budget"), Value::Int(60 - spent));
                let receipt = rt.status(&format!("op:begin:{job}")).unwrap();
                assert_eq!((receipt.status, receipt.code), (Status::Running, None), "a job with rollouts left is running, not exhausted");
            }
        }
        assert_eq!((field(&last, "status"), field(&last, "reason_code")), (Value::from("completed"), Value::from("BEST_ESTIMATE")), "slices {slices:?}: {last:?}");
        assert_eq!(proposal(&last, "estimates"), card_provider.estimates_to_value(&direct), "slices {slices:?}: the estimates of mcts_estimates(model, seed, 60)");
        assert_eq!(proposal(&last, "action"), Value::Int(direct.best().unwrap().action));
        assert_eq!(last.get("score").and_then(|s| s.get("value")), Some(&Value::Int(direct_score)));
        assert_eq!(rollouts(&last), 60);
        let receipt = rt.status(&format!("op:begin:{job}")).unwrap();
        assert_eq!((receipt.status, receipt.code), (Status::Completed, None));
        let again = advance(&mut rt, &job, 10);
        assert_eq!((rollouts(&again), field(&again, "reason_code")), (60, Value::from("BEST_ESTIMATE")), "nothing more is spent");
    }

    // A budget too small to evaluate every action is exhausted only when the budget, not a slice, runs out.
    let mut rt = fresh();
    begin(&mut rt, "native:mcts_gamble", &job_ctx("job:short", 1, Value::map([])));
    let short = advance(&mut rt, "job:short", 50);
    assert_eq!((field(&short, "status"), field(&short, "reason_code"), rollouts(&short)), (Value::from("budget_exhausted"), Value::from("BUDGET_EXHAUSTED_BEST_KNOWN"), 1));
    assert_eq!(proposal(&short, "complete"), Value::Bool(false));
    let receipt = rt.status("op:begin:job:short").unwrap();
    assert_eq!((receipt.status, receipt.code), (Status::Failed, Some(ErrorCode::WorkLimitReached)));
    begin(&mut rt, "native:mcts_gamble", &job_ctx("job:two", 2, Value::map([])));
    let first = advance(&mut rt, "job:two", 1);
    assert_eq!(field(&first, "status"), Value::from("partial"), "one rollout of two spent is not exhaustion");
    let second = advance(&mut rt, "job:two", 1);
    assert_eq!((field(&second, "status"), field(&second, "reason_code"), rollouts(&second)), (Value::from("completed"), Value::from("BEST_ESTIMATE"), 2));

    // Across a checkpoint.
    let through = |rt: &DecisionRuntime| -> DecisionRuntime {
        let text = nexus::json::encode(&Checkpoint::export_checkpoint(rt).unwrap());
        let mut restored = fresh();
        Checkpoint::restore_checkpoint(&mut restored, &nexus::json::parse(&text).unwrap()).unwrap();
        assert_eq!(Checkpoint::state_hash(&restored), Checkpoint::state_hash(rt));
        restored
    };
    for first_slice in [0, 25] {
        let mut rt = fresh();
        let job = format!("job:cp:{first_slice}");
        begin(&mut rt, "native:mcts_cards", &job_ctx(&job, 60, payload.clone()));
        if first_slice > 0 {
            assert_eq!(field(&advance(&mut rt, &job, first_slice), "status"), Value::from("partial"));
        }
        let mut twin = rt.clone();
        let mut restored = through(&rt);
        assert_eq!(restored.provider_lifecycle("native:mcts_cards"), Some(ProviderLifecycle::Ready));
        let after = advance(&mut restored, &job, 60);
        let expected = advance(&mut twin, &job, 60);
        assert_eq!(after, expected, "restored after {first_slice}: the uninterrupted twin's result");
        assert_eq!(proposal(&after, "estimates"), card_provider.estimates_to_value(&direct));
        assert_eq!((field(&after, "reason_code"), rollouts(&after)), (Value::from("BEST_ESTIMATE"), 60));
        assert_eq!(restored.provider_lifecycle("native:mcts_cards"), Some(ProviderLifecycle::Ready));
        // Done, then checkpointed: the result is kept and nothing more is spent.
        let mut again = through(&restored);
        assert_eq!(advance(&mut again, &job, 60), after);
    }

    // The host's builder no longer gives the model the job was evaluating: the restore is refused, nothing changes.
    let mut rt = fresh();
    begin(&mut rt, "native:mcts_cards", &job_ctx("job:moved", 40, payload.clone()));
    advance(&mut rt, "job:moved", 10);
    let cp = Checkpoint::export_checkpoint(&rt).unwrap();
    moved.store(true, Ordering::SeqCst);
    let mut other = fresh();
    begin(&mut other, "native:mcts_gamble", &job_ctx("job:mine", 2, Value::map([])));
    let before = Checkpoint::state_hash(&other);
    let err = Checkpoint::restore_checkpoint(&mut other, &cp).unwrap_err();
    assert_eq!(err.code, ErrorCode::StaleCursor, "{err}");
    assert_eq!(Checkpoint::state_hash(&other), before, "the runtime and its providers are as they were");
    let mine = advance(&mut other, "job:mine", 2);
    assert_eq!((field(&mine, "reason_code"), rollouts(&mine)), (Value::from("BEST_ESTIMATE"), 2), "its own job still runs");
    moved.store(false, Ordering::SeqCst);
    let mut back = fresh();
    Checkpoint::restore_checkpoint(&mut back, &cp).unwrap();
    assert_eq!(field(&advance(&mut back, "job:moved", 30), "reason_code"), Value::from("BEST_ESTIMATE"), "the same checkpoint restores where the model is the same");
}
