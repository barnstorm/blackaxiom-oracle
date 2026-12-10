//! BA-CAR-001 OR-02.T3 through the NEXUS provider contract only: `decision.begin` with triggers, `decision.advance` and
//! `decision.outcome` (ORACLE spec 18's consumer-to-provider messages) submitted through `nexus::Provider::submit`,
//! read back through `status`, `query_at` and `read_events`. Setting up is a host's own: create the runtime and
//! register its decision provider. Nothing else calls a `DecisionRuntime` method.

use nexus::{ErrorCode, EventFilter, Observer, Provider, Receipt, Status, Value};
use oracle::algorithms::{GoapAction, GoapProvider, GoapState};
use oracle::protocol::{messages, DecisionContext, DecisionResult, DecisionStage, ResultKind};
use oracle::provider::HostCallbackProvider;
use oracle::runtime::DecisionRuntime;

/// A host's navigation decision: it proposes `approach_market` and predicts `reached_market`; given a confirmed
/// outcome it adapts (`blocked` gives `take_detour`).
fn navigator() -> HostCallbackProvider {
    HostCallbackProvider::new("host:nav", &[DecisionStage::ActionSelection], |ctx, _| {
        let action = match ctx.payload.get("confirmed_outcome").and_then(Value::as_str) {
            Some("blocked") => "take_detour",
            Some(_) => "continue_route",
            None => "approach_market",
        };
        Ok(DecisionResult::completed(
            ctx,
            &format!("res:{}", ctx.job_id),
            ResultKind::ActionProposal,
            Value::map([("action", action.into()), ("predicted_outcome", "reached_market".into())]),
        ))
    })
    .unwrap()
}

fn intent(op: &str, action_type: &str, parameters: Value) -> nexus::Intent {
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

fn begin(rt: &mut DecisionRuntime, op: &str, job: &str, subject: &str, tick: i64, extra: Vec<(&'static str, Value)>) -> Receipt {
    let ctx = DecisionContext::new(job, subject, DecisionStage::ActionSelection, tick, 1);
    let mut params = vec![("provider_id", Value::from("host:nav")), ("context", ctx.to_value())];
    params.extend(extra);
    rt.submit(&intent(op, messages::BEGIN, Value::map(params))).unwrap()
}

fn budget() -> Value {
    Value::map([("candidate_evaluation", Value::Int(10))])
}

/// Steps the scheduler through the contract and returns the results the receipt carries.
fn advance(rt: &mut DecisionRuntime, op: &str, tick: i64) -> Vec<Value> {
    let r = rt.submit(&intent(op, messages::ADVANCE, Value::map([("tick", Value::Int(tick)), ("max_jobs", Value::Int(4)), ("budget", budget())]))).unwrap();
    assert_eq!(r.status, Status::Completed, "{r:?}");
    oracle(&r, "results").and_then(Value::as_list).map(<[Value]>::to_vec).expect("an advance receipt lists its results")
}

fn outcome(rt: &mut DecisionRuntime, op: &str, outcome_id: &str, job: &str, subject: &str, what: &str) -> Receipt {
    let params = Value::map([
        ("provider_id", "host:nav".into()),
        ("outcome_id", outcome_id.into()),
        ("job_id", job.into()),
        ("subject_id", subject.into()),
        ("outcome", what.into()),
    ]);
    rt.submit(&intent(op, messages::OUTCOME, params)).unwrap()
}

fn oracle<'a>(r: &'a Receipt, key: &str) -> Option<&'a Value> {
    r.details.get("oracle").and_then(|o| o.get(key))
}

fn action(result: &Value) -> Option<&str> {
    result.get("proposal").and_then(|p| p.get("action")).and_then(Value::as_str)
}

fn queue_depth(rt: &DecisionRuntime) -> i64 {
    let page = rt.query_at(None, &Value::Null, &Observer::unrestricted("host")).unwrap();
    page.items[0].get("queue_depth").and_then(Value::as_int).expect("the projection reports the queue depth")
}

fn journal(rt: &DecisionRuntime) -> Vec<(String, String)> {
    let page = rt.read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &Observer::unrestricted("host"), 100).unwrap();
    page.events
        .iter()
        .map(|e| (e.event_type.clone(), e.payload.get("job_id").and_then(Value::as_str).unwrap_or("").to_string()))
        .collect()
}

