//! BA-CAR-001, build lane `oracle-d`: OR-01 and OR-03 demonstrated with the methods that exist. No line
//! under `src/` changes: the library is frozen (D4 (a)), and these tests add no machinery. OR-01: a
//! numeric threshold held as derived symbolic facts through the exact-equality GOAP, and a relation between
//! two values through the CSP (spec 16, spec 16.1). OR-03: a proposal's validity and the resource budget at
//! the arbiter (spec 13, spec 10); the lane puts that test in this file.

use nexus::{Tick, Value};
use oracle::algorithms::*;
use oracle::arbiter::{Arbiter, ArbitrationOutcome, ArbitrationPolicy, ProposalClaim};
use oracle::protocol::*;
use std::collections::BTreeMap;

/// OR-01.T1, by derived symbolic facts (spec 16: GOAP takes "Finite symbolic state, actions, goal, cost"
/// and gives "Plan, partial plan, or search disposition"). The library matches a fact by exact equality and
/// assigns an effect (`src/algorithms.rs:164-174`): it has no comparison and no arithmetic, so "at least 3
/// wood" is not a goal it can read as a number. The domain derives the count into flags, one fact per
/// threshold the content asks for: `wood_k` is true when the count is at least k. Each gather step needs the
/// flag below it and sets its own; the goal is the flag `wood_3`, which is the threshold as a derived fact.
/// `plan_goap` reaches it through the three transformations in order, enters the staircase where the count
/// already stands, gives a disposition and not a plan for a threshold nothing can produce, and leaves the
/// caller's state and actions as they were (it takes them by value and `apply` clones: `:169`; ORACLE holds
/// no state). The number itself is compared by equality only, which is the last assertion: why the flags.
#[test]
fn or01_t1_numeric_threshold_through_derived_facts() {
    // gather_k needs wood_(k-1) and sets wood_k; gather_1 needs nothing.
    let gather = |k: i64, needs: Option<i64>| GoapAction {
        id: format!("gather_{k}"),
        cost: 1,
        preconditions: needs.map_or_else(GoapState::new, |j| GoapState::from([(format!("wood_{j}"), true.into())])),
        effects: GoapState::from([(format!("wood_{k}"), true.into())]),
    };
    let actions = vec![gather(1, None), gather(2, Some(1)), gather(3, Some(2))];
    let by_id = |id: &str| actions.iter().find(|a| a.id == id).unwrap();
    // The count as flags, at k gathered: wood_j is true for every j up to k. Written out at false when
    // not held, as the content that derives them would: an absent fact matches nothing.
    let count = |k: i64| {
        GoapState::from([
            ("wood_1".into(), (k >= 1).into()),
            ("wood_2".into(), (k >= 2).into()),
            ("wood_3".into(), (k >= 3).into()),
        ])
    };
    // The threshold "at least 3", as the derived fact.
    let goal = GoapState::from([("wood_3".into(), true.into())]);

    // From nothing: the plan is the three transformations in order, at cost 3.
    let initial = count(0);
    let before = initial.clone();
    let actions_before = actions.clone();
    let plan = match plan_goap(initial.clone(), goal.clone(), actions.clone(), 100).unwrap() {
        GoapOutcome::Solved { plan, cost, .. } => {
            assert_eq!(cost, 3, "{plan:?}");
            plan
        }
        other => panic!("expected a plan to wood_3, got {other:?}"),
    };
    assert_eq!(plan, ["gather_1", "gather_2", "gather_3"]);
    // Through the successive transformations: each step is applicable where it is taken (it needs the flag
    // the step before set), each raises the count by one and keeps the flags below it, and the goal flag
    // holds on the state the plan ends in.
    let mut state = initial.clone();
    let mut staircase = Vec::new();
    for id in &plan {
        let action = by_id(id);
        assert!(action.applicable(&state), "{id} on {state:?}");
        state = action.apply(&state);
        staircase.push(state.clone());
    }
    assert_eq!(staircase, [count(1), count(2), count(3)]);
    assert!(goal.iter().all(|(k, v)| state.get(k) == Some(v)), "{state:?}");
    // The input is equal before and after planning.
    assert_eq!(initial, before);
    assert_eq!(actions, actions_before);

    // The threshold is derived from the count: from one or two gathered the plan is the rest of the
    // staircase, and from three nothing is left to do. Each is the shortest and the cheapest plan there.
    for (have, expected_plan, expected_cost) in [(1, vec!["gather_2", "gather_3"], 2), (2, vec!["gather_3"], 1), (3, vec![], 0)] {
        match plan_goap(count(have), goal.clone(), actions.clone(), 100).unwrap() {
            GoapOutcome::Solved { plan, cost, .. } => {
                assert_eq!(plan, expected_plan, "from {have} gathered");
                assert_eq!(cost, expected_cost, "from {have} gathered");
            }
            other => panic!("from {have} gathered: expected a plan, got {other:?}"),
        }
    }

    // A threshold nothing in the domain can produce is a disposition, not a plan.
    let above = GoapState::from([("wood_4".into(), true.into())]);
    assert!(matches!(plan_goap(count(0), above, actions.clone(), 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));

    // Why the flags: the number is compared by equality only. A state holding wood = 3 does not satisfy the
    // goal wood = 2, which names the exact value and not "at least 2"; it satisfies wood = 3.
    let three = GoapState::from([("wood".into(), Value::Int(3))]);
    let two = GoapState::from([("wood".into(), Value::Int(2))]);
    assert!(matches!(plan_goap(three.clone(), two, vec![], 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));
    assert!(matches!(
        plan_goap(three.clone(), three, vec![], 100).unwrap(),
        GoapOutcome::Solved { plan, cost, .. } if plan.is_empty() && cost == 0
    ));
}

/// OR-01.T2, by the CSP (spec 16: Constraints take "Variables, finite domains, constraints" and give an
/// "Assignment, infeasibility proof, or unknown"; spec 16.1: "Constraint and optimization modules shall
/// distinguish a feasible result, proven infeasibility, proven optimum, and exhausted search without
/// proof"). The CSP is the one module of the library that relates two values to each other: `LessThan` and
/// `NotEqual` each name two variables (`src/algorithms.rs:675-680`); GOAP, HTN, the rules, the FSM and the
/// behaviour tree compare one fact with one value. With two three-value domains and both relations between
/// the two variables, the assignment satisfies both, and every value is from its own domain. Each relation
/// is checked in the direction written. A variable with an empty domain is proven infeasible, and no step
/// is spent on the proof: there is no value to try.
#[test]
fn or01_t2_a_relation_between_two_values_by_csp() {
    let less_x_y = || Constraint::LessThan("x".into(), "y".into());
    let ne_x_y = || Constraint::NotEqual("x".into(), "y".into());
    let problem = CspProblem {
        domains: BTreeMap::from([("x".into(), vec![1, 2, 3]), ("y".into(), vec![1, 2, 3])]),
        constraints: vec![less_x_y(), ne_x_y()],
    };
    let (assignment, steps) = match solve_csp(&problem, 100) {
        CspOutcome::Feasible { assignment, steps } => (assignment, steps),
        other => panic!("expected a feasible assignment, got {other:?}"),
    };
    // Deterministic: variables in name order, values in domain order, the first assignment that passes
    // both relations. (1, 1) breaks both; (1, 2) passes both.
    assert_eq!(assignment, BTreeMap::from([("x".into(), 1), ("y".into(), 2)]));
    assert_eq!(steps, 3);
    assert!(assignment["x"] < assignment["y"] && assignment["x"] != assignment["y"], "{assignment:?}");
    for (var, value) in &assignment {
        assert!(problem.domains[var].contains(value), "{var} = {value} is not in its domain");
    }

    // Each relation is checked, in the direction written. With one value per domain, the outcome is the
    // relation's own truth.
    let one_each = |x: i64, y: i64, constraint: Constraint| CspProblem {
        domains: BTreeMap::from([("x".into(), vec![x]), ("y".into(), vec![y])]),
        constraints: vec![constraint],
    };
    assert!(matches!(solve_csp(&one_each(2, 1, less_x_y()), 100), CspOutcome::ProvenInfeasible { .. }), "2 < 1 is false");
    assert!(matches!(solve_csp(&one_each(1, 2, less_x_y()), 100), CspOutcome::Feasible { .. }), "1 < 2 is true");
    assert!(matches!(solve_csp(&one_each(2, 2, ne_x_y()), 100), CspOutcome::ProvenInfeasible { .. }), "2 != 2 is false");
    assert!(matches!(solve_csp(&one_each(2, 1, ne_x_y()), 100), CspOutcome::Feasible { .. }), "2 != 1 is true");

    // An empty domain is proven infeasible, with no step taken.
    let empty = CspProblem {
        domains: BTreeMap::from([("x".into(), vec![]), ("y".into(), vec![1, 2])]),
        constraints: vec![less_x_y()],
    };
    assert_eq!(solve_csp(&empty, 100), CspOutcome::ProvenInfeasible { steps: 0 });
}

/// OR-01.T2, as the code stands today and not as a requirement. The evidence report lists this as a loose
/// end for the owner (`src/algorithms.rs:699-727`); the test records it so that a change to it is seen, and
/// the library is not changed here. A constraint may name a variable that is not in `domains`.
/// `consistent` tests `NotEqual` and `LessThan` only when both their variables are assigned (`:703`,
/// `:710`), and a variable outside `domains` is never assigned, so such a constraint is never checked: the
/// solver returns the first assignment as if it did not exist. `SumAtMost` sums the variables it finds and
/// skips the rest, so there the known variables still bind. Declaring the variable changes the answer,
/// which is the contrast that shows the constraint was ignored.
#[test]
fn a_constraint_on_an_unknown_variable_is_silently_ignored_today() {
    let constraints = || vec![Constraint::LessThan("ghost".into(), "x".into()), Constraint::NotEqual("y".into(), "ghost".into())];
    let problem = |ghost: Option<i64>| {
        let mut domains = BTreeMap::from([("x".into(), vec![1, 2]), ("y".into(), vec![1, 2])]);
        if let Some(g) = ghost {
            domains.insert("ghost".into(), vec![g]);
        }
        CspProblem { domains, constraints: constraints() }
    };
    // Today: ghost is not a variable of the problem, both constraints are skipped, and x = 1, y = 1 is
    // returned although it breaks both if ghost is 1.
    assert_eq!(
        solve_csp(&problem(None), 100),
        CspOutcome::Feasible { assignment: BTreeMap::from([("x".into(), 1), ("y".into(), 1)]), steps: 2 }
    );
    // Declared at 1, the same constraints rule that assignment out: x rises above ghost and y leaves its value.
    assert_eq!(
        solve_csp(&problem(Some(1)), 100),
        CspOutcome::Feasible { assignment: BTreeMap::from([("ghost".into(), 1), ("x".into(), 2), ("y".into(), 2)]), steps: 5 }
    );

    // SumAtMost skips the unknown variable and keeps the constraint on the rest.
    let capped = |vars: &[&str]| CspProblem {
        domains: BTreeMap::from([("x".into(), vec![2])]),
        constraints: vec![Constraint::SumAtMost(vars.iter().map(|v| v.to_string()).collect(), 1)],
    };
    // With x in the sum, x = 2 is over the cap of 1: the known variable binds, and it is proven infeasible.
    assert!(matches!(solve_csp(&capped(&["x", "ghost"]), 100), CspOutcome::ProvenInfeasible { .. }));
    // With only the unknown variable in the sum, the sum is empty, nothing binds, and x = 2 is returned.
    assert_eq!(solve_csp(&capped(&["ghost"]), 100), CspOutcome::Feasible { assignment: BTreeMap::from([("x".into(), 2)]), steps: 1 });
}

/// OR-03.T1, with the arbiter's validity (spec 13: the reference arbiter first removes "invalid, expired,
/// or unauthorized proposals", then selects "a compatible set within its resource and dispatch budget" and
/// records "selected and rejected proposal IDs with reason codes"; spec 10: a result carries
/// `"valid_until_tick"`). Two proposals compete for one resource. The cheaper one, which also scores higher
/// and would be ranked first, is valid through tick 9; at the tick-10 decision it is rejected as EXPIRED
/// before its score or its need is read (`src/arbiter.rs:103-104`). The other needs 4 of the 5 wood and is
/// selected within the budget (`:147-152`): the expired proposal's 2 wood were not reserved. Controls: the
/// same two at tick 9, the last tick of the cheaper one's validity, select it and refuse the other the 4 it
/// wants from the 3 left; and with 3 wood at tick 10 nothing is selected. The boundary is the code's own: a
/// proposal is valid through its `valid_until_tick` and expired after it. No ORACLE algorithm holds a
/// duration or a deadline; what the arbiter can express is a proposal's validity at the decision tick.
#[test]
fn a_proposal_past_its_validity_is_rejected_and_a_feasible_one_is_selected() {
    // (result id, score, control scope, wood needed, valid through tick).
    const PROPOSALS: [(&str, i64, &str, i64, Tick); 2] = [
        ("res:cheap-stale", 30, "scope:gatherer-a", 2, 9),
        ("res:dearer-valid", 20, "scope:gatherer-b", 4, 10),
    ];
    let claims = || -> Vec<ProposalClaim> {
        let ctx = DecisionContext::new("job:wood", "agent:1", DecisionStage::ActionSelection, 10, 1);
        PROPOSALS
            .iter()
            .map(|(id, score, scope, wood, valid_through)| {
                let mut result = DecisionResult::completed(&ctx, id, ResultKind::ActionProposal, Value::Null);
                result.score = Some(Score { scale: "demo:utility@1".into(), value: *score });
                result.valid_until_tick = Some(*valid_through);
                let mut claim = ProposalClaim::from_result(result, "agent:1", scope);
                claim.resource_needs = BTreeMap::from([("wood".into(), *wood)]);
                claim
            })
            .collect()
    };
    fn selected(out: &ArbitrationOutcome) -> Vec<&str> {
        out.selected.iter().map(|r| r.result_id.as_str()).collect()
    }
    fn rejected(out: &ArbitrationOutcome) -> Vec<(&str, &str)> {
        out.rejected.iter().map(|r| (r.result_id.as_str(), r.reason_code.as_str())).collect()
    }
    let wood = |n: i64| BTreeMap::from([("wood".into(), n)]);

    let mut arbiter = Arbiter::new(ArbitrationPolicy::PriorityWithCommitment);
    arbiter.available_resources = wood(5);
    let out = arbiter.arbitrate(10, claims());
    // Past its validity: rejected by name, before its score or its need is read.
    assert_eq!(rejected(&out), [("res:cheap-stale", "EXPIRED")]);
    // The other is selected: 4 of 5 wood, inside the budget. The 2 wood of the expired one were not
    // reserved; had they been, 4 would not fit in the 3 left, as the control at tick 9 shows.
    assert_eq!(selected(&out), ["res:dearer-valid"]);
    assert_eq!(out.selected.len() + out.rejected.len(), PROPOSALS.len(), "every proposal is accounted for once");
    assert_eq!(arbiter.available_resources, wood(5), "the budget is spent per outcome, not drawn from the arbiter");

    // Control at tick 9: the cheaper one is still valid (expired only once the decision tick is past its
    // validity), ranks first by score, takes 2 of the 5 wood, and the other is refused the 4 it wants.
    let out9 = arbiter.arbitrate(9, claims());
    assert_eq!(selected(&out9), ["res:cheap-stale"]);
    assert_eq!(rejected(&out9), [("res:dearer-valid", "RESOURCE_BUDGET_EXCEEDED")]);

    // Control on the budget: with 3 wood at tick 10 the valid proposal is over it, and nothing is selected.
    let mut short = Arbiter::new(ArbitrationPolicy::PriorityWithCommitment);
    short.available_resources = wood(3);
    let out3 = short.arbitrate(10, claims());
    assert_eq!(selected(&out3), Vec::<&str>::new());
    assert_eq!(rejected(&out3), [("res:cheap-stale", "EXPIRED"), ("res:dearer-valid", "RESOURCE_BUDGET_EXCEEDED")]);
}
