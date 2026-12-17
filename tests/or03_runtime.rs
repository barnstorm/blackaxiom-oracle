//! BA-CAR-001 OR-03.T1 through the run-time path: a GOAP job begun by `nexus::Provider::submit` and advanced by
//! `DecisionRuntime::advance_job` (spec 9, 16.1): a deadline in the decision context rejects the low-cost
//! alternative that misses it.

#![cfg(feature = "algorithms")]

use nexus::{Provider, Status, Value};
use oracle::algorithms::*;
use oracle::protocol::*;
use oracle::runtime::DecisionRuntime;

fn submit(rt: &mut DecisionRuntime, op: &str, ctx: &DecisionContext) -> nexus::Receipt {
    let intent = nexus::Intent {
        operation_id: op.into(),
        issuer_id: "host:test".into(),
        actor_ref: None,
        action_type: "decision.begin".into(),
        schema_version: 1,
        effective_tick: None,
        expected_revisions: Default::default(),
        execution_epoch: None,
        parameters: Value::map([("provider_id", "native:goap".into()), ("context", ctx.to_value())]),
    };
    rt.submit(&intent).unwrap()
}

/// OR-03.T1 ("A fixture rejects a low-cost alternative that violates a deadline and selects a feasible
/// alternative when one exists"), by composing the planner the library has (the correction: "Compose existing
/// constraint, planning and arbitration providers. Define how time and resource constraints enter the decision
/// context"). Time enters the context as data, as the published context schema says
/// (`schemas/goap_planning_context.md`, `oracle:goap_planning_context@1`): the payload's initial state holds the clock
/// at the context's logical tick, each alternative advances it by its duration (`Effect::Add`), and the deadline is a
/// goal condition (`AtMost(clock, deadline)`); a resource the same way (`AtLeast` before, `Add` of a negative amount
/// with `min: 0`).
/// Three ways to deliver from tick 100: by cart (cost 1, 10 ticks), by courier (cost 4, 3 ticks, 2 coin) and by
/// express (cost 9, 1 tick, 2 coin). Without a deadline the cart is chosen. With the deadline 105 the cart misses it
/// and the courier, the cheapest alternative that meets it, is chosen. With the deadline 105 and 1 coin only the
/// cart is affordable and it misses: no alternative is feasible, and the job says so (proven infeasible). With the
/// deadline 101 only express meets it. All through `submit` and `advance_job`.
#[test]
fn a_low_cost_alternative_that_misses_the_deadline_is_rejected_and_a_feasible_one_is_selected() {
    let route = |id: &str, cost: i64, ticks: i64, coin: i64| {
        let mut preconditions = vec![Condition::Is("delivered".into(), false.into())];
        let mut effects = vec![Effect::Set("delivered".into(), true.into()), Effect::Add { fact: "clock".into(), delta: ticks, min: None, max: None, default: None }];
        if coin > 0 {
            preconditions.push(Condition::AtLeast("coin".into(), coin));
            effects.push(Effect::Add { fact: "coin".into(), delta: -coin, min: Some(0), max: None, default: None });
        }
        GoapAction { id: id.into(), cost, preconditions, effects, requires_present: true }
    };
    let actions = vec![route("by_cart", 1, 10, 0), route("by_courier", 4, 3, 2), route("by_express", 9, 1, 2)];
    let mut rt = DecisionRuntime::new(5);
    rt.register_provider(Box::new(GoapProvider::new("native:goap", actions).unwrap())).unwrap();

    let decide = |rt: &mut DecisionRuntime, job: &str, deadline: Option<i64>, coin: i64| -> DecisionResult {
        let mut ctx = DecisionContext::new(job, "agent:1", DecisionStage::Planning, 100, 1);
        let initial = GoapState::from([("delivered".into(), false.into()), ("clock".into(), Value::Int(ctx.logical_tick)), ("coin".into(), Value::Int(coin))]);
        let mut goal = vec![Condition::Is("delivered".into(), true.into())];
        if let Some(d) = deadline {
            goal.push(Condition::AtMost("clock".into(), d));
        }
        ctx.payload = Value::map([("initial", Value::Map(initial.into())), ("goal", Value::List(goal.iter().map(Condition::to_value).collect()))]);
        ctx.budget = WorkBudget::single("node_expansion", 100);
        let receipt = submit(rt, job, &ctx);
        assert_eq!(receipt.status, Status::Accepted, "{receipt:?}");
        rt.advance_job(job, &WorkBudget::single("node_expansion", 100)).unwrap()
    };
    let steps = |r: &DecisionResult| r.proposal.get("steps").cloned();
    let one = |id: &str| Some(Value::List(vec![id.into()]));

    let free = decide(&mut rt, "job:no-deadline", None, 5);
    assert_eq!(steps(&free), one("by_cart"), "without a deadline the low-cost alternative is chosen");
    assert_eq!(free.proposal.get("cost"), Some(&Value::Int(1)));

    let timed = decide(&mut rt, "job:deadline-105", Some(105), 5);
    assert_eq!(timed.status, JobStatus::Completed);
    assert_eq!(steps(&timed), one("by_courier"), "the cart misses the deadline; the courier is the cheapest that meets it");
    assert_eq!(timed.proposal.get("cost"), Some(&Value::Int(4)));

    let poor = decide(&mut rt, "job:deadline-105-poor", Some(105), 1);
    assert_eq!((poor.status, poor.kind, poor.reason_code.as_str()), (JobStatus::Completed, ResultKind::NoDecision, "PROVEN_INFEASIBLE"));

    let tight = decide(&mut rt, "job:deadline-101", Some(101), 5);
    assert_eq!(steps(&tight), one("by_express"));
    assert_eq!(tight.proposal.get("cost"), Some(&Value::Int(9)));
}

