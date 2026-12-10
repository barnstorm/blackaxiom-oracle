//! BA-CAR-001 OR-03.T1 through the run-time path: a GOAP job begun by `nexus::Provider::submit` and advanced by
//! `DecisionRuntime::advance_job` (spec 9, 16.1): a deadline in the decision context rejects the low-cost
//! alternative that misses it.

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
/// context"). Time enters the context as data: the payload's initial state holds the clock at the context's
/// logical tick, each alternative advances it by its duration (`Effect::Add`), and the deadline is a goal
/// condition (`AtMost(clock, deadline)`); a resource the same way (`AtLeast` before, `Add` of a negative amount).
/// Three ways to deliver from tick 100: by cart (cost 1, 10 ticks), by courier (cost 4, 3 ticks, 2 coin) and by
/// express (cost 9, 1 tick, 2 coin). Without a deadline the cart is chosen. With the deadline 105 the cart misses it
/// and the courier, the cheapest alternative that meets it, is chosen. With the deadline 105 and 1 coin only the
/// cart is affordable and it misses: no alternative is feasible, and the job says so (proven infeasible). With the
/// deadline 101 only express meets it. All through `submit` and `advance_job`.
#[test]
fn a_low_cost_alternative_that_misses_the_deadline_is_rejected_and_a_feasible_one_is_selected() {
    let route = |id: &str, cost: i64, ticks: i64, coin: i64| {
        let mut preconditions = vec![Condition::Is("delivered".into(), false.into())];
        let mut effects = vec![Effect::Set("delivered".into(), true.into()), Effect::Add { fact: "clock".into(), delta: ticks, min: None, max: None }];
        if coin > 0 {
            preconditions.push(Condition::AtLeast("coin".into(), coin));
            effects.push(Effect::Add { fact: "coin".into(), delta: -coin, min: Some(0), max: None });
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
        ctx.payload = Value::map([("initial", Value::Map(initial)), ("goal", Value::List(goal.iter().map(Condition::to_value).collect()))]);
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
