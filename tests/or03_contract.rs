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

/// The reference arbiter and a partial plan (spec 10: "Only dispatch a partial plan when the consumer policy
/// explicitly permits its executable prefix"; spec 13: the arbiter first removes "invalid, expired, or unauthorized
/// proposals" and records "selected and rejected proposal IDs with reason codes"). Three proposals in three control
/// scopes: a completed action proposal, a partial plan whose executable prefix is `get_axe`, and the GOAP job's
/// partial result taken from a real job advanced one expansion through `submit` and `advance_job` (a search in
/// progress, with no prefix). The arbiter's default policy does not permit partial plans: both partials are rejected
/// `PARTIAL_NOT_PERMITTED`, though they score higher than the completed proposal, which is selected. With
/// `permit_partial_prefix` set, the partial plan with a prefix is selected, the GOAP partial is rejected
/// `NO_EXECUTABLE_PREFIX` (nothing in it can be dispatched), and the completed proposal is selected as before.
#[test]
fn a_partial_plan_is_dispatched_only_when_the_policy_permits_its_executable_prefix() {
    use oracle::arbiter::{Arbiter, ArbitrationOutcome, ArbitrationPolicy, ProposalClaim};

    let mut rt = DecisionRuntime::new(6);
    rt.register_provider(Box::new(GoapProvider::new("native:goap", fire_actions()).unwrap())).unwrap();
    submit(&mut rt, "op:search", "native:goap", &planning_job("job:search", warm(), 100));
    let mut searching = rt.advance_job("job:search", &WorkBudget::single("node_expansion", 1)).unwrap();
    assert_eq!(searching.status, JobStatus::Partial);
    searching.score = Some(Score { scale: "demo:utility@1".into(), value: 50 });

    let ctx = DecisionContext::new("job:arb", "agent:1", DecisionStage::Planning, 1, 1);
    let mut prefix = DecisionResult::completed(
        &ctx,
        "res:prefix",
        ResultKind::PlanProposal,
        Value::map([("steps", Value::List(vec!["get_axe".into(), "chop_wood".into()])), ("executable_prefix", Value::List(vec!["get_axe".into()]))]),
    );
    prefix.status = JobStatus::Partial;
    prefix.score = Some(Score { scale: "demo:utility@1".into(), value: 40 });
    let mut whole = DecisionResult::completed(&ctx, "res:whole", ResultKind::ActionProposal, Value::map([("action", "rest".into())]));
    whole.score = Some(Score { scale: "demo:utility@1".into(), value: 10 });

    let claims = || {
        vec![
            ProposalClaim::from_result(searching.clone(), "agent:1", "scope:search"),
            ProposalClaim::from_result(prefix.clone(), "agent:1", "scope:prefix"),
            ProposalClaim::from_result(whole.clone(), "agent:1", "scope:whole"),
        ]
    };
    let selected = |o: &ArbitrationOutcome| o.selected.iter().map(|r| r.result_id.clone()).collect::<Vec<_>>();
    let rejected = |o: &ArbitrationOutcome| o.rejected.iter().map(|r| (r.result_id.clone(), r.reason_code.clone())).collect::<Vec<_>>();

    let strict = Arbiter::new(ArbitrationPolicy::PriorityWithCommitment);
    assert!(!strict.permit_partial_prefix, "partial plans are not permitted unless the policy says so");
    let out = strict.arbitrate(1, claims());
    assert_eq!(selected(&out), ["res:whole"]);
    assert_eq!(
        rejected(&out),
        [("res:goap:job:search".to_string(), "PARTIAL_NOT_PERMITTED".to_string()), ("res:prefix".to_string(), "PARTIAL_NOT_PERMITTED".to_string())]
    );

    let mut permissive = Arbiter::new(ArbitrationPolicy::PriorityWithCommitment);
    permissive.permit_partial_prefix = true;
    let out = permissive.arbitrate(1, claims());
    assert_eq!(selected(&out), ["res:prefix", "res:whole"]);
    assert_eq!(rejected(&out), [("res:goap:job:search".to_string(), "NO_EXECUTABLE_PREFIX".to_string())]);
}