/// The planning contract as data (OR-01, the correction: "extend the planning contract with typed predicates and
/// transformations. Retain exact equality and assignment as a compatible mode"; spec 16: GOAP takes "Finite symbolic
/// state, actions, goal, cost"; spec 9: the context is the job's input). Every kind of condition and effect, and an
/// action with `requires_present`, round-trips through its data form. The deadline fixture above is run again with
/// the routes given as data in the context payload (`actions`) to a GOAP provider configured with none: the same
/// choices, through `submit` and `advance_job`. An action that reads a Boolean fact as a number is refused when the
/// job begins, its receipt `rejected` with `INVALID_SCHEMA`; an action whose id repeats one already defined is refused
/// with `DUPLICATE_CONFLICT`; a malformed effect is refused with `INVALID_SCHEMA`.
#[test]
fn typed_actions_given_as_data_in_the_context_plan_as_the_configured_ones_do() {
    let route = |id: &str, cost: i64, ticks: i64, coin: i64| {
        let mut preconditions = vec![Condition::Is("delivered".into(), false.into())];
        let mut effects = vec![Effect::Set("delivered".into(), true.into()), Effect::Add { fact: "clock".into(), delta: ticks, min: None, max: None, default: None }];
        if coin > 0 {
            preconditions.push(Condition::AtLeast("coin".into(), coin));
            effects.push(Effect::Add { fact: "coin".into(), delta: -coin, min: Some(0), max: None, default: None });
        }
        GoapAction { id: id.into(), cost, preconditions, effects, requires_present: true }
    };
    let routes = vec![route("by_cart", 1, 10, 0), route("by_courier", 4, 3, 2), route("by_express", 9, 1, 2)];
    let every_kind = GoapAction {
        id: "every_kind".into(),
        cost: 0,
        preconditions: vec![
            Condition::Is("flag".into(), true.into()),
            Condition::AtLeast("a".into(), 1),
            Condition::AtMost("a".into(), 9),
            Condition::Compare("a".into(), CompareOp::NotEqual, "b".into()),
        ],
        effects: vec![
            Effect::Set("flag".into(), false.into()),
            Effect::Add { fact: "a".into(), delta: -3, min: Some(0), max: None, default: None },
            Effect::Add { fact: "b".into(), delta: 2, min: None, max: Some(8), default: None },
            Effect::Add { fact: "c".into(), delta: 1, min: Some(-1), max: Some(1), default: None },
            Effect::Add { fact: "d".into(), delta: 5, min: None, max: None, default: None },
        ],
        requires_present: false,
    };
    for a in routes.iter().chain([&every_kind]) {
        assert_eq!(GoapAction::from_value(&a.to_value()).unwrap(), *a, "{a:?} as {:?}", a.to_value());
    }

    let mut rt = DecisionRuntime::new(7);
    rt.register_provider(Box::new(GoapProvider::new("native:goap", vec![]).unwrap())).unwrap();
    let job = |job: &str, deadline: Option<i64>, coin: i64, actions: Value| -> DecisionContext {
        let mut ctx = DecisionContext::new(job, "agent:1", DecisionStage::Planning, 100, 1);
        let initial = GoapState::from([("delivered".into(), false.into()), ("clock".into(), Value::Int(100)), ("coin".into(), Value::Int(coin))]);
        let mut goal = vec![Condition::Is("delivered".into(), true.into())];
        if let Some(d) = deadline {
            goal.push(Condition::AtMost("clock".into(), d));
        }
        ctx.payload = Value::map([
            ("initial", Value::Map(initial.into())),
            ("goal", Value::List(goal.iter().map(Condition::to_value).collect())),
            ("actions", actions),
        ]);
        ctx
    };
    let as_data = Value::List(routes.iter().map(GoapAction::to_value).collect());
    let steps = |r: &DecisionResult| r.proposal.get("steps").cloned();
    let one = |id: &str| Some(Value::List(vec![id.into()]));
    for (id, deadline, coin, expected) in [("job:d:none", None, 5, one("by_cart")), ("job:d:105", Some(105), 5, one("by_courier")), ("job:d:101", Some(101), 5, one("by_express"))] {
        let receipt = submit(&mut rt, id, &job(id, deadline, coin, as_data.clone()));
        assert_eq!(receipt.status, nexus::Status::Accepted, "{receipt:?}");
        let r = rt.advance_job(id, &WorkBudget::single("node_expansion", 100)).unwrap();
        assert_eq!(steps(&r), expected, "{id}");
    }
    let receipt = submit(&mut rt, "job:d:poor", &job("job:d:poor", Some(105), 1, as_data.clone()));
    assert_eq!(receipt.status, nexus::Status::Accepted);
    let poor = rt.advance_job("job:d:poor", &WorkBudget::single("node_expansion", 100)).unwrap();
    assert_eq!((poor.kind, poor.reason_code.as_str()), (ResultKind::NoDecision, "PROVEN_INFEASIBLE"));

    // Refusals when the job begins.
    let mut numeric_flag = route("flagged", 1, 1, 0);
    numeric_flag.preconditions = vec![Condition::AtLeast("delivered".into(), 1)];
    let receipt = submit(&mut rt, "job:bad-type", &job("job:bad-type", None, 5, Value::List(vec![numeric_flag.to_value()])));
    assert_eq!((receipt.status, receipt.code), (nexus::Status::Rejected, Some(nexus::ErrorCode::InvalidSchema)), "{receipt:?}");
    // A refused context is not a provider failure (spec 26: "Invalid result schema" and a crash are separate rows):
    // the provider stays ready and the next jobs are judged on their own.
    assert_eq!(rt.provider_lifecycle("native:goap"), Some(oracle::protocol::ProviderLifecycle::Ready));
    let twice = Value::List(vec![routes[0].to_value(), routes[0].to_value()]);
    let receipt = submit(&mut rt, "job:twice", &job("job:twice", None, 5, twice));
    assert_eq!((receipt.status, receipt.code), (nexus::Status::Rejected, Some(nexus::ErrorCode::DuplicateConflict)), "{receipt:?}");
    let malformed = Value::List(vec![Value::map([("id", "odd".into()), ("cost", Value::Int(1)), ("effects", Value::List(vec![Value::map([("fact", "x".into())])]))])]);
    let receipt = submit(&mut rt, "job:malformed", &job("job:malformed", None, 5, malformed));
    assert_eq!((receipt.status, receipt.code), (nexus::Status::Rejected, Some(nexus::ErrorCode::InvalidSchema)), "{receipt:?}");
    assert_eq!(rt.provider_lifecycle("native:goap"), Some(oracle::protocol::ProviderLifecycle::Ready));
    let again = submit(&mut rt, "job:d:after", &job("job:d:after", Some(105), 5, as_data));
    assert_eq!(again.status, nexus::Status::Accepted, "{again:?}");
    assert_eq!(steps(&rt.advance_job("job:d:after", &WorkBudget::single("node_expansion", 100)).unwrap()), one("by_courier"));
}

