//! BA-CAR-001 OR-02.T3 through the NEXUS provider contract only: `decision.begin` with triggers, `decision.advance` and
//! `decision.outcome` (ORACLE spec 18's consumer-to-provider messages) submitted through `nexus::Provider::submit`,
//! read back through `status`, `query_at` and `read_events`. Setting up is a host's own: create the runtime and
//! register its decision provider. Nothing else calls a `DecisionRuntime` method.

#![cfg(feature = "algorithms")]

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
        ("initial", Value::Map(GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]).into())),
        ("goal", Value::Map(GoapState::from([("warm".into(), true.into())]).into())),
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

/// The checkpoint, taken and restored by the host through the contract's `Checkpoint` (NEXUS §6: `checkpoint.export`,
/// `checkpoint.restore`), carries what reevaluation needs (OR-02.T3: "An unexpected confirmed outcome causes
/// reevaluation. The runtime does not treat a predicted outcome as confirmed"; GEN-05: restoration causes no lost or
/// duplicate state change; spec 19: a checkpoint "shall contain ... job status, ... consumed budgets, ... accepted result
/// IDs, outstanding requests, outcome cursor"; D-26: "Restore retains required jobs, budgets, provider state, and
/// outcome cursors"). Each restore is into a fresh runtime with the host's provider registered, then everything is
/// through `submit`, `status`, `query_at` and `read_events`:
/// 1. Checkpointed after the job ran: the job keeps its `unexpected_outcome` trigger, so `blocked` delivered after the
///    restore queues a reevaluation (depth 1) and the next advance chooses `take_detour`; the prediction still reads
///    unconfirmed until then, and the begin operation's receipt is still answered.
/// 2. Checkpointed after the outcome: it reads confirmed, the queued reevaluation is there (depth 1), the same outcome
///    id again applies nothing and queues nothing, the journal is the one written before, and the next advance runs the
///    reevaluation with the id the uninterrupted runtime gives it and chooses `take_detour`.
/// 3. A second unexpected outcome after that restore creates a job whose id is not already in the job table: the
///    advance that runs it completes (the old numbering restarting at 1 made it collide and be refused).
/// 4. The work a job has used survives too: under a budget of 7, a job that used 3 before the checkpoint is given 4
///    left after the restore, not 7.
#[test]
fn the_reevaluation_machinery_survives_a_checkpoint_and_restore() {
    use nexus::contract::Checkpoint;
    let trigger = || Value::List(vec![Value::map([("unexpected_outcome", "reached_market".into())])]);
    let fresh = || {
        let mut rt = DecisionRuntime::new(31);
        rt.register_provider(Box::new(navigator())).unwrap();
        rt
    };
    let mut rt = fresh();
    begin(&mut rt, "op:begin:1", "job:nav:1", "agent.1", 1, vec![("triggers", trigger()), ("priority", Value::Int(10))]);
    assert_eq!(action(&advance(&mut rt, "op:adv:1", 1)[0]), Some("approach_market"));

    // 1. After the job ran.
    let ran = Checkpoint::export_checkpoint(&rt).unwrap();
    let mut restored = fresh();
    Checkpoint::restore_checkpoint(&mut restored, &ran).unwrap();
    assert_eq!(Checkpoint::state_hash(&restored), Checkpoint::state_hash(&rt));
    let job = restored.status("op:begin:1").unwrap();
    assert_eq!((job.status, oracle(&job, "outcome_confirmed")), (Status::Completed, Some(&Value::Bool(false))), "the prediction is not confirmed");
    assert_eq!(queue_depth(&restored), 0);
    let applied = outcome(&mut restored, "op:out:1", "out:1", "job:nav:1", "agent.1", "blocked");
    assert_eq!(oracle(&applied, "applied"), Some(&Value::Bool(true)));
    assert_eq!(queue_depth(&restored), 1, "the restored job's trigger queues the reevaluation");
    let re = advance(&mut restored, "op:adv:2", 2);
    assert_eq!(re.len(), 1);
    assert_eq!(action(&re[0]), Some("take_detour"));

    // 2. After the outcome, on the uninterrupted runtime too.
    outcome(&mut rt, "op:out:1", "out:1", "job:nav:1", "agent.1", "blocked");
    assert_eq!(queue_depth(&rt), 1);
    let confirmed = Checkpoint::export_checkpoint(&rt).unwrap();
    let mut twin = rt.clone();
    let mut restored = fresh();
    Checkpoint::restore_checkpoint(&mut restored, &confirmed).unwrap();
    assert_eq!(oracle(&restored.status("op:begin:1").unwrap(), "outcome_confirmed"), Some(&Value::Bool(true)));
    assert_eq!(queue_depth(&restored), 1, "the queued reevaluation is kept");
    assert_eq!(journal(&restored), journal(&rt), "the journal is kept");
    let again = outcome(&mut restored, "op:out:again", "out:1", "job:nav:1", "agent.1", "blocked");
    assert_eq!(oracle(&again, "applied"), Some(&Value::Bool(false)), "a repeated outcome id applies nothing after the restore");
    assert_eq!(queue_depth(&restored), 1);
    let re = advance(&mut restored, "op:adv:2", 2);
    let expected = advance(&mut twin, "op:adv:2", 2);
    assert_eq!(re, expected, "the restored runtime runs the reevaluation as the uninterrupted one does");
    assert_eq!(action(&re[0]), Some("take_detour"));
    let first_reeval = re[0].get("job_id").and_then(Value::as_str).unwrap().to_string();

    // 3. A second unexpected outcome after the restore.
    outcome(&mut restored, "op:out:2", "out:2", "job:nav:1", "agent.1", "blocked");
    assert_eq!(queue_depth(&restored), 1);
    let r = restored
        .submit(&intent("op:adv:3", messages::ADVANCE, Value::map([("tick", Value::Int(3)), ("max_jobs", Value::Int(4)), ("budget", budget())])))
        .unwrap();
    assert_eq!((r.status, r.code), (Status::Completed, None), "the second reevaluation's id collides with a restored job: {r:?}");
    let second = oracle(&r, "results").and_then(Value::as_list).unwrap()[0].get("job_id").and_then(Value::as_str).unwrap().to_string();
    assert!(second != first_reeval && second != "job:nav:1", "{second}");

    // 4. Work used.
    let metered = HostCallbackProvider::new("host:metered", &[DecisionStage::Evaluation], |ctx, slice| {
        let total = slice.limit_for("candidate_evaluation").min(slice.remaining_for("candidate_evaluation").unwrap_or(u64::MAX));
        let mut r = DecisionResult::completed(ctx, &format!("res:{}", ctx.job_id), ResultKind::Evaluation, Value::Int(slice.remaining_for("candidate_evaluation").map_or(-1, |n| n as i64)));
        r.status = oracle::protocol::JobStatus::Partial;
        r.work_used = std::collections::BTreeMap::from([("candidate_evaluation".to_string(), 7 - slice.remaining_for("candidate_evaluation").unwrap_or(7) + total)]);
        Ok(r)
    })
    .unwrap();
    let with_meter = || {
        let mut rt = fresh();
        rt.register_provider(Box::new(metered.clone())).unwrap();
        rt
    };
    let mut rt = with_meter();
    let mut ctx = DecisionContext::new("job:meter", "agent.9", DecisionStage::Evaluation, 1, 1);
    ctx.budget = oracle::protocol::WorkBudget::single("candidate_evaluation", 7);
    rt.submit(&intent("op:meter", messages::BEGIN, Value::map([("provider_id", "host:metered".into()), ("context", ctx.to_value())]))).unwrap();
    let step = |rt: &mut DecisionRuntime, op: &str| {
        let r = rt.submit(&intent(op, messages::ADVANCE, Value::map([("job_id", "job:meter".into()), ("budget", Value::map([("candidate_evaluation", Value::Int(3))]))]))).unwrap();
        oracle(&r, "results").and_then(Value::as_list).unwrap_or_else(|| panic!("{r:?}"))[0].get("proposal").cloned()
    };
    assert_eq!(step(&mut rt, "op:meter:1"), Some(Value::Int(7)));
    let mut restored = with_meter();
    Checkpoint::restore_checkpoint(&mut restored, &Checkpoint::export_checkpoint(&rt).unwrap()).unwrap();
    assert_eq!(step(&mut restored, "op:meter:2"), Some(Value::Int(4)), "the job budget left after the restore");
}