/// OR-02.T3: "An unexpected confirmed outcome causes reevaluation. The runtime does not treat a predicted outcome as
/// confirmed." (spec 11.2: "Use triggers, logical schedules, explicit requests, and dependency invalidation to
/// schedule jobs"; spec 10: "Record the decision result separately from the action outcome"; spec 18: `decision.outcome`
/// "Report authorized committed outcome", and "A repeated outcome notification shall not apply an adaptation twice").
/// All through the contract:
/// - `decision.begin` with an `unexpected_outcome` trigger queues the job (`status`: queued); `decision.advance` runs
///   it: it proposes `approach_market` and predicts `reached_market`. The prediction is not a confirmed outcome:
///   `status` says `outcome_confirmed` false and nothing is queued.
/// - `decision.outcome` `blocked` is applied (`applied` true), the job's outcome is confirmed, and a reevaluation is
///   queued; the same outcome id again applies nothing (`applied` false) and queues nothing more. The next advance
///   runs the reevaluation, a new job, and the choice changes to `take_detour`. The journal shows both jobs.
/// - For another subject, an outcome equal to the prediction is applied and confirmed and queues nothing, and the next
///   advance runs nothing.
#[test]
fn through_the_contract_an_unexpected_confirmed_outcome_causes_reevaluation_and_a_prediction_is_not_confirmed() {
    let mut rt = DecisionRuntime::new(21);
    rt.register_provider(Box::new(navigator())).unwrap();
    let trigger = || Value::List(vec![Value::map([("unexpected_outcome", "reached_market".into())])]);

    let r = begin(&mut rt, "op:begin:1", "job:nav:1", "agent.1", 1, vec![("triggers", trigger()), ("priority", Value::Int(10))]);
    assert_eq!(r.status, Status::Accepted, "{r:?}");
    assert_eq!(rt.status("op:begin:1").unwrap().status, Status::Queued);
    assert_eq!(queue_depth(&rt), 1);

    let ran = advance(&mut rt, "op:adv:1", 1);
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].get("job_id").and_then(Value::as_str), Some("job:nav:1"));
    assert_eq!(action(&ran[0]), Some("approach_market"));
    assert_eq!(ran[0].get("proposal").and_then(|p| p.get("predicted_outcome")), Some(&Value::from("reached_market")));
    let job = rt.status("op:begin:1").unwrap();
    assert_eq!(job.status, Status::Completed);
    assert_eq!(oracle(&job, "outcome_confirmed"), Some(&Value::Bool(false)), "a predicted outcome is not a confirmed one");
    assert_eq!(queue_depth(&rt), 0);

    let applied = outcome(&mut rt, "op:out:1", "out:1", "job:nav:1", "agent.1", "blocked");
    assert_eq!((applied.status, applied.code), (Status::Completed, None), "{applied:?}");
    assert_eq!(oracle(&applied, "applied"), Some(&Value::Bool(true)));
    assert_eq!(oracle(&rt.status("op:begin:1").unwrap(), "outcome_confirmed"), Some(&Value::Bool(true)));
    assert_eq!(queue_depth(&rt), 1, "the unexpected outcome queues a reevaluation");

    let duplicate = outcome(&mut rt, "op:out:2", "out:1", "job:nav:1", "agent.1", "blocked");
    assert_eq!(duplicate.status, Status::Completed);
    assert_eq!(oracle(&duplicate, "applied"), Some(&Value::Bool(false)), "a repeated outcome applies nothing");
    assert_eq!(queue_depth(&rt), 1, "and queues nothing more");

    let reevaluated = advance(&mut rt, "op:adv:2", 2);
    assert_eq!(reevaluated.len(), 1);
    let new_job = reevaluated[0].get("job_id").and_then(Value::as_str).unwrap().to_string();
    assert_ne!(new_job, "job:nav:1", "the reevaluation is a new job");
    assert_eq!(action(&reevaluated[0]), Some("take_detour"), "the choice changes");
    assert_eq!(journal(&rt), [("decision.completed".to_string(), "job:nav:1".to_string()), ("decision.completed".to_string(), new_job)]);

    // An expected outcome: applied and confirmed, no reevaluation.
    begin(&mut rt, "op:begin:2", "job:nav:2", "agent.2", 3, vec![("triggers", trigger())]);
    assert_eq!(advance(&mut rt, "op:adv:3", 3).len(), 1);
    let expected = outcome(&mut rt, "op:out:3", "out:2", "job:nav:2", "agent.2", "reached_market");
    assert_eq!(oracle(&expected, "applied"), Some(&Value::Bool(true)));
    assert_eq!(oracle(&rt.status("op:begin:2").unwrap(), "outcome_confirmed"), Some(&Value::Bool(true)));
    assert_eq!(queue_depth(&rt), 0, "an expected outcome queues no reevaluation");
    assert!(advance(&mut rt, "op:adv:4", 4).is_empty());
}