/// OR-03, the correction: "Define how time and resource constraints enter the decision context" (GEN-06: the public
/// contract documented). `GoapProvider` declares the context schema `oracle:goap_planning_context@1`, published in
/// `schemas/goap_planning_context.md`; the README points to it. The document's example context is read from the
/// document itself (its JSON block), begun through `submit` and advanced, and plans as the document says: `by_courier`
/// at cost 4 (the cheaper cart misses the deadline); without the deadline `by_cart`; with 1 coin `PROVEN_INFEASIBLE`,
/// the resource spent only by an Add with `min: 0` (no `at_least` precondition), as the schema allows.
#[test]
fn the_published_planning_context_example_plans_as_documented() {
    let provider = GoapProvider::new("native:goap", vec![]).unwrap();
    assert_eq!(oracle::provider::DecisionProvider::descriptor(&provider).context_schemas, vec![GOAP_PLANNING_CONTEXT.to_string()]);
    assert_eq!(GOAP_PLANNING_CONTEXT, "oracle:goap_planning_context@1");
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/schemas/goap_planning_context.md")).unwrap();
    assert!(doc.contains(GOAP_PLANNING_CONTEXT));
    let readme = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).unwrap();
    assert!(readme.contains("schemas/goap_planning_context.md"), "the README points to the schema");
    let json = doc.split("```json").nth(1).and_then(|rest| rest.split("```").next()).expect("the document has an example");
    let example = DecisionContext::from_value(&nexus::json::parse(json).unwrap()).unwrap();
    for key in ["initial", "goal", "actions"] {
        assert!(example.payload.get(key).is_some(), "the example fills {key}");
    }

    let mut rt = DecisionRuntime::new(8);
    rt.register_provider(Box::new(provider)).unwrap();
    let run = |rt: &mut DecisionRuntime, ctx: DecisionContext| {
        assert_eq!(submit(rt, &ctx.job_id.clone(), &ctx).status, Status::Accepted);
        rt.advance_job(&ctx.job_id, &WorkBudget::single("node_expansion", 100)).unwrap()
    };
    let documented = run(&mut rt, example.clone());
    assert_eq!(documented.proposal.get("steps"), Some(&Value::List(vec!["by_courier".into()])));
    assert_eq!(documented.proposal.get("cost"), Some(&Value::Int(4)));

    let mut no_deadline = example.clone();
    no_deadline.job_id = "job:deliver:any-time".into();
    let goal = vec![Condition::Is("delivered".into(), true.into()).to_value()];
    no_deadline.payload = Value::map([("initial", example.payload.get("initial").unwrap().clone()), ("goal", Value::List(goal)), ("actions", example.payload.get("actions").unwrap().clone())]);
    assert_eq!(run(&mut rt, no_deadline).proposal.get("steps"), Some(&Value::List(vec!["by_cart".into()])));

    let mut poor = example.clone();
    poor.job_id = "job:deliver:poor".into();
    let mut initial = example.payload.get("initial").and_then(Value::as_map).unwrap().clone();
    initial.insert("coin".into(), Value::Int(1));
    poor.payload = Value::map([("initial", Value::Map(initial.into())), ("goal", example.payload.get("goal").unwrap().clone()), ("actions", example.payload.get("actions").unwrap().clone())]);
    let r = run(&mut rt, poor);
    assert_eq!((r.kind, r.reason_code.as_str()), (ResultKind::NoDecision, "PROVEN_INFEASIBLE"));
}