/// A navigator registered under `id` that signs its proposal (`decided_by`), so a result shows which provider made it.
fn signed_navigator(id: &'static str) -> HostCallbackProvider {
    HostCallbackProvider::new(id, &[DecisionStage::ActionSelection], move |ctx, _| {
        let action = match ctx.payload.get("confirmed_outcome").and_then(Value::as_str) {
            Some("blocked") => "take_detour",
            Some(_) => "continue_route",
            None => "approach_market",
        };
        Ok(DecisionResult::completed(
            ctx,
            &format!("res:{}", ctx.job_id),
            ResultKind::ActionProposal,
            Value::map([("action", action.into()), ("predicted_outcome", "reached_market".into()), ("decided_by", id.into())]),
        ))
    })
    .unwrap()
}

/// OR-02.T3 with lease fencing (spec 6.2: "Revoke the old decision lease. Increment the decision epoch. ... Grant a new
/// lease and resume scheduling"; "Reject a result with a revoked epoch"; spec 11.2: "Cancel obsolete jobs when the
/// decision epoch changes"; D-17: "Result from an old decision epoch is rejected"; GEN-05). Provider A (`host:old`)
/// holds the decision lease for `agent.1`'s `action_selection` at epoch 1 and decides through the contract, predicting
/// `reached_market`. The lease is transferred to provider B (`host:new`) at epoch 2. Then a `blocked` outcome is
/// confirmed for A's job:
/// - the outcome is applied and confirmed, and the reevaluation it causes is B's: it runs on `host:new` at epoch 2,
///   adapts to the outcome (`take_detour`), and nothing runs on A: no result signed by A, no journal entry of A's at
///   epoch 2, and every result accepted after the transfer is B's;
/// - A cannot decide for the subject under the new epoch either: a job begun for A at epoch 2 is refused
///   `NOT_AUTHORISED`, as is one at the revoked epoch 1;
/// - when the scope's lease is revoked with no holder (A's lease transferred to B, B's job cancelled and B's lease
///   then transferred back to A), the fencing follows the lease: an outcome for B's old job is reevaluated by A,
///   the current holder, at epoch 3.
#[test]
fn after_a_lease_transfer_an_unexpected_outcome_is_reevaluated_by_the_new_holder_and_never_by_the_revoked_one() {
    let mut rt = DecisionRuntime::new(41);
    rt.register_provider(Box::new(signed_navigator("host:old"))).unwrap();
    rt.register_provider(Box::new(signed_navigator("host:new"))).unwrap();
    assert_eq!(rt.grant_lease("agent.1", "action_selection", "host:old").unwrap().epoch, 1);
    let trigger = Value::List(vec![Value::map([("unexpected_outcome", "reached_market".into())])]);
    let begin_for = |rt: &mut DecisionRuntime, op: &str, job: &str, provider: &str, epoch: u64, extra: Vec<(&'static str, Value)>| {
        let ctx = DecisionContext::new(job, "agent.1", DecisionStage::ActionSelection, 1, epoch);
        let mut params = vec![("provider_id", Value::from(provider)), ("context", ctx.to_value())];
        params.extend(extra);
        rt.submit(&intent(op, messages::BEGIN, Value::map(params))).unwrap()
    };
    let outcome_to = |rt: &mut DecisionRuntime, op: &str, provider: &str, outcome_id: &str, job: &str| {
        let params = Value::map([
            ("provider_id", provider.into()),
            ("outcome_id", outcome_id.into()),
            ("job_id", job.into()),
            ("subject_id", "agent.1".into()),
            ("outcome", "blocked".into()),
        ]);
        rt.submit(&intent(op, messages::OUTCOME, params)).unwrap()
    };
    let signed = |r: &Value| r.get("proposal").and_then(|p| p.get("decided_by")).and_then(Value::as_str).map(str::to_string);
    let epoch_of = |r: &Value| r.get("decision_epoch").and_then(Value::as_int);

    let r = begin_for(&mut rt, "op:begin:a", "job:a", "host:old", 1, vec![("triggers", trigger.clone())]);
    assert_eq!(r.status, Status::Accepted, "{r:?}");
    let ran = advance(&mut rt, "op:adv:1", 1);
    assert_eq!((signed(&ran[0]).as_deref(), action(&ran[0])), (Some("host:old"), Some("approach_market")));

    assert_eq!(rt.transfer_lease("agent.1", "action_selection", "host:new").unwrap().epoch, 2);
    let traces_before = rt.traces().len();

    let applied = outcome_to(&mut rt, "op:out:1", "host:old", "out:1", "job:a");
    assert_eq!((applied.status, oracle(&applied, "applied")), (Status::Completed, Some(&Value::Bool(true))), "{applied:?}");
    assert_eq!(oracle(&rt.status("op:begin:a").unwrap(), "outcome_confirmed"), Some(&Value::Bool(true)));
    assert_eq!(queue_depth(&rt), 1, "the unexpected outcome still causes a reevaluation");

    let re = advance(&mut rt, "op:adv:2", 2);
    assert_eq!(re.len(), 1, "{re:?}");
    assert_eq!(signed(&re[0]).as_deref(), Some("host:new"), "the reevaluation is the new holder's, not the revoked provider's");
    assert_eq!(epoch_of(&re[0]), Some(2));
    assert_eq!(action(&re[0]), Some("take_detour"), "it adapts to the confirmed outcome");
    let after: Vec<_> = rt.traces()[traces_before..].to_vec();
    assert!(!after.is_empty());
    assert!(after.iter().all(|t| t.provider_id == "host:new"), "nothing runs on the revoked provider after the transfer: {after:?}");

    // The revoked provider cannot decide for the subject, at the new epoch or the old one.
    for (op, job, epoch) in [("op:begin:x", "job:x", 2), ("op:begin:y", "job:y", 1)] {
        let refused = begin_for(&mut rt, op, job, "host:old", epoch, vec![]);
        assert_eq!((refused.status, refused.code), (Status::Rejected, Some(ErrorCode::NotAuthorised)), "{refused:?}");
    }
    let refused = begin_for(&mut rt, "op:begin:z", "job:z", "host:old", 2, vec![("triggers", trigger.clone())]);
    assert_eq!((refused.status, refused.code), (Status::Rejected, Some(ErrorCode::NotAuthorised)), "a scheduled job too: {refused:?}");
    assert_eq!(queue_depth(&rt), 0);

    // B decides, then the lease goes back to A at epoch 3: an outcome of B's job is reevaluated by A.
    begin_for(&mut rt, "op:begin:b", "job:b", "host:new", 2, vec![("triggers", trigger.clone())]);
    let ran = advance(&mut rt, "op:adv:3", 3);
    assert_eq!(signed(&ran[0]).as_deref(), Some("host:new"));
    assert_eq!(rt.transfer_lease("agent.1", "action_selection", "host:old").unwrap().epoch, 3);
    outcome_to(&mut rt, "op:out:2", "host:new", "out:2", "job:b");
    let re = advance(&mut rt, "op:adv:4", 4);
    assert_eq!(re.len(), 1, "{re:?}");
    assert_eq!((signed(&re[0]).as_deref(), epoch_of(&re[0])), (Some("host:old"), Some(3)));
    assert!(re.iter().all(|r| signed(r).as_deref() != Some("host:new")));
}

