//! BA-CAR-001 OR-03.T3 and the GOAP job's `Partial` result through the provider contract: a job begun by
//! `nexus::Provider::submit`, advanced by `DecisionRuntime::advance_job` and read by `nexus::Provider::status`
//! (spec 10, 11, 16.1; NEXUS 20).

use nexus::{ErrorCode, NexusError, Provider, Status, Value};
use oracle::algorithms::*;
use oracle::protocol::*;
use oracle::provider::HostCallbackProvider;
use oracle::runtime::DecisionRuntime;

fn submit(rt: &mut DecisionRuntime, op: &str, provider_id: &str, ctx: &DecisionContext) -> nexus::Receipt {
    let intent = nexus::Intent {
        operation_id: op.into(),
        issuer_id: "host:test".into(),
        actor_ref: None,
        action_type: "decision.begin".into(),
        schema_version: 1,
        effective_tick: None,
        expected_revisions: Default::default(),
        execution_epoch: None,
        parameters: Value::map([("provider_id", provider_id.into()), ("context", ctx.to_value())]),
    };
    let r = rt.submit(&intent).unwrap();
    assert_eq!(r.status, Status::Accepted, "{r:?}");
    r
}

fn fire_actions() -> Vec<GoapAction> {
    vec![
        GoapAction::exact("get_axe", 1, GoapState::new(), GoapState::from([("has_axe".into(), true.into())])),
        GoapAction::exact("chop_wood", 2, GoapState::from([("has_axe".into(), true.into())]), GoapState::from([("has_wood".into(), true.into())])),
        GoapAction::exact("build_fire", 1, GoapState::from([("has_wood".into(), true.into())]), GoapState::from([("warm".into(), true.into())])),
    ]
}

fn planning_job(id: &str, goal: GoapState, total_expansions: u64) -> DecisionContext {
    let initial = GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]);
    let mut ctx = DecisionContext::new(id, "agent:1", DecisionStage::Planning, 1, 1);
    ctx.payload = Value::map([("initial", Value::Map(initial)), ("goal", Value::Map(goal))]);
    ctx.budget = WorkBudget::single("node_expansion", total_expansions);
    ctx
}

fn warm() -> GoapState {
    GoapState::from([("warm".into(), true.into())])
}

/// The job's own disposition as the receipt carries it, in the namespaced details field (NEXUS 20: "Preserve native
/// error details in a namespaced field"): stable codes, not descriptive text.
fn detail(r: &nexus::Receipt, key: &str) -> Option<String> {
    r.details.get("oracle").and_then(|o| o.get(key)).and_then(Value::as_str).map(str::to_string)
}

/// The GOAP job's `Partial` result (spec 11: "`partial` is a nonterminal state unless the consumer explicitly closes
/// the job and accepts the partial result"; spec 10: "A partial result shall identify its completeness, dependencies,
/// validity, and required continuation"). A planning job begun through `submit` is advanced one node expansion at a
/// time under a total budget of 100. Each slice that ends without a plan is a `Partial` result: kind `wait`, reason
/// `SLICE_COMPLETE`, its proposal naming the expansions done, the work unit and the budget left, the continuation
/// (`decision.advance`) and an empty executable prefix (a search in progress has no plan to dispatch). Through the
/// contract the job reads `running` while partial, never `completed`, and the job status `partial` is in the
/// receipt's details. The last slice completes it with the plan the unsliced search finds, and only then does the
/// receipt read `completed`.
#[test]
fn a_goap_job_advanced_one_expansion_at_a_time_reads_running_while_partial() {
    let mut rt = DecisionRuntime::new(3);
    rt.register_provider(Box::new(GoapProvider::new("native:goap", fire_actions()).unwrap())).unwrap();
    let ctx = planning_job("job:slices", warm(), 100);
    submit(&mut rt, "op:slices", "native:goap", &ctx);
    assert!(!JobStatus::Partial.is_terminal());

    let mut partials = 0;
    let done = loop {
        let res = rt.advance_job("job:slices", &WorkBudget::single("node_expansion", 1)).unwrap();
        let receipt = rt.status("op:slices").unwrap();
        if res.status != JobStatus::Partial {
            break (res, receipt);
        }
        partials += 1;
        assert_eq!((res.kind, res.reason_code.as_str()), (ResultKind::Wait, "SLICE_COMPLETE"));
        assert_eq!(res.work_used.get("node_expansion"), Some(&(partials as u64)));
        assert_eq!(res.proposal.get("expansions"), Some(&Value::Int(partials)), "{:?}", res.proposal);
        assert_eq!(res.proposal.get("work_unit"), Some(&Value::Str("node_expansion".into())));
        assert_eq!(res.proposal.get("remaining_budget"), Some(&Value::Int(100 - partials)));
        assert_eq!(res.proposal.get("continuation"), Some(&Value::Str("decision.advance".into())));
        assert_eq!(res.proposal.get("executable_prefix"), Some(&Value::List(vec![])));
        assert_eq!(receipt.status, Status::Running, "a partial job is nonterminal: {receipt:?}");
        assert_eq!(receipt.code, None);
        assert_eq!(detail(&receipt, "job_status").as_deref(), Some("partial"));
        assert!(partials < 50, "the search never completes");
    };
    let (res, receipt) = done;
    assert!(partials >= 2, "the job was partial at least twice before it completed ({partials})");
    assert_eq!(res.status, JobStatus::Completed);
    let unsliced = plan_goap(
        GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]),
        warm(),
        fire_actions(),
        100,
    )
    .unwrap();
    let GoapOutcome::Solved { plan, cost, .. } = unsliced else { panic!("{unsliced:?}") };
    assert_eq!(res.proposal.get("steps"), Some(&Value::List(plan.iter().map(|s| s.as_str().into()).collect())));
    assert_eq!(res.proposal.get("cost"), Some(&Value::Int(cost)));
    assert_eq!(receipt.status, Status::Completed);
    assert_eq!(detail(&receipt, "job_status").as_deref(), Some("completed"));
    assert_eq!(detail(&receipt, "result_kind").as_deref(), Some("plan_proposal"));
}

