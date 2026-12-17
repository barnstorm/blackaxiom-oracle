//! BA-CAR-001, build lane ORACLE-1: typed predicates and arithmetic effects in the GOAP library (OR-01.T1,
//! T2; spec 16, 16.1), and the CSP's refusal of a constraint on an unknown variable (OR-01.T2: "Invalid types and
//! unknown values have defined behavior"). Exact equality and assignment stay as the compatible mode: a `GoapState`
//! goal and `Condition::Is` / `Effect::Set` mean what the maps meant, and the last test here holds them to it.

#![cfg(feature = "algorithms")]

use nexus::{ErrorCode, Value};
mod common;

use common::{fact, MockWorld};
use nexus::{Observer, Provider};
use oracle::algorithms::*;
use oracle::model::{Assumptions, FactChange, HypotheticalModel, ProviderAction, ProviderModel};
use oracle::protocol::*;
use oracle::provider::DecisionProvider;
use std::collections::BTreeMap;

fn count(n: i64) -> GoapState {
    GoapState::from([("wood".into(), Value::Int(n))])
}

/// gather: wood + 1, held inside [0, 5].
fn gather() -> GoapAction {
    GoapAction {
        id: "gather".into(),
        cost: 1,
        effects: vec![Effect::Add { fact: "wood".into(), delta: 1, min: Some(0), max: Some(5), default: None }],
        ..Default::default()
    }
}

fn solved(outcome: GoapOutcome) -> (Vec<String>, i64) {
    match outcome {
        GoapOutcome::Solved { plan, cost, .. } => (plan, cost),
        other => panic!("expected a plan, got {other:?}"),
    }
}