/// The lease of a scope revoked with no holder (spec 6.2, step 1: "Suspend new jobs in the affected scope"): a
/// checkpoint taken between the revocation and a new grant holds the lease inactive; restored, a confirmed unexpected
/// outcome for the subject is applied and confirmed but queues no reevaluation, and the journal records the
/// reevaluation as cancelled, `REVOKED_EPOCH`. A later grant at the next epoch resumes scheduling for the new holder.
#[test]
fn with_the_lease_revoked_and_no_holder_an_unexpected_outcome_queues_no_reevaluation() {
    use nexus::contract::Checkpoint;
    let fresh = || {
        let mut rt = DecisionRuntime::new(43);
        rt.register_provider(Box::new(signed_navigator("host:old"))).unwrap();
        rt.register_provider(Box::new(signed_navigator("host:new"))).unwrap();
        rt
    };
    let mut rt = fresh();
    rt.grant_lease("agent.1", "action_selection", "host:old").unwrap();
    let ctx = DecisionContext::new("job:a", "agent.1", DecisionStage::ActionSelection, 1, 1);
    let trigger = Value::List(vec![Value::map([("unexpected_outcome", "reached_market".into())])]);
    let params = Value::map([("provider_id", "host:old".into()), ("context", ctx.to_value()), ("triggers", trigger)]);
    rt.submit(&intent("op:begin:a", messages::BEGIN, params)).unwrap();
    assert_eq!(advance(&mut rt, "op:adv:1", 1).len(), 1);

    // The checkpoint as it stands between "Revoke the old decision lease" and "Grant a new lease".
    let cp = Checkpoint::export_checkpoint(&rt).unwrap();
    let mut body = cp.get("body").unwrap().clone();
    let Value::Map(m) = &mut body else { panic!() };
    let Some(Value::List(leases)) = m.get_mut("leases") else { panic!() };
    let Value::Map(lease) = &mut leases[0] else { panic!() };
    lease.insert("active".into(), Value::Bool(false));
    let revoked = Value::map([("checksum", nexus::json::hash(&body).as_str().into()), ("body", body)]);
    let mut restored = fresh();
    Checkpoint::restore_checkpoint(&mut restored, &revoked).unwrap();

    let params = Value::map([
        ("provider_id", "host:old".into()),
        ("outcome_id", "out:1".into()),
        ("job_id", "job:a".into()),
        ("subject_id", "agent.1".into()),
        ("outcome", "blocked".into()),
    ]);
    let applied = restored.submit(&intent("op:out:1", messages::OUTCOME, params)).unwrap();
    assert_eq!(oracle(&applied, "applied"), Some(&Value::Bool(true)));
    assert_eq!(oracle(&restored.status("op:begin:a").unwrap(), "outcome_confirmed"), Some(&Value::Bool(true)));
    assert_eq!(queue_depth(&restored), 0, "nobody holds the scope, so no reevaluation is queued");
    let last = restored.traces().last().unwrap();
    assert_eq!((last.status, last.reason_code.as_str()), (oracle::protocol::JobStatus::Cancelled, "REVOKED_EPOCH"));
    assert!(advance(&mut restored, "op:adv:2", 2).is_empty(), "nothing runs");

    assert_eq!(restored.grant_lease("agent.1", "action_selection", "host:new").unwrap().epoch, 2);
    let ctx = DecisionContext::new("job:b", "agent.1", DecisionStage::ActionSelection, 3, 2);
    let r = restored.submit(&intent("op:begin:b", messages::BEGIN, Value::map([("provider_id", "host:new".into()), ("context", ctx.to_value())]))).unwrap();
    assert_eq!(r.status, Status::Accepted, "{r:?}");
}