/// The rest of the three messages through the contract (spec 18; spec 11.2: the four kinds of trigger
/// `DecisionRuntime` schedules by; NEXUS 20 codes):
/// - Each kind of trigger is accepted as data: an `interval` job runs and queues its next occurrence; a `deadline`
///   job not started by its deadline reads `expired`; an `event` job waits for its due tick; an `unexpected_outcome`
///   job is shown above. A malformed trigger list is refused `INVALID_SCHEMA`: an unknown kind, a value of the wrong
///   type, an interval below 1, a list that is not a list.
/// - `decision.begin` without triggers, priority or due tick begins the job at once, and `decision.advance` with a
///   `job_id` advances that job: its receipt lists the result and `status` reads the job `completed`.
/// - `decision.outcome` to a provider that is not registered is refused `UNKNOWN_REFERENCE` and records nothing; its
///   retry, correctly addressed, is applied.
#[test]
fn every_trigger_kind_and_both_kinds_of_advance_through_the_contract_and_malformed_ones_are_refused() {
    let mut rt = DecisionRuntime::new(22);
    rt.register_provider(Box::new(navigator())).unwrap();
    let one = |kind: &'static str, v: Value| Value::List(vec![Value::map([(kind, v)])]);

    // Interval: runs at its due tick and queues the next occurrence.
    let r = begin(&mut rt, "op:int", "job:int", "agent.int", 10, vec![("triggers", one("interval", Value::Int(5))), ("due_tick", Value::Int(10))]);
    assert_eq!(r.status, Status::Accepted, "{r:?}");
    assert!(advance(&mut rt, "op:adv:9", 9).is_empty(), "not due before tick 10");
    assert_eq!(advance(&mut rt, "op:adv:10", 10).len(), 1);
    assert_eq!(queue_depth(&rt), 1, "the next occurrence is queued");
    assert!(advance(&mut rt, "op:adv:14", 14).is_empty());
    assert_eq!(advance(&mut rt, "op:adv:15", 15).len(), 1);

    // Deadline: not started by tick 16, it expires.
    begin(&mut rt, "op:dl", "job:dl", "agent.dl", 15, vec![("triggers", one("deadline", Value::Int(16))), ("due_tick", Value::Int(18))]);
    assert_eq!(rt.status("op:dl").unwrap().status, Status::Queued);
    let ran = advance(&mut rt, "op:adv:18", 18);
    assert!(ran.iter().all(|r| r.get("job_id").and_then(Value::as_str) != Some("job:dl")));
    let dl = rt.status("op:dl").unwrap();
    assert_eq!(dl.status, Status::Expired, "{dl:?}");
    assert_eq!(oracle(&dl, "reason_code"), Some(&Value::from("DEADLINE_EXPIRED")));

    // Event: accepted; it waits for its due tick.
    let r = begin(&mut rt, "op:ev", "job:ev", "agent.ev", 18, vec![("triggers", one("event", "alarm.raised".into())), ("due_tick", Value::Int(30))]);
    assert_eq!(r.status, Status::Accepted, "{r:?}");
    assert_eq!(rt.status("op:ev").unwrap().status, Status::Queued);

    // Malformed trigger lists.
    for (op, triggers) in [
        ("op:bad:kind", one("sometimes", Value::Int(1))),
        ("op:bad:type", one("interval", "five".into())),
        ("op:bad:zero", one("interval", Value::Int(0))),
        ("op:bad:two", Value::List(vec![Value::map([("interval", Value::Int(2)), ("deadline", Value::Int(3))])])),
        ("op:bad:list", Value::map([("interval", Value::Int(5))])),
    ] {
        let r = begin(&mut rt, op, &format!("job:{op}"), "agent.bad", 20, vec![("triggers", triggers)]);
        assert_eq!((r.status, r.code), (Status::Rejected, Some(ErrorCode::InvalidSchema)), "{op}: {r:?}");
    }

    // Begun at once and advanced by job id.
    let r = begin(&mut rt, "op:now", "job:now", "agent.now", 20, vec![]);
    assert_eq!(r.status, Status::Accepted);
    assert_eq!(rt.status("op:now").unwrap().status, Status::Running);
    let adv = rt
        .submit(&intent("op:adv:now", messages::ADVANCE, Value::map([("job_id", "job:now".into()), ("budget", budget())])))
        .unwrap();
    assert_eq!(adv.status, Status::Completed, "{adv:?}");
    let results = oracle(&adv, "results").and_then(Value::as_list).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(action(&results[0]), Some("approach_market"));
    assert_eq!(rt.status("op:now").unwrap().status, Status::Completed);
    let missing = rt.submit(&intent("op:adv:missing", messages::ADVANCE, Value::map([("job_id", "job:none".into()), ("budget", budget())]))).unwrap();
    assert_eq!((missing.status, missing.code), (Status::Rejected, Some(ErrorCode::UnknownReference)));

    // An outcome to an unknown provider records nothing; the retry is applied.
    let params = |provider: &str| {
        Value::map([("provider_id", provider.into()), ("outcome_id", "out:now".into()), ("job_id", "job:now".into()), ("outcome", "reached_market".into())])
    };
    let refused = rt.submit(&intent("op:out:wrong", messages::OUTCOME, params("host:missing"))).unwrap();
    assert_eq!((refused.status, refused.code), (Status::Rejected, Some(ErrorCode::UnknownReference)));
    assert_eq!(oracle(&rt.status("op:now").unwrap(), "outcome_confirmed"), Some(&Value::Bool(false)));
    let retried = rt.submit(&intent("op:out:right", messages::OUTCOME, params("host:nav"))).unwrap();
    assert_eq!(oracle(&retried, "applied"), Some(&Value::Bool(true)));
    assert_eq!(oracle(&rt.status("op:now").unwrap(), "outcome_confirmed"), Some(&Value::Bool(true)));
}