/// OR-01.T1 (spec 16: GOAP takes "Finite symbolic state, actions, goal, cost" and gives "Plan, partial plan, or
/// search disposition"). A numeric threshold is a goal the planner reads as a number: `AtLeast(wood, 3)`. One
/// action, `gather`, adds 1 to wood through an arithmetic effect bounded to [0, 5]. From wood = 0 the plan is
/// three gatherings in order at cost 3: each step is applicable where it is taken and raises the count by one, and
/// the goal holds on the state the plan ends in. The input is equal before and after planning (an action is applied
/// to a clone of the state; ORACLE holds no state). From one or two gathered the plan is the rest of the way, from
/// three nothing is left to do, and above the declared maximum nothing can produce the goal: a disposition and not
/// a plan. A second transformation extends the chain: `saw` needs two wood, takes them and gives four planks.
#[test]
fn a_numeric_threshold_through_successive_transformations_with_no_mutation_of_the_input() {
    let actions = vec![gather()];
    let by_id = |id: &str| actions.iter().find(|a| a.id == id).unwrap();
    let goal = vec![Condition::AtLeast("wood".into(), 3)];

    let initial = count(0);
    let before = initial.clone();
    let actions_before = actions.clone();
    let (plan, cost) = solved(plan_goap(initial.clone(), goal.clone(), actions.clone(), 100).unwrap());
    assert_eq!(plan, ["gather", "gather", "gather"]);
    assert_eq!(cost, 3);
    let mut state = initial.clone();
    let mut staircase = Vec::new();
    for id in &plan {
        let action = by_id(id);
        assert!(action.applicable(&state), "{id} on {state:?}");
        state = action.apply(&state).unwrap();
        staircase.push(state.clone());
    }
    assert_eq!(staircase, [count(1), count(2), count(3)]);
    assert!(goal.iter().all(|c| c.holds(&state)), "{state:?}");
    assert_eq!(initial, before, "the input state is unchanged by planning");
    assert_eq!(actions, actions_before, "the actions are unchanged by planning");

    for (have, expected_plan, expected_cost) in [(1, vec!["gather", "gather"], 2), (2, vec!["gather"], 1), (3, vec![], 0)] {
        let (plan, cost) = solved(plan_goap(count(have), goal.clone(), actions.clone(), 100).unwrap());
        assert_eq!(plan, expected_plan, "from {have} gathered");
        assert_eq!(cost, expected_cost, "from {have} gathered");
    }

    // Above the declared maximum: no plan, a disposition. The bound saturates, so a sixth gathering leaves the
    // count where it is and the search ends rather than looping.
    assert!(matches!(plan_goap(count(0), vec![Condition::AtLeast("wood".into(), 6)], actions.clone(), 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));
    assert_eq!(gather().apply(&count(5)).unwrap(), count(5));

    // The chain: four gatherings and two sawings give eight planks at cost 8 (4 x 1 + 2 x 2), and wood never
    // drops below its minimum.
    let saw = GoapAction {
        id: "saw".into(),
        cost: 2,
        preconditions: vec![Condition::AtLeast("wood".into(), 2)],
        effects: vec![
            Effect::Add { fact: "wood".into(), delta: -2, min: Some(0), max: Some(5), default: None },
            Effect::Add { fact: "planks".into(), delta: 4, min: Some(0), max: None, default: None },
        ],
        ..Default::default()
    };
    let chain = vec![gather(), saw];
    // The planks are known to be none at the start: an Add to an unknown count would not start from zero.
    let mut initial = count(0);
    initial.insert("planks".into(), Value::Int(0));
    assert!(matches!(plan_goap(count(0), vec![Condition::AtLeast("planks".into(), 8)], chain.clone(), 10_000).unwrap(), GoapOutcome::ProvenInfeasible { .. }));
    let (plan, cost) = solved(plan_goap(initial.clone(), vec![Condition::AtLeast("planks".into(), 8)], chain.clone(), 10_000).unwrap());
    assert_eq!(cost, 8, "{plan:?}");
    assert_eq!(plan.iter().filter(|id| *id == "gather").count(), 4, "{plan:?}");
    assert_eq!(plan.iter().filter(|id| *id == "saw").count(), 2, "{plan:?}");
    let mut state = initial.clone();
    for id in &plan {
        let action = chain.iter().find(|a| a.id == *id).unwrap();
        assert!(action.applicable(&state), "{id} on {state:?}");
        state = action.apply(&state).unwrap();
    }
    assert_eq!(state.get("planks"), Some(&Value::Int(8)));
    assert_eq!(state.get("wood"), Some(&Value::Int(0)));
    assert_eq!(initial, GoapState::from([("wood".into(), Value::Int(0)), ("planks".into(), Value::Int(0))]));
}

/// OR-01.T2: "A plan can evaluate a relation between two permitted state values." `Compare(left, op, right)`
/// relates two facts of the state. Each relation is read in the direction written, on three hand states: equal
/// (3, 3), less (3, 5) and greater (5, 3). In a plan: `trade` is applicable while wood is greater than stone and
/// moves two from wood to stone; the goal is the reverse relation, so from (4, 2) the plan is one trade, and from
/// (2, 4) or at equality the action never applies and no plan exists. Through the provider the goal is data, a
/// list of conditions, and gives the same plan.
#[test]
fn a_plan_evaluates_a_relation_between_two_state_values() {
    let stock = |wood: i64, stone: i64| GoapState::from([("wood".into(), wood.into()), ("stone".into(), stone.into())]);
    let holds = |op: CompareOp, s: &GoapState| Condition::Compare("wood".into(), op, "stone".into()).holds(s);
    let (equal, less, greater) = (stock(3, 3), stock(3, 5), stock(5, 3));
    for (op, at_equal, at_less, at_greater) in [
        (CompareOp::Less, false, true, false),
        (CompareOp::LessOrEqual, true, true, false),
        (CompareOp::Greater, false, false, true),
        (CompareOp::GreaterOrEqual, true, false, true),
        (CompareOp::Equal, true, false, false),
        (CompareOp::NotEqual, false, true, true),
    ] {
        assert_eq!((holds(op, &equal), holds(op, &less), holds(op, &greater)), (at_equal, at_less, at_greater), "{op:?}");
    }

    let trade = GoapAction {
        id: "trade".into(),
        cost: 1,
        preconditions: vec![Condition::Compare("wood".into(), CompareOp::Greater, "stone".into())],
        effects: vec![
            Effect::Add { fact: "wood".into(), delta: -2, min: Some(0), max: None, default: None },
            Effect::Add { fact: "stone".into(), delta: 2, min: None, max: None, default: None },
        ],
        ..Default::default()
    };
    let goal = vec![Condition::Compare("stone".into(), CompareOp::Greater, "wood".into())];
    let (plan, cost) = solved(plan_goap(stock(4, 2), goal.clone(), vec![trade.clone()], 100).unwrap());
    assert_eq!(plan, ["trade"]);
    assert_eq!(cost, 1);
    assert_eq!(trade.apply(&stock(4, 2)).unwrap(), stock(2, 4));
    assert!(goal.iter().all(|c| c.holds(&trade.apply(&stock(4, 2)).unwrap())));
    // From the other side of the action's relation, with that relation itself as the goal, the action never
    // applies and no plan exists; at equality neither strict relation holds.
    let more_wood = || vec![Condition::Compare("wood".into(), CompareOp::Greater, "stone".into())];
    assert!(matches!(plan_goap(stock(2, 4), more_wood(), vec![trade.clone()], 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));
    assert!(matches!(plan_goap(stock(3, 3), more_wood(), vec![trade.clone()], 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));
    assert!(!trade.applicable(&stock(3, 3)), "at equality neither strict relation holds");

    // Through the provider: the goal as data is a list of conditions.
    let mut provider = GoapProvider::new("t:goap", vec![trade]).unwrap();
    let mut ctx = DecisionContext::new("job:relation", "agent:1", DecisionStage::Planning, 1, 1);
    ctx.payload = Value::map([
        ("initial", Value::Map(stock(4, 2).into())),
        ("goal", Value::List(vec![Condition::Compare("stone".into(), CompareOp::Greater, "wood".into()).to_value()])),
    ]);
    provider.begin(&ctx).unwrap();
    let res = provider.advance("job:relation", &WorkBudget::single("node_expansion", 100)).unwrap();
    assert_eq!(res.status, JobStatus::Completed);
    assert_eq!(res.kind, ResultKind::PlanProposal);
    assert_eq!(res.proposal.get("steps"), Some(&Value::List(vec!["trade".into()])));
}

/// OR-01.T2: "Invalid types and unknown values have defined behavior" (spec 5: "Distinguish unknown, absent, null,
/// false, and zero"). An unknown value is a fact absent from the state, or one holding `Value::Unknown`. A comparison
/// on an unknown value is false, whichever direction it is read (`AtMost(wood, 5)` is false on an unknown although
/// zero would pass it). An `Add` on an unknown fact is never read as zero: with no declared default it is refused
/// with `UNKNOWN_REFERENCE`, the state left as it was, so it never produces a known integer, and an action that needs
/// it is not applicable; a plan that needs it is proven infeasible, directly and through the provider. A declared
/// default is the value the Add starts from: 0 gives the old plan, 3 a shorter one, so the default is what is used.
/// An action that declares `requires_present` is applicable only where every fact it compares or adds to is present:
/// not even a declared default stands in for an unknown there.
#[test]
fn an_unknown_value_is_false_and_an_add_to_it_needs_a_declared_default() {
    let absent = GoapState::new();
    let unknown = GoapState::from([("wood".into(), Value::Unknown)]);
    for state in [&absent, &unknown] {
        assert!(!Condition::Is("wood".into(), Value::Int(0)).holds(state));
        assert!(!Condition::AtLeast("wood".into(), 1).holds(state));
        assert!(!Condition::AtMost("wood".into(), 5).holds(state), "a comparison with an unknown value is false");
        assert!(!Condition::Compare("wood".into(), CompareOp::Equal, "wood".into()).holds(state), "even a fact against itself");
    }
    // No declared default: refused, never a known integer, the state as it was.
    for state in [&absent, &unknown] {
        let err = gather().apply(state).unwrap_err();
        assert_eq!(err.code, ErrorCode::UnknownReference, "{err}");
        assert!(err.message.contains("wood"), "the refusal names the fact: {err}");
        assert!(!gather().applicable(state), "an action whose Add is undefined is not applicable");
        let mut direct = state.clone();
        let err = gather().effects[0].apply(&mut direct).unwrap_err();
        assert_eq!(err.code, ErrorCode::UnknownReference);
        assert_eq!(&direct, state, "a refused effect writes nothing");
        assert_eq!(direct.get("wood").and_then(Value::as_int), None, "no known integer is produced");
    }
    let goal = || vec![Condition::AtLeast("wood".into(), 2)];
    assert!(matches!(plan_goap(absent.clone(), goal(), vec![gather()], 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));
    assert!(matches!(plan_goap(unknown.clone(), goal(), vec![gather()], 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));
    let mut provider = GoapProvider::new("t:goap", vec![gather()]).unwrap();
    let mut ctx = DecisionContext::new("job:unknown", "agent:1", DecisionStage::Planning, 1, 1);
    ctx.payload = Value::map([("initial", Value::Map(unknown.clone().into())), ("goal", Value::List(goal().iter().map(Condition::to_value).collect()))]);
    provider.begin(&ctx).unwrap();
    let res = provider.advance("job:unknown", &WorkBudget::single("node_expansion", 100)).unwrap();
    assert_eq!((res.status, res.kind, res.reason_code.as_str()), (JobStatus::Completed, ResultKind::NoDecision, "PROVEN_INFEASIBLE"));

    // A declared default is used: from 0, two gatherings; from 3, one.
    let gather_from = |d: i64| {
        let mut g = gather();
        g.effects = vec![Effect::Add { fact: "wood".into(), delta: 1, min: Some(0), max: Some(5), default: Some(d) }];
        g
    };
    assert_eq!(gather_from(0).apply(&absent).unwrap(), count(1));
    assert_eq!(gather_from(0).apply(&unknown).unwrap(), count(1));
    assert_eq!(gather_from(3).apply(&absent).unwrap(), count(4));
    assert_eq!(gather_from(3).apply(&count(1)).unwrap(), count(2), "a known value is used, not the default");
    assert_eq!(solved(plan_goap(absent.clone(), goal(), vec![gather_from(0)], 100).unwrap()), (vec!["gather".to_string(), "gather".to_string()], 2));
    assert_eq!(solved(plan_goap(unknown.clone(), goal(), vec![gather_from(3)], 100).unwrap()), (vec!["gather".to_string()], 1));
    // The default crosses the data form and plans the same through the provider.
    let as_data = gather_from(3).to_value();
    assert_eq!(as_data.get("effects").and_then(Value::as_list).unwrap()[0].get("default"), Some(&Value::Int(3)));
    assert_eq!(GoapAction::from_value(&as_data).unwrap(), gather_from(3));
    let mut provider = GoapProvider::new("t:goap", vec![]).unwrap();
    let mut ctx = DecisionContext::new("job:default", "agent:1", DecisionStage::Planning, 1, 1);
    ctx.payload = Value::map([
        ("initial", Value::Map(unknown.clone().into())),
        ("goal", Value::List(goal().iter().map(Condition::to_value).collect())),
        ("actions", Value::List(vec![as_data])),
    ]);
    provider.begin(&ctx).unwrap();
    let res = provider.advance("job:default", &WorkBudget::single("node_expansion", 100)).unwrap();
    assert_eq!(res.proposal.get("steps"), Some(&Value::List(vec!["gather".into()])));
    // Presence required: the default does not stand in.
    let mut present_only = gather_from(0);
    present_only.requires_present = true;
    assert!(!present_only.applicable(&absent));
    assert!(present_only.applicable(&count(1)));

    let saw = GoapAction {
        id: "saw".into(),
        cost: 1,
        preconditions: vec![Condition::AtLeast("wood".into(), 2)],
        effects: vec![Effect::Add { fact: "planks".into(), delta: 4, min: None, max: None, default: None }],
        ..Default::default()
    };
    assert!(!saw.applicable(&absent), "a comparison on an unknown is false, so the action does not apply");

    let mut gather_present = gather();
    gather_present.requires_present = true;
    assert!(!gather_present.applicable(&absent), "with presence required the action does not apply to an unknown");
    assert!(!gather_present.applicable(&unknown));
    assert!(gather_present.applicable(&count(2)));
    assert_eq!(gather_present.apply(&count(2)).unwrap(), count(3));
    // Presence is required of every fact the action compares or adds to.
    let swap = GoapAction {
        id: "swap".into(),
        cost: 1,
        preconditions: vec![Condition::Compare("wood".into(), CompareOp::Greater, "stone".into())],
        effects: vec![Effect::Add { fact: "gold".into(), delta: 1, min: None, max: None, default: None }],
        requires_present: true,
        ..Default::default()
    };
    let wood_stone = GoapState::from([("wood".into(), 3.into()), ("stone".into(), 2.into())]);
    assert!(!swap.applicable(&GoapState::from([("wood".into(), 3.into())])), "stone is absent");
    assert!(!swap.applicable(&wood_stone), "gold, which the action adds to, is absent");
    assert!(swap.applicable(&GoapState::from([("wood".into(), 3.into()), ("stone".into(), 2.into()), ("gold".into(), 0.into())])));

    // In a plan.
    let goal = vec![Condition::AtLeast("wood".into(), 3)];
    let (plan, cost) = solved(plan_goap(count(1), goal.clone(), vec![gather_present.clone()], 100).unwrap());
    assert_eq!(plan, ["gather", "gather"]);
    assert_eq!(cost, 2);
    assert!(matches!(plan_goap(absent.clone(), goal, vec![gather_present], 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));
    assert_eq!(absent, GoapState::new());
}

/// OR-01.T2: "Invalid types ... have defined behavior." A type mismatch, a Boolean fact in a numeric condition, is
/// refused when the action is defined in a problem, with a named code: `GoapSearch::new` (where a negative cost is
/// refused) validates every action and the goal against the problem, so `plan_goap` and the provider's `begin`
/// refuse it too. What is checked: a fact used as a number (`AtLeast`, `AtMost`, either side of `Compare`, an
/// `Add`) must be an integer or unknown everywhere the problem can give it a value: in the initial state and in
/// every action's assignments. An `Add` whose declared minimum exceeds its maximum is refused as well. Booleans in
/// the equality mode, and a Boolean assigned to a fact nothing reads as a number, are as allowed as before.
#[test]
fn a_type_mismatch_is_refused_when_the_action_is_defined() {
    let flag_true = GoapState::from([("flag".into(), true.into())]);
    let done = || Goal::from(vec![Condition::Is("done".into(), true.into())]);
    let is_refused = |r: nexus::Result<GoapOutcome>, action: &str, fact: &str| match r {
        Err(e) => {
            assert_eq!(e.code, ErrorCode::InvalidSchema, "{e}");
            assert!(e.message.contains(action) && e.message.contains(fact), "the refusal names the action and the fact: {e}");
            assert!(e.message.contains("Bool"), "the refusal names the type held: {e}");
        }
        Ok(other) => panic!("expected a refusal, got {other:?}"),
    };

    // Each kind of numeric use, in an action's conditions and effects.
    let uses = [
        (GoapAction { id: "least".into(), cost: 1, preconditions: vec![Condition::AtLeast("flag".into(), 3)], ..Default::default() }, "flag"),
        (GoapAction { id: "most".into(), cost: 1, preconditions: vec![Condition::AtMost("flag".into(), 3)], ..Default::default() }, "flag"),
        (GoapAction { id: "left".into(), cost: 1, preconditions: vec![Condition::Compare("flag".into(), CompareOp::Less, "other".into())], ..Default::default() }, "flag"),
        (GoapAction { id: "right".into(), cost: 1, preconditions: vec![Condition::Compare("other".into(), CompareOp::Less, "flag".into())], ..Default::default() }, "flag"),
        (GoapAction { id: "add".into(), cost: 1, effects: vec![Effect::Add { fact: "flag".into(), delta: 1, min: None, max: None, default: None }], ..Default::default() }, "flag"),
    ];
    for (action, fact) in &uses {
        is_refused(plan_goap(flag_true.clone(), done(), vec![action.clone()], 100), &action.id, fact);
    }
    // The goal's conditions are held to the same rule.
    let err = plan_goap(flag_true.clone(), vec![Condition::AtLeast("flag".into(), 1)], vec![], 100).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidSchema);
    assert!(err.message.contains("goal") && err.message.contains("flag"), "{err}");

    // Assigned elsewhere: the initial state holds no flag, but another action assigns a Boolean to it.
    let setter = GoapAction { id: "raise".into(), cost: 1, effects: vec![Effect::Set("flag".into(), true.into())], ..Default::default() };
    let add = uses[4].0.clone();
    let err = GoapSearch::new(GoapState::new(), Goal::default(), vec![add, setter]).err().unwrap();
    assert_eq!(err.code, ErrorCode::InvalidSchema);
    assert!(err.message.contains("add") && err.message.contains("raise") && err.message.contains("flag"), "the refusal names the action refused and the one that assigns: {err}");

    // An Add whose minimum exceeds its maximum.
    let bad_bounds = GoapAction {
        id: "bad".into(),
        cost: 1,
        effects: vec![Effect::Add { fact: "wood".into(), delta: 1, min: Some(5), max: Some(1), default: None }],
        ..Default::default()
    };
    let err = plan_goap(count(0), Goal::default(), vec![bad_bounds], 100).err().unwrap();
    assert_eq!(err.code, ErrorCode::InvalidSchema);
    assert!(err.message.contains("bad"), "{err}");

    // Through the provider: the context's initial state holds the Boolean, and the job does not begin.
    let mut provider = GoapProvider::new("t:goap", vec![uses[0].0.clone()]).unwrap();
    let mut ctx = DecisionContext::new("job:flag", "agent:1", DecisionStage::Planning, 1, 1);
    ctx.payload = Value::map([("initial", Value::Map(flag_true.clone().into())), ("goal", Value::Map(GoapState::from([("done".into(), true.into())]).into()))]);
    assert_eq!(provider.begin(&ctx).unwrap_err().code, ErrorCode::InvalidSchema);

    // Controls: Booleans in the equality mode, and a Boolean assigned to a fact nothing reads as a number.
    let ok = GoapAction {
        id: "raise".into(),
        cost: 1,
        preconditions: vec![Condition::Is("flag".into(), false.into())],
        effects: vec![Effect::Set("flag".into(), true.into()), Effect::Add { fact: "wood".into(), delta: 1, min: None, max: None, default: None }],
        ..Default::default()
    };
    let (plan, cost) = solved(plan_goap(flag_true.clone(), vec![Condition::Is("flag".into(), true.into())], vec![ok], 100).unwrap());
    assert_eq!((plan, cost), (vec![], 0));
    let add_wood = GoapAction { id: "add_wood".into(), cost: 1, effects: vec![Effect::Add { fact: "wood".into(), delta: 1, min: None, max: None, default: None }], ..Default::default() };
    let (plan, _) = solved(plan_goap(count(1), vec![Condition::AtLeast("wood".into(), 2)], vec![add_wood], 100).unwrap());
    assert_eq!(plan, ["add_wood"]);
}

/// The compatible mode (OR-01, the correction: "Retain exact equality and assignment as a compatible mode"). The
/// symbolic fixture of the acceptance suite, written in the typed form, plans as the maps did: one plan
/// (`get_axe`, `chop_wood`, `build_fire`, cost 4), sliced equals unsliced, an exhausted budget is not a proof,
/// an unreachable goal is proven infeasible. A `GoapState` goal is the same goal as `Condition::Is`, and a map
/// converts to the typed form. An unknown key or a mismatched type in an equality condition makes the action not
/// applicable, as before. Assignments apply in order, so two on one fact leave the last.
#[test]
fn equality_and_assignment_still_work_as_before() {
    let actions = vec![
        GoapAction { id: "get_axe".into(), cost: 1, effects: vec![Effect::Set("has_axe".into(), true.into())], ..Default::default() },
        GoapAction { id: "chop_wood".into(), cost: 2, preconditions: vec![Condition::Is("has_axe".into(), true.into())], effects: vec![Effect::Set("has_wood".into(), true.into())], ..Default::default() },
        GoapAction { id: "build_fire".into(), cost: 1, preconditions: vec![Condition::Is("has_wood".into(), true.into())], effects: vec![Effect::Set("warm".into(), true.into())], ..Default::default() },
    ];
    let init = GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]);
    let goal = GoapState::from([("warm".into(), true.into())]);

    let unsliced = plan_goap(init.clone(), goal.clone(), actions.clone(), 100).unwrap();
    assert!(matches!(&unsliced, GoapOutcome::Solved { plan, cost: 4, .. } if plan == &vec!["get_axe", "chop_wood", "build_fire"]));
    let mut search = GoapSearch::new(init.clone(), goal.clone(), actions.clone()).unwrap();
    let mut sliced = GoapOutcome::BudgetExhausted { expansions: 0 };
    for _ in 0..50 {
        sliced = search.step(1);
        if matches!(sliced, GoapOutcome::Solved { .. }) {
            break;
        }
    }
    assert_eq!(unsliced, sliced, "sliced search equals unsliced search");
    assert!(matches!(plan_goap(init.clone(), goal.clone(), actions.clone(), 1).unwrap(), GoapOutcome::BudgetExhausted { .. }));
    assert!(matches!(plan_goap(init.clone(), GoapState::from([("can_fly".into(), true.into())]), actions.clone(), 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));
    assert_eq!(init, GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]));

    // The map form and the typed form are the same goal, and the same actions.
    let typed_goal = Goal::from(goal.clone());
    assert_eq!(typed_goal, Goal(vec![Condition::Is("warm".into(), true.into())]));
    assert_eq!(plan_goap(init.clone(), typed_goal, actions.clone(), 100).unwrap(), unsliced);
    let typed: Vec<GoapAction> = actions
        .iter()
        .map(|a| GoapAction {
            id: a.id.clone(),
            cost: a.cost,
            preconditions: a.preconditions.clone(),
            effects: a.effects.clone(),
            requires_present: a.requires_present,
        })
        .collect();
    assert_eq!(typed, actions);
    let from_maps = GoapAction::exact("chop_wood", 2, GoapState::from([("has_axe".into(), true.into())]), GoapState::from([("has_wood".into(), true.into())]));
    assert_eq!(from_maps, actions[1]);

    // An unknown key, or a value of another type, matches nothing: the action is not applicable.
    assert!(!actions[1].applicable(&GoapState::new()));
    assert!(!actions[1].applicable(&GoapState::from([("has_axe".into(), 1.into())])));
    assert!(actions[1].applicable(&GoapState::from([("has_axe".into(), true.into())])));
    // Assignments apply in order: the last one on a fact is the one that stands.
    let twice = GoapAction { id: "twice".into(), cost: 1, effects: vec![Effect::Set("has_axe".into(), true.into()), Effect::Set("has_axe".into(), false.into())], ..Default::default() };
    assert_eq!(twice.apply(&init).unwrap().get("has_axe"), Some(&Value::Bool(false)));
}

/// OR-01.T2, the CSP defect (spec 16: Constraints take "Variables, finite domains, constraints"; spec 16.1: the
/// module "shall distinguish a feasible result, proven infeasibility, proven optimum, and exhausted search without
/// proof"). A constraint that names a variable outside the problem's domains is refused with a named code before
/// any step is spent, where it used to be skipped and the first assignment returned as if it did not exist. Every
/// kind of constraint is checked. Declared, the same constraints bind as before.
#[test]
fn a_constraint_on_an_unknown_variable_is_refused_with_a_named_code() {
    let constraints = || vec![Constraint::LessThan("ghost".into(), "x".into()), Constraint::NotEqual("y".into(), "ghost".into())];
    let problem = |ghost: Option<i64>| {
        let mut domains = BTreeMap::from([("x".into(), vec![1, 2]), ("y".into(), vec![1, 2])]);
        if let Some(g) = ghost {
            domains.insert("ghost".into(), vec![g]);
        }
        CspProblem { domains, constraints: constraints() }
    };
    let err = solve_csp(&problem(None), 100).err().unwrap();
    assert_eq!(err.code, ErrorCode::UnknownReference);
    assert!(err.message.contains("ghost"), "the refusal names the variable: {err}");

    let capped = CspProblem {
        domains: BTreeMap::from([("x".into(), vec![2])]),
        constraints: vec![Constraint::SumAtMost(vec!["x".into(), "ghost".into()], 1)],
    };
    let err = solve_csp(&capped, 100).err().unwrap();
    assert_eq!(err.code, ErrorCode::UnknownReference);
    assert!(err.message.contains("ghost"), "{err}");

    // Declared, the same constraints rule the assignment out, as before: x rises above ghost and y leaves its value.
    assert_eq!(
        solve_csp(&problem(Some(1)), 100).unwrap(),
        CspOutcome::Feasible { assignment: BTreeMap::from([("ghost".into(), 1), ("x".into(), 2), ("y".into(), 2)]), steps: 5 }
    );
    assert!(matches!(solve_csp(&capped_with_ghost(), 100).unwrap(), CspOutcome::ProvenInfeasible { .. }), "x = 2 with ghost = 1 is over the cap");
    // Problems with every variable declared are solved as before.
    let feasible = CspProblem {
        domains: BTreeMap::from([("x".into(), vec![1, 2, 3]), ("y".into(), vec![1, 2, 3])]),
        constraints: vec![Constraint::LessThan("x".into(), "y".into()), Constraint::NotEqual("x".into(), "y".into())],
    };
    assert!(matches!(solve_csp(&feasible, 100).unwrap(), CspOutcome::Feasible { .. }));
    assert!(matches!(solve_csp(&feasible, 1).unwrap(), CspOutcome::BudgetExhausted { .. }));
}

/// The same refusal, one case at a time, so that each kind of constraint and each position a variable can be named
/// in is checked on its own (a check that read only the first variable of a constraint, or skipped one kind, or
/// stopped after the first constraint, fails here). Each problem is feasible if the unknown name is ignored: x and
/// y range over 1 and 2, and every constraint that names only them can be met, so the silent behaviour this replaces
/// would answer `Feasible`. The refusal names the variable and the constraint.
#[test]
fn every_constraint_kind_refuses_an_unknown_variable_in_every_position() {
    let ghost = || "ghost".to_string();
    let (x, y) = (|| "x".to_string(), || "y".to_string());
    let cases: Vec<(&str, Vec<Constraint>)> = vec![
        ("NotEqual, left", vec![Constraint::NotEqual(ghost(), x())]),
        ("NotEqual, right", vec![Constraint::NotEqual(x(), ghost())]),
        ("LessThan, left", vec![Constraint::LessThan(ghost(), x())]),
        ("LessThan, right", vec![Constraint::LessThan(x(), ghost())]),
        ("SumAtMost, alone", vec![Constraint::SumAtMost(vec![ghost()], 5)]),
        ("SumAtMost, first", vec![Constraint::SumAtMost(vec![ghost(), x()], 5)]),
        ("SumAtMost, last", vec![Constraint::SumAtMost(vec![x(), y(), ghost()], 5)]),
        ("SumAtMost, middle", vec![Constraint::SumAtMost(vec![x(), ghost(), y()], 5)]),
        ("second constraint", vec![Constraint::LessThan(x(), y()), Constraint::NotEqual(y(), ghost())]),
    ];
    for (label, constraints) in cases {
        let declared: Vec<Constraint> = constraints.iter().filter(|c| !c.variables().contains(&"ghost")).cloned().collect();
        let domains = BTreeMap::from([("x".into(), vec![1, 2]), ("y".into(), vec![1, 2])]);
        // Control: without the constraint that names the unknown variable, the problem is feasible.
        assert!(
            matches!(solve_csp(&CspProblem { domains: domains.clone(), constraints: declared }, 100).unwrap(), CspOutcome::Feasible { .. }),
            "{label}: the control is feasible"
        );
        let err = match solve_csp(&CspProblem { domains, constraints }, 100) {
            Err(e) => e,
            Ok(outcome) => panic!("{label}: a constraint on an unknown variable was not refused: {outcome:?}"),
        };
        assert_eq!(err.code, ErrorCode::UnknownReference, "{label}: {err}");
        assert!(err.message.contains("ghost"), "{label}: the refusal names the variable: {err}");
        assert!(
            ["NotEqual", "LessThan", "SumAtMost"].iter().any(|kind| err.message.contains(kind)),
            "{label}: the refusal names the constraint: {err}"
        );
    }
}

fn capped_with_ghost() -> CspProblem {
    CspProblem {
        domains: BTreeMap::from([("x".into(), vec![2]), ("ghost".into(), vec![1])]),
        constraints: vec![Constraint::SumAtMost(vec!["x".into(), "ghost".into()], 1)],
    }
}

/// OR-01, the correction: "Define arithmetic limits." An `Add` is held to its declared minimum and maximum, and where
/// none is declared, to the integer type's own bounds: it saturates at `i64::MAX` and `i64::MIN` and never wraps.
/// Directly: one below the maximum plus 5 is the maximum, and the maximum plus anything stays there; the minimum
/// likewise downwards; a declared maximum inside the range holds the sum at it, a declared minimum is a floor the Add
/// may not cross (`PRECONDITION_FAILED`), and bounds that cross are refused (`INVALID_SCHEMA`). In a plan: from three below the maximum, `boost` (+2) twice meets `AtLeast(x, MAX)`
/// at cost 2, ending exactly at the maximum; a goal past the maximum cannot be met, and because saturation is a fixed
/// point the search ends with a proof rather than running on. `sink` (-10) once meets `AtMost(x, MIN)` from one above
/// the minimum.
#[test]
fn arithmetic_saturates_at_the_integer_type_bounds_where_no_limit_is_declared() {
    let x = |n: i64| GoapState::from([("x".into(), Value::Int(n))]);
    let add = |delta: i64, min: Option<i64>, max: Option<i64>| GoapAction {
        id: if delta >= 0 { "boost".into() } else { "sink".into() },
        cost: 1,
        effects: vec![Effect::Add { fact: "x".into(), delta, min, max, default: None }],
        ..Default::default()
    };
    let applied = |a: GoapAction, s: GoapState| a.apply(&s).unwrap();
    assert_eq!(applied(add(5, None, None), x(i64::MAX - 1)), x(i64::MAX));
    assert_eq!(applied(add(i64::MAX, None, None), x(i64::MAX)), x(i64::MAX));
    assert_eq!(applied(add(-5, None, None), x(i64::MIN + 1)), x(i64::MIN));
    assert_eq!(applied(add(i64::MIN, None, None), x(-1)), x(i64::MIN));
    assert_eq!(applied(add(i64::MIN, None, None), x(i64::MIN)), x(i64::MIN));
    // Declared limits are the limits where they are declared: a maximum holds the sum at it, a minimum is a floor
    // the Add may not cross (refused, the state as it was), and bounds that cross are refused.
    assert_eq!(applied(add(i64::MAX, None, Some(100)), x(i64::MAX - 1)), x(100));
    assert_eq!(applied(add(-5, Some(-100), None), x(-90)), x(-95));
    assert_eq!(applied(add(-10, Some(-100), None), x(-90)), x(-100), "the minimum itself is reached");
    assert_eq!(add(i64::MIN, Some(-100), None).apply(&x(0)).unwrap_err().code, ErrorCode::PreconditionFailed);
    let mut crossed = add(1, Some(10), Some(5));
    crossed.id = "crossed".into();
    assert_eq!(crossed.apply(&x(0)).unwrap_err().code, ErrorCode::InvalidSchema, "applied directly, crossed bounds are refused");

    let boost = add(2, None, None);
    let (plan, cost) = solved(plan_goap(x(i64::MAX - 3), vec![Condition::AtLeast("x".into(), i64::MAX)], vec![boost.clone()], 100).unwrap());
    assert_eq!((plan.clone(), cost), (vec!["boost".to_string(), "boost".to_string()], 2));
    assert_eq!(applied(boost.clone(), applied(boost.clone(), x(i64::MAX - 3))), x(i64::MAX));
    let unreachable = vec![Condition::AtLeast("x".into(), i64::MAX), Condition::Is("done".into(), true.into())];
    assert!(matches!(plan_goap(x(i64::MAX - 3), unreachable, vec![boost], 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }), "saturation ends the search");
    let (plan, cost) = solved(plan_goap(x(i64::MIN + 1), vec![Condition::AtMost("x".into(), i64::MIN)], vec![add(-10, None, None)], 100).unwrap());
    assert_eq!((plan, cost), (vec!["sink".to_string()], 1));
}

/// OR-01, the correction ("Define arithmetic limits and unknown-value behavior"), and rule 2 (one operation, one
/// meaning): GOAP's `Effect::Add` and the hypothetical model's `FactChange::Add` are the same Add. For each case, the
/// same current value, delta and limits are given to both: an Add on an `x` of 5 in a GOAP state, and an Add on the
/// observed fact `camp.x` = 5 in a model built from permitted facts. Within the limits, at the maximum, at and below
/// the minimum, with crossed limits and at the integer type's bounds they give the same value or the same refusal
/// (`PRECONDITION_FAILED` below a minimum, `INVALID_SCHEMA` for crossed limits), and a refusal leaves both as they
/// were. On an unknown, both refuse with `UNKNOWN_REFERENCE`: GOAP with no declared default, the model with no
/// assumption; neither reads it as zero.
#[test]
fn effect_add_and_fact_change_add_give_the_same_result_or_the_same_refusal() {
    let world = |v: i64| MockWorld::new("r1", 1, vec![fact("camp", "x", v, "public", 1)]);
    let observer = Observer::scoped("agent.1", &["public"]);
    let model_add = |current: i64, delta: i64, min: Option<i64>, max: Option<i64>| -> nexus::Result<i64> {
        let w = world(current);
        let frontier = w.get_frontier("world").unwrap();
        let action = ProviderAction { id: "add".into(), subject: "camp".into(), predicate: "x".into(), change: FactChange::Add { delta, min, max } };
        let mut m = ProviderModel::from_permitted(&w, &observer, &frontier, &Assumptions::new(1).with_action(action.clone())).unwrap();
        match m.apply(&action) {
            Ok(()) => Ok(m.fact("camp", "x").and_then(Value::as_int).unwrap()),
            Err(e) => {
                assert_eq!(m.fact("camp", "x"), Some(&Value::Int(current)), "a refused Add leaves the model as it was");
                Err(e)
            }
        }
    };
    let goap_add = |current: i64, delta: i64, min: Option<i64>, max: Option<i64>| -> nexus::Result<i64> {
        let before = GoapState::from([("x".into(), Value::Int(current))]);
        let mut state = before.clone();
        match (Effect::Add { fact: "x".into(), delta, min, max, default: None }).apply(&mut state) {
            Ok(()) => Ok(state.get("x").and_then(Value::as_int).unwrap()),
            Err(e) => {
                assert_eq!(state, before, "a refused Add leaves the state as it was");
                Err(e)
            }
        }
    };
    let cases: Vec<(i64, i64, Option<i64>, Option<i64>, std::result::Result<i64, ErrorCode>)> = vec![
        (5, 2, Some(0), Some(10), Ok(7)),
        (5, 9, Some(0), Some(10), Ok(10)),
        (5, -5, Some(0), Some(10), Ok(0)),
        (5, -6, Some(0), Some(10), Err(ErrorCode::PreconditionFailed)),
        (5, -6, None, Some(10), Ok(-1)),
        (5, 1, Some(7), None, Err(ErrorCode::PreconditionFailed)),
        (5, 1, Some(10), Some(4), Err(ErrorCode::InvalidSchema)),
        (5, i64::MAX, None, None, Ok(i64::MAX)),
        (5, i64::MIN, None, None, Ok(i64::MIN + 5)),
        (-5, i64::MIN, None, None, Ok(i64::MIN)),
    ];
    for (current, delta, min, max, expected) in cases {
        let label = format!("{current} + {delta} within {min:?}..{max:?}");
        let (g, m) = (goap_add(current, delta, min, max), model_add(current, delta, min, max));
        match (&g, &m, &expected) {
            (Ok(a), Ok(b), Ok(want)) => assert_eq!((a, b), (want, want), "{label}"),
            (Err(a), Err(b), Err(want)) => assert_eq!((a.code, b.code), (*want, *want), "{label}: {a} / {b}"),
            _ => panic!("{label}: GOAP {g:?}, model {m:?}, expected {expected:?}"),
        }
    }

    // On an unknown: GOAP with no default, the model with no assumption, both refuse with the same code.
    let unknown_goap = (Effect::Add { fact: "x".into(), delta: 1, min: None, max: None, default: None }).apply(&mut GoapState::new()).unwrap_err();
    let w = MockWorld::new("r1", 1, vec![]);
    let frontier = w.get_frontier("world").unwrap();
    let action = ProviderAction { id: "add".into(), subject: "camp".into(), predicate: "x".into(), change: FactChange::Add { delta: 1, min: None, max: None } };
    let mut m = ProviderModel::from_permitted(&w, &observer, &frontier, &Assumptions::new(1).with_action(action.clone())).unwrap();
    let unknown_model = m.apply(&action).unwrap_err();
    assert_eq!((unknown_goap.code, unknown_model.code), (ErrorCode::UnknownReference, ErrorCode::UnknownReference));
    assert_eq!(m.fact("camp", "x"), None, "the model holds no value after the refusal");
}