/// A decision lease is "permission to supply decisions for a subject and scope" (spec 6.2), so its transfer touches
/// that scope alone: "Suspend new jobs in the affected scope", and "Cancel obsolete jobs when the decision epoch
/// changes" (spec 11.2) cancels the jobs of the scope whose epoch changed, journaled, and no other (OR-02.T3; GEN-05:
/// no unauthorized state change). `agent.1` holds two leases: `planning`, held by `native:goap`, with a GOAP job that
/// carries an `unexpected_outcome` trigger and has run one expansion (`partial`); and `action_selection`, held by
/// `host:old`, with one job running and one queued. `action_selection` is transferred to `host:new`. Then, all
/// through the contract:
/// - the planning job is not cancelled: its receipt still reads running, and advanced one expansion at a time it
///   reaches `PLAN_FOUND` with every slice's result equal to its twin's, a runtime with no second scope and no
///   transfer;
/// - both of `host:old`'s `action_selection` jobs are cancelled and journaled `decision.cancelled` with
///   `REVOKED_EPOCH`, and the running one can no longer be advanced; the planning job has no such entry;
/// - an unexpected outcome for the planning job is reevaluated by the planning lease's holder, `native:goap`, at the
///   planning epoch 1; and a second `action_selection` transfer while that reevaluation is partial leaves it alone
///   too: it completes with `PLAN_FOUND` and nothing of it is cancelled.
#[test]
fn a_lease_transfer_in_one_scope_cancels_and_journals_that_scopes_jobs_and_leaves_the_subjects_other_scopes_alone() {
    let fire = vec![
        GoapAction::exact("get_axe", 1, GoapState::new(), GoapState::from([("has_axe".into(), true.into())])),
        GoapAction::exact("chop_wood", 2, GoapState::from([("has_axe".into(), true.into())]), GoapState::from([("has_wood".into(), true.into())])),
        GoapAction::exact("build_fire", 1, GoapState::from([("has_wood".into(), true.into())]), GoapState::from([("warm".into(), true.into())])),
    ];
    let fresh = || {
        let mut rt = DecisionRuntime::new(47);
        rt.register_provider(Box::new(GoapProvider::new("native:goap", fire.clone()).unwrap())).unwrap();
        rt.register_provider(Box::new(signed_navigator("host:old"))).unwrap();
        rt.register_provider(Box::new(signed_navigator("host:new"))).unwrap();
        assert_eq!(rt.grant_lease("agent.1", "planning", "native:goap").unwrap().epoch, 1);
        rt
    };
    let one_expansion = || Value::map([("node_expansion", Value::Int(1))]);
    let step = |rt: &mut DecisionRuntime, op: &str, tick: i64| -> Vec<Value> {
        let params = Value::map([("tick", Value::Int(tick)), ("max_jobs", Value::Int(4)), ("budget", one_expansion())]);
        let r = rt.submit(&intent(op, messages::ADVANCE, params)).unwrap();
        assert_eq!(r.status, Status::Completed, "{r:?}");
        oracle(&r, "results").and_then(Value::as_list).map(<[Value]>::to_vec).unwrap()
    };
    let advance_job = |rt: &mut DecisionRuntime, op: &str, job: &str| -> Receipt {
        rt.submit(&intent(op, messages::ADVANCE, Value::map([("job_id", job.into()), ("budget", one_expansion())]))).unwrap()
    };
    let first_result = |r: &Receipt| oracle(r, "results").and_then(Value::as_list).and_then(|l| l.first()).cloned().unwrap_or_else(|| panic!("{r:?}"));
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let cancelled = |rt: &DecisionRuntime| -> Vec<(String, String)> {
        let filter = EventFilter { event_type: Some("decision.cancelled".into()), ..EventFilter::any() };
        let page = rt.read_events(nexus::journal::DECISION, 0, None, &filter, &Observer::unrestricted("host"), 100).unwrap();
        page.events.iter().map(|e| (str_of(&e.payload, "job_id").unwrap_or_default(), str_of(&e.payload, "reason_code").unwrap_or_default())).collect()
    };

    let mut plan_ctx = DecisionContext::new("job:plan", "agent.1", DecisionStage::Planning, 1, 1);
    plan_ctx.payload = Value::map([
        ("initial", Value::Map(GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]).into())),
        ("goal", Value::Map(GoapState::from([("warm".into(), true.into())]).into())),
    ]);
    let trigger = Value::List(vec![Value::map([("unexpected_outcome", "warm".into())])]);
    let plan_begin = Value::map([("provider_id", "native:goap".into()), ("context", plan_ctx.to_value()), ("triggers", trigger)]);

    let mut rt = fresh();
    let mut twin = fresh();
    assert_eq!(rt.grant_lease("agent.1", "action_selection", "host:old").unwrap().epoch, 1);
    for r in [&mut rt, &mut twin] {
        assert_eq!(r.submit(&intent("op:plan", messages::BEGIN, plan_begin.clone())).unwrap().status, Status::Accepted);
        let ran = step(r, "op:step:1", 1);
        assert_eq!((ran.len(), str_of(&ran[0], "status").as_deref()), (1, Some("partial")), "{ran:?}");
    }

    // host:old's action_selection jobs: one begun at once (running), one scheduled for later (queued).
    let act = |job: &str| DecisionContext::new(job, "agent.1", DecisionStage::ActionSelection, 1, 1).to_value();
    let running = rt.submit(&intent("op:act", messages::BEGIN, Value::map([("provider_id", "host:old".into()), ("context", act("job:act"))]))).unwrap();
    assert_eq!(running.status, Status::Accepted, "{running:?}");
    assert_eq!(rt.status("op:act").unwrap().status, Status::Running);
    let queued = Value::map([("provider_id", "host:old".into()), ("context", act("job:act:later")), ("due_tick", Value::Int(9))]);
    assert_eq!(rt.submit(&intent("op:act:later", messages::BEGIN, queued)).unwrap().status, Status::Accepted);
    assert_eq!(rt.status("op:act:later").unwrap().status, Status::Queued);

    assert_eq!(rt.transfer_lease("agent.1", "action_selection", "host:new").unwrap().epoch, 2);

    // The transferred scope's jobs are cancelled, and journaled.
    assert_eq!(rt.status("op:act").unwrap().status, Status::Cancelled);
    assert_eq!(rt.status("op:act:later").unwrap().status, Status::Cancelled);
    let mut journaled = cancelled(&rt);
    journaled.sort();
    assert_eq!(
        journaled,
        vec![("job:act".to_string(), "REVOKED_EPOCH".to_string()), ("job:act:later".to_string(), "REVOKED_EPOCH".to_string())],
        "each cancelled job of the transferred scope is journaled, and nothing else"
    );
    let refused = advance_job(&mut rt, "op:act:adv", "job:act");
    assert_eq!((refused.status, refused.code), (Status::Rejected, Some(ErrorCode::InvalidTransition)), "{refused:?}");

    // The planning job is untouched: it runs on to its twin's plan, slice by slice.
    assert_eq!(rt.status("op:plan").unwrap().status, Status::Running, "the planning job is not cancelled");
    let mut slices = 0;
    loop {
        slices += 1;
        let op = format!("op:plan:{slices}");
        let (mine, theirs) = (advance_job(&mut rt, &op, "job:plan"), advance_job(&mut twin, &op, "job:plan"));
        assert_eq!(mine.status, Status::Completed, "{mine:?}");
        assert_eq!(first_result(&mine), first_result(&theirs), "slice {slices} differs from the twin's");
        if rt.status("op:plan").unwrap().status == Status::Completed {
            break;
        }
        assert!(slices < 50);
    }
    assert_eq!(twin.status("op:plan").unwrap().status, Status::Completed);
    assert_eq!(oracle(&rt.status("op:plan").unwrap(), "reason_code"), Some(&Value::from("PLAN_FOUND")));
    assert!(cancelled(&rt).iter().all(|(job, _)| job != "job:plan"));

    // An unexpected outcome for the planning job is reevaluated by the planning lease's holder at the planning epoch.
    let params = Value::map([
        ("provider_id", "native:goap".into()),
        ("outcome_id", "out:plan".into()),
        ("job_id", "job:plan".into()),
        ("subject_id", "agent.1".into()),
        ("outcome", "cold".into()),
    ]);
    let applied = rt.submit(&intent("op:out:plan", messages::OUTCOME, params)).unwrap();
    assert_eq!(oracle(&applied, "applied"), Some(&Value::Bool(true)), "{applied:?}");
    assert_eq!(queue_depth(&rt), 1, "the unexpected outcome queues a reevaluation");
    let re = step(&mut rt, "op:step:2", 2);
    assert_eq!(re.len(), 1, "{re:?}");
    assert_eq!((str_of(&re[0], "status").as_deref(), re[0].get("decision_epoch").and_then(Value::as_int)), (Some("partial"), Some(1)));
    let reeval = str_of(&re[0], "job_id").unwrap();
    assert_ne!(reeval, "job:plan");

    // Another action_selection transfer while the reevaluation is partial leaves it alone as well.
    assert_eq!(rt.transfer_lease("agent.1", "action_selection", "host:old").unwrap().epoch, 3);
    let mut slices = 0;
    let last = loop {
        slices += 1;
        let r = advance_job(&mut rt, &format!("op:re:{slices}"), &reeval);
        assert_eq!(r.status, Status::Completed, "the reevaluation is not cancelled: {r:?}");
        let res = first_result(&r);
        if str_of(&res, "status").as_deref() == Some("completed") {
            break res;
        }
        assert!(slices < 50);
    };
    assert_eq!(str_of(&last, "reason_code").as_deref(), Some("PLAN_FOUND"));
    let ran_by: Vec<_> = rt.traces().iter().filter(|t| t.job_id == reeval).map(|t| (t.provider_id.clone(), t.status)).collect();
    assert!(!ran_by.is_empty());
    assert!(ran_by.iter().all(|(p, s)| p == "native:goap" && *s != oracle::protocol::JobStatus::Cancelled), "{ran_by:?}");
    assert!(cancelled(&rt).iter().all(|(job, _)| job != &reeval));
}