/// The decision journal names what happened to each job by the job status it reached (spec 10's status values:
/// `completed`, `partial`, `budget_exhausted`, `cancelled`, `expired`, `failed`), not `decision.completed` for all:
/// a GOAP job advanced one expansion at a time through the contract journals `decision.partial` for each slice
/// that ended without a plan and `decision.completed` once, and each event carries the status and the reason code.
/// The journal can be filtered by event type.
#[test]
fn the_decision_journal_labels_a_partial_slice_partial_and_a_completed_job_completed() {
    let fire = vec![
        GoapAction::exact("get_axe", 1, GoapState::new(), GoapState::from([("has_axe".into(), true.into())])),
        GoapAction::exact("chop_wood", 2, GoapState::from([("has_axe".into(), true.into())]), GoapState::from([("has_wood".into(), true.into())])),
        GoapAction::exact("build_fire", 1, GoapState::from([("has_wood".into(), true.into())]), GoapState::from([("warm".into(), true.into())])),
    ];
    let mut rt = DecisionRuntime::new(23);
    rt.register_provider(Box::new(GoapProvider::new("native:goap", fire).unwrap())).unwrap();
    let mut ctx = DecisionContext::new("job:fire", "agent:1", DecisionStage::Planning, 1, 1);
    ctx.payload = Value::map([
        ("initial", Value::Map(GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]))),
        ("goal", Value::Map(GoapState::from([("warm".into(), true.into())]))),
    ]);
    let r = rt.submit(&intent("op:fire", messages::BEGIN, Value::map([("provider_id", "native:goap".into()), ("context", ctx.to_value())]))).unwrap();
    assert_eq!(r.status, Status::Accepted);
    let mut slices = 0;
    loop {
        let adv = rt
            .submit(&intent(&format!("op:fire:{slices}"), messages::ADVANCE, Value::map([("job_id", "job:fire".into()), ("budget", Value::map([("node_expansion", Value::Int(1))]))])))
            .unwrap();
        slices += 1;
        if rt.status("op:fire").unwrap().status == Status::Completed {
            break;
        }
        assert_eq!(oracle(&adv, "results").and_then(Value::as_list).unwrap()[0].get("status"), Some(&Value::from("partial")));
        assert!(slices < 50);
    }
    let page = rt.read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &Observer::unrestricted("host"), 100).unwrap();
    let types: Vec<&str> = page.events.iter().map(|e| e.event_type.as_str()).collect();
    assert!(slices >= 3, "{slices}");
    let mut expected = vec!["decision.partial"; slices - 1];
    expected.push("decision.completed");
    assert_eq!(types, expected);
    assert_eq!(page.events[0].payload.get("status"), Some(&Value::from("partial")));
    assert_eq!(page.events[0].payload.get("reason_code"), Some(&Value::from("SLICE_COMPLETE")));
    assert_eq!(page.events.last().unwrap().payload.get("reason_code"), Some(&Value::from("PLAN_FOUND")));
    let only_completed = EventFilter { event_type: Some("decision.completed".into()), ..EventFilter::any() };
    let page = rt.read_events(nexus::journal::DECISION, 0, None, &only_completed, &Observer::unrestricted("host"), 100).unwrap();
    assert_eq!(page.events.len(), 1);
}