/// OR-03.T3: "An infeasible result is distinct from a work-budget-exhausted result. The caller can distinguish the two
/// without parsing descriptive text." Through `submit` and `status` (spec 16.1: "Budget exhaustion shall not establish
/// impossibility"; NEXUS 20: "Report ... `WORK_LIMIT_REACHED` ... with stable codes"). A job whose total budget is one
/// expansion stops without a proof: the receipt is `failed` with the code `WORK_LIMIT_REACHED`, and its details carry
/// the job status `budget_exhausted` and the reason `BUDGET_EXHAUSTED_NO_PROOF`. A job whose goal no action reaches is
/// proven infeasible: `completed`, no error code, a `no_decision` result with the reason `PROVEN_INFEASIBLE`. A job
/// that finds a plan is `completed` with a `plan_proposal`. The three are told apart by status, code and the stable
/// codes in the details; no message is read. A provider that fails keeps its own code (here `INVALID_SCHEMA`), so a
/// failure is not mistaken for an exhausted budget either; and a result that expired reads `expired`.
#[test]
fn an_infeasible_job_and_a_budget_exhausted_one_differ_by_status_and_code_through_the_contract() {
    let mut rt = DecisionRuntime::new(4);
    rt.register_provider(Box::new(GoapProvider::new("native:goap", fire_actions()).unwrap())).unwrap();
    let slice = WorkBudget::single("node_expansion", 100);

    submit(&mut rt, "op:short", "native:goap", &planning_job("job:short", warm(), 1));
    let halted = rt.advance_job("job:short", &WorkBudget::single("node_expansion", 1)).unwrap();
    assert_eq!(halted.status, JobStatus::BudgetExhausted);
    let short = rt.status("op:short").unwrap();

    submit(&mut rt, "op:never", "native:goap", &planning_job("job:never", GoapState::from([("can_fly".into(), true.into())]), 100));
    rt.advance_job("job:never", &slice).unwrap();
    let never = rt.status("op:never").unwrap();

    submit(&mut rt, "op:plan", "native:goap", &planning_job("job:plan", warm(), 100));
    rt.advance_job("job:plan", &slice).unwrap();
    let plan = rt.status("op:plan").unwrap();

    assert_eq!((short.status, short.code), (Status::Failed, Some(ErrorCode::WorkLimitReached)), "{short:?}");
    assert_eq!(detail(&short, "job_status").as_deref(), Some("budget_exhausted"));
    assert_eq!(detail(&short, "reason_code").as_deref(), Some("BUDGET_EXHAUSTED_NO_PROOF"));

    assert_eq!((never.status, never.code), (Status::Completed, None), "{never:?}");
    assert_eq!(detail(&never, "job_status").as_deref(), Some("completed"));
    assert_eq!(detail(&never, "result_kind").as_deref(), Some("no_decision"));
    assert_eq!(detail(&never, "reason_code").as_deref(), Some("PROVEN_INFEASIBLE"));

    assert_eq!((plan.status, plan.code), (Status::Completed, None));
    assert_eq!(detail(&plan, "result_kind").as_deref(), Some("plan_proposal"));
    assert_eq!(detail(&plan, "reason_code").as_deref(), Some("PLAN_FOUND"));

    assert_ne!((short.status, short.code), (never.status, never.code));
    assert_ne!(detail(&never, "result_kind"), detail(&plan, "result_kind"));

    // A provider failure keeps its own code.
    let failing = HostCallbackProvider::new("host:broken", &[DecisionStage::Planning], |_, _| {
        Err(NexusError::new(ErrorCode::InvalidSchema, "the host could not read its context"))
    })
    .unwrap();
    rt.register_provider(Box::new(failing)).unwrap();
    submit(&mut rt, "op:broken", "host:broken", &planning_job("job:broken", warm(), 100));
    assert_eq!(rt.advance_job("job:broken", &slice).unwrap_err().code, ErrorCode::InvalidSchema);
    let broken = rt.status("op:broken").unwrap();
    assert_eq!((broken.status, broken.code), (Status::Failed, Some(ErrorCode::InvalidSchema)), "{broken:?}");
    assert_eq!(detail(&broken, "job_status").as_deref(), Some("failed"));

    // An expired result reads expired.
    let answering = HostCallbackProvider::new("host:late", &[DecisionStage::Planning], |ctx, _| {
        Ok(DecisionResult::no_decision(ctx, "res:late:first", "WAITING"))
    })
    .unwrap();
    rt.register_provider(Box::new(answering)).unwrap();
    let ctx = planning_job("job:late", warm(), 100);
    submit(&mut rt, "op:late", "host:late", &ctx);
    let mut expired = DecisionResult::no_decision(&ctx, "res:late:expired", "DEADLINE_PASSED");
    expired.status = JobStatus::Expired;
    assert!(rt.accept_external_result(expired).unwrap());
    let late = rt.status("op:late").unwrap();
    assert_eq!(late.status, Status::Expired, "{late:?}");
    assert_eq!(detail(&late, "job_status").as_deref(), Some("expired"));
}