/// NX-R01.T3: "Each committed event and result retains required causal and correlation references across parts."
/// (NEXUS §5, §10, §20; ORACLE §18, §25).
/// Through `nexus::Provider::submit`, `read_events`, `get_frontier`, and `Checkpoint`:
/// - `decision.begin` tagged with `Intent::with_correlation` and `Intent::with_causation` retains both on its
///   decision-journal event and sets the real logical tick on `get_frontier` and `read_events`;
/// - an unexpected `decision.outcome` carrying its own correlation and causal references propagates them (along with
///   the prior decision event reference) onto the reevaluation job's committed event;
/// - `Checkpoint::export_checkpoint` / `restore_checkpoint` preserves `tick`, `correlation_id`, and `cause_event_ids`;
/// - malformed `correlation_id` or `causation_refs` in an `Intent` are refused `InvalidSchema`.
#[test]
fn nx_r01_t3_decision_journal_retains_correlation_and_cause_event_ids() {
    use nexus::contract::Checkpoint;
    let mut rt = DecisionRuntime::new(73);
    rt.register_provider(Box::new(navigator())).unwrap();

    let trigger = Value::List(vec![Value::map([("unexpected_outcome", "reached_market".into())])]);
    let ctx = DecisionContext::new("job:trace:1", "agent.1", DecisionStage::ActionSelection, 7, 1);
    let begin_intent = intent(
        "op:trace:begin",
        messages::BEGIN,
        Value::map([
            ("provider_id", "host:nav".into()),
            ("context", ctx.to_value()),
            ("triggers", trigger),
            ("due_tick", Value::Int(7)),
        ]),
    )
    .with_correlation("corr:raid:1")
    .with_causation(vec!["world:ev:10".into(), "world:ev:11".into()]);
    let r = rt.submit(&begin_intent).unwrap();
    assert_eq!(r.status, Status::Accepted, "{r:?}");

    let adv = rt
        .submit(&intent(
            "op:trace:adv:1",
            messages::ADVANCE,
            Value::map([("tick", Value::Int(7)), ("max_jobs", Value::Int(4)), ("budget", budget())]),
        ))
        .unwrap();
    assert_eq!(adv.status, Status::Completed, "{adv:?}");
    assert!(!adv.event_refs.is_empty(), "advance receipt should cite committed decision event refs: {adv:?}");

    let frontier = rt.get_frontier(nexus::journal::DECISION).unwrap();
    assert_eq!(frontier.tick, 7, "frontier tick must reflect runtime logical tick, not 0");

    let page = rt.read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &Observer::unrestricted("host"), 100).unwrap();
    assert_eq!(page.events.len(), 1);
    let ev1 = &page.events[0];
    assert_eq!(ev1.tick, 7);
    assert_eq!(ev1.correlation_id.as_deref(), Some("corr:raid:1"));
    assert_eq!(ev1.cause_event_ids, vec!["world:ev:10".to_string(), "world:ev:11".to_string()]);
    assert_eq!(adv.event_refs, vec![ev1.event_id.clone()]);

    // Unexpected outcome carries new correlation and causal ref into the queued reevaluation.
    let out_intent = intent(
        "op:trace:out:1",
        messages::OUTCOME,
        Value::map([
            ("provider_id", "host:nav".into()),
            ("outcome_id", "out:trace:1".into()),
            ("job_id", "job:trace:1".into()),
            ("subject_id", "agent.1".into()),
            ("outcome", "blocked".into()),
        ]),
    )
    .with_correlation("corr:raid:2")
    .with_causation(vec!["world:ev:20".into()]);
    let out_rec = rt.submit(&out_intent).unwrap();
    assert_eq!(oracle(&out_rec, "applied"), Some(&Value::Bool(true)));

    let _ = advance(&mut rt, "op:trace:adv:2", 8);
    let page2 = rt.read_events(nexus::journal::DECISION, 1, None, &EventFilter::any(), &Observer::unrestricted("host"), 100).unwrap();
    assert_eq!(page2.events.len(), 1);
    let ev2 = &page2.events[0];
    assert_eq!(ev2.tick, 8);
    assert_eq!(ev2.correlation_id.as_deref(), Some("corr:raid:2"));
    assert!(ev2.cause_event_ids.contains(&"world:ev:20".to_string()), "missing outcome cause: {:?}", ev2.cause_event_ids);
    assert!(ev2.cause_event_ids.contains(&ev1.event_id), "missing prior decision cause: {:?}", ev2.cause_event_ids);

    // Checkpoint/restore retains tick, correlation_id, and cause_event_ids identically.
    let cp = Checkpoint::export_checkpoint(&rt).unwrap();
    let mut restored = DecisionRuntime::new(0);
    restored.register_provider(Box::new(navigator())).unwrap();
    Checkpoint::restore_checkpoint(&mut restored, &cp).unwrap();
    let rpage = restored.read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &Observer::unrestricted("host"), 100).unwrap();
    assert_eq!(rpage.events, vec![ev1.clone(), ev2.clone()]);
    assert_eq!(restored.get_frontier(nexus::journal::DECISION).unwrap().tick, 8);

    // Malformed correlation_id or causation_refs are refused with InvalidSchema.
    let bad_corr = intent(
        "op:bad:corr",
        messages::BEGIN,
        Value::map([("provider_id", "host:nav".into()), ("context", ctx.to_value()), ("correlation_id", Value::Int(42))]),
    );
    let r_bad_corr = rt.submit(&bad_corr).unwrap();
    assert_eq!((r_bad_corr.status, r_bad_corr.code), (Status::Rejected, Some(ErrorCode::InvalidSchema)));

    let bad_cause = intent(
        "op:bad:cause",
        messages::BEGIN,
        Value::map([("provider_id", "host:nav".into()), ("context", ctx.to_value()), ("causation_refs", Value::Str("not-a-list".into()))]),
    );
    let r_bad_cause = rt.submit(&bad_cause).unwrap();
    assert_eq!((r_bad_cause.status, r_bad_cause.code), (Status::Rejected, Some(ErrorCode::InvalidSchema)));
}