/// OR-03.T3: "An infeasible result is distinct from a work-budget-exhausted result. The caller can distinguish the
/// two without parsing descriptive text" — and that holds only if the job's budget is a hard limit, so that "budget
/// exhausted" does not depend on how the caller slices the work (spec 12: "A work slice shall include the remaining
/// job budget and a per-call limit"; "A provider shall stop at a documented safe point before exceeding a hard work
/// limit"; D-13: "Search stops within its declared hard work bound"). Through `submit`, `advance_job` and `status`:
/// - A GOAP job with a total budget of one expansion, advanced with a slice of 100, spends one expansion and reads
///   `budget_exhausted` / `BUDGET_EXHAUSTED_NO_PROOF`, the receipt `failed` / `WORK_LIMIT_REACHED`; no plan is bought
///   with work past the budget, and a further advance spends nothing more.
/// - An infeasible problem whose proof takes N expansions, under a budget of N - 1, reads budget exhausted and never
///   `PROVEN_INFEASIBLE`, whatever the slice size (1, 2, N - 1, N, 100, 10000); under a budget of exactly N it reads
///   `PROVEN_INFEASIBLE` with N expansions spent, whatever the slice size.
/// - The runtime holds any provider to the job's budget: a host callback that reports more work than the job's budget
///   has its result refused `WORK_LIMIT_REACHED`, not accepted, and the job reads `budget_exhausted`.
#[test]
fn a_job_budget_is_a_hard_limit_whatever_the_slice_size() {
    let used = |res: &DecisionResult| res.work_used.get("node_expansion").copied().unwrap_or(0);
    let mut rt = DecisionRuntime::new(4);
    rt.register_provider(Box::new(GoapProvider::new("native:goap", fire_actions()).unwrap())).unwrap();
    submit(&mut rt, "op:one", "native:goap", &planning_job("job:one", warm(), 1));
    let res = rt.advance_job("job:one", &WorkBudget::single("node_expansion", 100)).unwrap();
    assert!(used(&res) <= 1, "{res:?}");
    assert_eq!((res.status, res.reason_code.as_str()), (JobStatus::BudgetExhausted, "BUDGET_EXHAUSTED_NO_PROOF"), "{res:?}");
    assert_ne!(res.kind, ResultKind::PlanProposal);
    let receipt = rt.status("op:one").unwrap();
    assert_eq!((receipt.status, receipt.code), (Status::Failed, Some(ErrorCode::WorkLimitReached)));
    assert_eq!(detail(&receipt, "job_status").as_deref(), Some("budget_exhausted"));
    let again = rt.advance_job("job:one", &WorkBudget::single("node_expansion", 100)).unwrap();
    assert_eq!((again.status, used(&again)), (JobStatus::BudgetExhausted, used(&res)), "nothing more is spent");

    // The proof's cost, from the direct API with no limit that binds.
    let fly = || GoapState::from([("can_fly".into(), true.into())]);
    let initial = GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]);
    let n = match plan_goap(initial, fly(), fire_actions(), 1_000_000).unwrap() {
        GoapOutcome::ProvenInfeasible { expansions } => expansions,
        other => panic!("{other:?}"),
    };
    assert!(n >= 3, "{n}");
    for (budget, proven) in [(n - 1, false), (n, true)] {
        for slice in [1, 2, n - 1, n, 100, 10_000] {
            let job = format!("job:fly:{budget}:{slice}");
            submit(&mut rt, &format!("op:{job}"), "native:goap", &planning_job(&job, fly(), budget));
            let mut last = None;
            for _ in 0..(2 * n + 2) {
                let res = rt.advance_job(&job, &WorkBudget::single("node_expansion", slice)).unwrap();
                assert!(used(&res) <= budget, "budget {budget}, slice {slice}: {res:?}");
                let done = res.status != JobStatus::Partial;
                last = Some(res);
                if done {
                    break;
                }
            }
            let res = last.unwrap();
            let receipt = rt.status(&format!("op:{job}")).unwrap();
            if proven {
                assert_eq!((res.status, res.kind, res.reason_code.as_str(), used(&res)), (JobStatus::Completed, ResultKind::NoDecision, "PROVEN_INFEASIBLE", n), "budget {budget}, slice {slice}");
                assert_eq!((receipt.status, receipt.code), (Status::Completed, None));
            } else {
                assert_eq!((res.status, res.reason_code.as_str()), (JobStatus::BudgetExhausted, "BUDGET_EXHAUSTED_NO_PROOF"), "budget {budget}, slice {slice}: {res:?}");
                assert_eq!((receipt.status, receipt.code), (Status::Failed, Some(ErrorCode::WorkLimitReached)), "budget {budget}, slice {slice}");
            }
        }
    }

    // Any provider is held to the job's budget by the runtime.
    let greedy = HostCallbackProvider::new("host:greedy", &[DecisionStage::ActionSelection], |ctx, _| {
        let mut r = DecisionResult::completed(ctx, &format!("res:{}", ctx.job_id), ResultKind::ActionProposal, Value::map([("action", "everything".into())]));
        r.work_used = std::collections::BTreeMap::from([("candidate_evaluation".to_string(), 50u64)]);
        Ok(r)
    })
    .unwrap();
    rt.register_provider(Box::new(greedy)).unwrap();
    let mut ctx = DecisionContext::new("job:greedy", "agent:2", DecisionStage::ActionSelection, 1, 1);
    ctx.budget = WorkBudget::single("candidate_evaluation", 10);
    submit(&mut rt, "op:greedy", "host:greedy", &ctx);
    let err: NexusError = rt.advance_job("job:greedy", &WorkBudget::single("candidate_evaluation", 100)).unwrap_err();
    assert_eq!(err.code, ErrorCode::WorkLimitReached, "{err}");
    assert!(rt.get_result("job:greedy").is_none(), "the overrunning result is not accepted");
    let receipt = rt.status("op:greedy").unwrap();
    assert_eq!((receipt.status, receipt.code), (Status::Failed, Some(ErrorCode::WorkLimitReached)));
    assert_eq!(detail(&receipt, "job_status").as_deref(), Some("budget_exhausted"));

    // The slice a provider is given carries the job budget left and the per-call limit: a host callback that spends
    // 3 a call under a budget of 7 sees 7, 4 and 1 left, and may spend at most 3, 3 and 1.
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    let spent = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counter = spent.clone();
    let metered = HostCallbackProvider::new("host:metered", &[DecisionStage::Evaluation], move |ctx, slice| {
        log.lock().unwrap().push((slice.remaining_for("candidate_evaluation"), slice.allowed_for("candidate_evaluation")));
        let total = counter.fetch_add(slice.allowed_for("candidate_evaluation"), std::sync::atomic::Ordering::SeqCst) + slice.allowed_for("candidate_evaluation");
        let mut r = DecisionResult::completed(ctx, &format!("res:{}:{total}", ctx.job_id), ResultKind::Evaluation, Value::Int(total as i64));
        r.status = JobStatus::Partial;
        r.work_used = std::collections::BTreeMap::from([("candidate_evaluation".to_string(), total)]);
        Ok(r)
    })
    .unwrap();
    rt.register_provider(Box::new(metered)).unwrap();
    let mut ctx = DecisionContext::new("job:metered", "agent:3", DecisionStage::Evaluation, 1, 1);
    ctx.budget = WorkBudget::single("candidate_evaluation", 7);
    submit(&mut rt, "op:metered", "host:metered", &ctx);
    for _ in 0..3 {
        rt.advance_job("job:metered", &WorkBudget::single("candidate_evaluation", 3)).unwrap();
    }
    assert_eq!(*seen.lock().unwrap(), [(Some(7), 3), (Some(4), 3), (Some(1), 1)]);
    assert_eq!(spent.load(std::sync::atomic::Ordering::SeqCst), 7);

    // The slice's data form carries both, and reads back the same.
    let mut slice = WorkBudget::single("node_expansion", 100);
    slice.remaining.insert("node_expansion".into(), 1);
    assert_eq!(slice.allowed_for("node_expansion"), 1);
    let data = slice.to_value();
    assert_eq!(data.get("remaining").and_then(|r| r.get("node_expansion")), Some(&Value::Int(1)));
    assert_eq!(WorkBudget::from_value(&data).unwrap(), slice);
}