/// OR-R02.T3: "An event trigger reaches the scheduler through an approved public path, and reevaluation uses the
/// current lease holder." (ORACLE §6.2, §11.2, §18; NEXUS §8, §9, §10).
/// Driven strictly through `nexus::Provider::submit`, `status`, `query_at`, and `read_events`:
/// - `decision.event` wakes a queued event-triggered job ahead of its `due_tick`, passing event payload and causal
///   references into the job and its decision journal event;
/// - after `decision.lease` transfers the scope to `host:new` (epoch 2), a subsequent `decision.event` queues
///   reevaluation for `host:new` at epoch 2 rather than `host:old`;
/// - after `decision.lease` revokes the scope with no holder, `decision.event` queues nothing and records
///   `decision.cancelled` / `REVOKED_EPOCH`;
/// - invalid schemas, stale `execution_epoch`, identical duplicates, and conflicting duplicates obey the contract.
#[test]
fn or_r02_t3_event_trigger_delivery_and_post_lease_transfer_reevaluation_through_provider_contract() {
    let mut rt = DecisionRuntime::new(83);
    let make_alert_provider = |id: &'static str| {
        HostCallbackProvider::new(id, &[DecisionStage::ActionSelection], move |ctx, _| {
            let ev = ctx.payload.get("triggered_by_event").and_then(Value::as_str).unwrap_or("none");
            let sev = ctx.payload.get("event_payload").and_then(|p| p.get("severity")).and_then(Value::as_str).unwrap_or("none");
            Ok(DecisionResult::completed(
                ctx,
                &format!("res:{id}:{}", ctx.job_id),
                ResultKind::ActionProposal,
                Value::map([("decided_by", id.into()), ("event", ev.into()), ("severity", sev.into())]),
            ))
        })
        .unwrap()
    };
    rt.register_provider(Box::new(make_alert_provider("host:old"))).unwrap();
    rt.register_provider(Box::new(make_alert_provider("host:new"))).unwrap();

    // 1. Grant lease to host:old (epoch 1) through the public contract.
    let g = rt
        .submit(&intent(
            "op:lease:grant",
            messages::LEASE,
            Value::map([("op", "grant".into()), ("subject_id", "agent.1".into()), ("scope", "action_selection".into()), ("provider_id", "host:old".into())]),
        ))
        .unwrap();
    assert_eq!(g.status, Status::Completed, "{g:?}");
    assert_eq!(oracle(&g, "lease").and_then(|l| l.get("epoch")), Some(&Value::Int(1)));

    // 2. Schedule an event-triggered job due far in the future (tick 100).
    let ctx = DecisionContext::new("job:ev:live", "agent.1", DecisionStage::ActionSelection, 1, 1);
    let ev_triggers = Value::List(vec![Value::map([("event", "alarm.raised".into())])]);
    let b = rt
        .submit(&intent(
            "op:ev:begin",
            messages::BEGIN,
            Value::map([
                ("provider_id", "host:old".into()),
                ("context", ctx.to_value()),
                ("triggers", ev_triggers),
                ("due_tick", Value::Int(100)),
            ]),
        ))
        .unwrap();
    assert_eq!(b.status, Status::Accepted, "{b:?}");
    assert_eq!(rt.status("op:ev:begin").unwrap().status, Status::Queued);
    assert!(advance(&mut rt, "op:ev:adv:5", 5).is_empty(), "not due before event");

    // 3. Deliver `decision.event` through Provider::submit with correlation & causal ref.
    let ev1 = intent(
        "op:ev:notify:1",
        messages::EVENT,
        Value::map([
            ("event_type", "alarm.raised".into()),
            ("subject_id", "agent.1".into()),
            ("tick", Value::Int(6)),
            ("event_id", "world:ev:alarm:1".into()),
            ("payload", Value::map([("severity", "high".into())])),
        ]),
    )
    .with_correlation("corr:alarm:1");
    let r_ev1 = rt.submit(&ev1).unwrap();
    assert_eq!(r_ev1.status, Status::Completed, "{r_ev1:?}");
    assert_eq!(oracle(&r_ev1, "triggered_jobs"), Some(&Value::List(vec!["job:ev:live".into()])));

    // Idempotent duplicate delivery returns same receipt without re-triggering; conflicting payload fails DuplicateConflict.
    assert_eq!(rt.submit(&ev1).unwrap(), r_ev1);
    let mut ev1_conflict = ev1.clone();
    ev1_conflict.parameters = Value::map([("event_type", "other.event".into()), ("tick", Value::Int(6))]);
    assert_eq!(rt.submit(&ev1_conflict).unwrap_err().code, ErrorCode::DuplicateConflict);

    // Job runs immediately at tick 6 under host:old and retains causal ref + correlation + event payload.
    let ran = advance(&mut rt, "op:ev:adv:6", 6);
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0].get("job_id"), Some(&Value::from("job:ev:live")));
    assert_eq!(ran[0].get("proposal").and_then(|p| p.get("decided_by")), Some(&Value::from("host:old")));
    assert_eq!(ran[0].get("proposal").and_then(|p| p.get("event")), Some(&Value::from("alarm.raised")));
    assert_eq!(ran[0].get("proposal").and_then(|p| p.get("severity")), Some(&Value::from("high")));

    let page = rt.read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &Observer::unrestricted("host"), 100).unwrap();
    let ev_rec = page.events.iter().find(|e| e.payload.get("job_id") == Some(&Value::from("job:ev:live"))).unwrap();
    assert_eq!(ev_rec.tick, 6);
    assert_eq!(ev_rec.correlation_id.as_deref(), Some("corr:alarm:1"));
    assert!(ev_rec.cause_event_ids.contains(&"world:ev:alarm:1".to_string()), "{:?}", ev_rec.cause_event_ids);

    // 4. Transfer lease to host:new (epoch 2), then deliver the same event again -> reevaluation MUST route to host:new at epoch 2.
    let tr = rt
        .submit(&intent(
            "op:lease:transfer",
            messages::LEASE,
            Value::map([("op", "transfer".into()), ("subject_id", "agent.1".into()), ("scope", "action_selection".into()), ("provider_id", "host:new".into())]),
        ))
        .unwrap();
    assert_eq!(tr.status, Status::Completed, "{tr:?}");
    assert_eq!(oracle(&tr, "lease").and_then(|l| l.get("epoch")), Some(&Value::Int(2)));

    let ev2 = intent(
        "op:ev:notify:2",
        messages::EVENT,
        Value::map([
            ("event_type", "alarm.raised".into()),
            ("subject_id", "agent.1".into()),
            ("tick", Value::Int(10)),
            ("event_id", "world:ev:alarm:2".into()),
            ("payload", Value::map([("severity", "critical".into())])),
        ]),
    )
    .with_correlation("corr:alarm:2");
    let r_ev2 = rt.submit(&ev2).unwrap();
    assert_eq!(r_ev2.status, Status::Completed, "{r_ev2:?}");
    let reeval_jobs = oracle(&r_ev2, "reevaluation_jobs").and_then(Value::as_list).unwrap();
    assert_eq!(reeval_jobs.len(), 1, "event after lease transfer must queue reevaluation: {r_ev2:?}");

    let ran2 = advance(&mut rt, "op:ev:adv:10", 10);
    assert_eq!(ran2.len(), 1);
    assert_eq!(ran2[0].get("decision_epoch"), Some(&Value::Int(2)));
    assert_eq!(ran2[0].get("proposal").and_then(|p| p.get("decided_by")), Some(&Value::from("host:new")));
    assert_eq!(ran2[0].get("proposal").and_then(|p| p.get("severity")), Some(&Value::from("critical")));

    // 5. Stale execution_epoch on decision.event is refused NotAuthorised.
    let mut stale_ev = intent(
        "op:ev:stale_epoch",
        messages::EVENT,
        Value::map([("event_type", "alarm.raised".into()), ("subject_id", "agent.1".into()), ("scope", "action_selection".into()), ("tick", Value::Int(11))]),
    );
    stale_ev.execution_epoch = Some(1);
    let r_stale = rt.submit(&stale_ev).unwrap();
    assert_eq!((r_stale.status, r_stale.code), (Status::Rejected, Some(ErrorCode::NotAuthorised)));

    // 6. Revoke lease (no active holder) -> decision.event queues nothing and records REVOKED_EPOCH.
    let rev = rt
        .submit(&intent(
            "op:lease:revoke",
            messages::LEASE,
            Value::map([("op", "revoke".into()), ("subject_id", "agent.1".into()), ("scope", "action_selection".into())]),
        ))
        .unwrap();
    assert_eq!(rev.status, Status::Completed, "{rev:?}");
    let r_ev3 = rt
        .submit(&intent(
            "op:ev:notify:3",
            messages::EVENT,
            Value::map([("event_type", "alarm.raised".into()), ("subject_id", "agent.1".into()), ("tick", Value::Int(12))]),
        ))
        .unwrap();
    assert_eq!(r_ev3.status, Status::Completed, "{r_ev3:?}");
    assert_eq!(queue_depth(&rt), 0, "revoked lease must not queue reevaluation");
    assert!(!oracle(&r_ev3, "skipped_revoked").and_then(Value::as_list).unwrap().is_empty());
    let page_rev = rt.read_events(nexus::journal::DECISION, 0, None, &EventFilter::of_type("decision.cancelled"), &Observer::unrestricted("host"), 100).unwrap();
    assert!(page_rev.events.iter().any(|e| e.payload.get("reason_code") == Some(&Value::from("REVOKED_EPOCH"))));

    // 7. Invalid event schemas rejected with InvalidSchema.
    for (op, params) in [
        ("op:ev:bad:missing", Value::map([("tick", Value::Int(13))])),
        ("op:ev:bad:empty", Value::map([("event_type", "".into()), ("tick", Value::Int(13))])),
        ("op:ev:bad:tick", Value::map([("event_type", "alarm.raised".into()), ("tick", "now".into())])),
        ("op:ev:bad:subj", Value::map([("event_type", "alarm.raised".into()), ("subject_id", Value::Int(7))])),
    ] {
        let r = rt.submit(&intent(op, messages::EVENT, params)).unwrap();
        assert_eq!((r.status, r.code), (Status::Rejected, Some(ErrorCode::InvalidSchema)), "{op}: {r:?}");
    }
}
