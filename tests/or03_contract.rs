//! BA-CAR-001 OR-03.T3 and the GOAP job's `Partial` result through the provider contract: a job begun by
//! `nexus::Provider::submit`, advanced by `DecisionRuntime::advance_job` and read by `nexus::Provider::status`
//! (spec 10, 11, 16.1; NEXUS 20).

#![cfg(feature = "algorithms")]

use nexus::{ErrorCode, NexusError, Provider, Status, Value};
use oracle::algorithms::*;
use oracle::protocol::*;
use oracle::provider::{DecisionProvider, HostCallbackProvider};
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
    ctx.payload = Value::map([("initial", Value::Map(initial.into())), ("goal", Value::Map(goal.into()))]);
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

/// A runtime with GOAP registered, as a host builds it before and after a restore.
fn goap_runtime() -> DecisionRuntime {
    let mut rt = DecisionRuntime::new(4);
    rt.register_provider(Box::new(GoapProvider::new("native:goap", fire_actions()).unwrap())).unwrap();
    rt
}

/// The runtime's checkpoint through `nexus::contract::Checkpoint`, written out as text and read back, as a host
/// stores it, and restored into a fresh runtime with the provider registered again.
fn through_a_checkpoint(rt: &DecisionRuntime) -> DecisionRuntime {
    use nexus::contract::Checkpoint;
    let text = nexus::json::encode(&Checkpoint::export_checkpoint(rt).unwrap());
    let mut restored = goap_runtime();
    Checkpoint::restore_checkpoint(&mut restored, &nexus::json::parse(&text).unwrap()).unwrap();
    assert_eq!(Checkpoint::state_hash(&restored), Checkpoint::state_hash(rt), "the restore is exact");
    restored
}

/// Advances a job until it leaves `partial`, with slices of `slice`, and returns the last result.
fn run_out(rt: &mut DecisionRuntime, job: &str, slice: u64) -> DecisionResult {
    for _ in 0..1000 {
        let res = rt.advance_job(job, &WorkBudget::single("node_expansion", slice)).unwrap();
        if res.status != JobStatus::Partial {
            return res;
        }
    }
    panic!("job {job} never finished");
}

/// OR-03.T3 across a checkpoint (spec 19: "A checkpoint shall contain ... job contexts ..., job status, continuation
/// state, consumed budgets ..."; D-26: "Restore retains required jobs, budgets, provider state"; GEN-05). GOAP jobs are
/// begun through `submit`, advanced partway, checkpointed through `nexus::contract::Checkpoint` (as text) and restored
/// into a fresh runtime with GOAP registered again:
/// - (a) a planning job restored after 1, 2 and 3 expansions completes `PLAN_FOUND` with the plan, the cost and the
///   total `work_used` of its uninterrupted twin, and of the direct `plan_goap`;
/// - (b) an infeasible job restored mid-search reads `PROVEN_INFEASIBLE` when its budget covers the proof (n) and
///   `BUDGET_EXHAUSTED_NO_PROOF` with budget n - 1, as its uninterrupted twin does, the work never above the budget;
/// - (c) a job of typed actions given as data (an `at_least` goal reached by bounded Adds from a declared default, a
///   fact held `Unknown`) restored mid-search completes as its twin;
/// - (d) the provider stays `ready`, and an unrelated GOAP job begun after the restore plans.
#[test]
fn a_goap_job_restored_mid_search_from_a_checkpoint_reaches_the_disposition_of_its_uninterrupted_twin() {
    let used = |res: &DecisionResult| res.work_used.get("node_expansion").copied().unwrap_or(0);
    let initial = || GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]);

    // (a) A plan.
    let direct = plan_goap(initial(), warm(), fire_actions(), 1_000_000).unwrap();
    let GoapOutcome::Solved { plan, cost, expansions } = direct else { panic!("{direct:?}") };
    for at in 1..=3u64 {
        let mut rt = goap_runtime();
        submit(&mut rt, "op:plan", "native:goap", &planning_job("job:plan", warm(), 100));
        for _ in 0..at {
            let res = rt.advance_job("job:plan", &WorkBudget::single("node_expansion", 1)).unwrap();
            assert_eq!(res.status, JobStatus::Partial, "{res:?}");
        }
        let mut twin = rt.clone();
        let mut restored = through_a_checkpoint(&rt);
        assert_eq!(restored.provider_lifecycle("native:goap"), Some(ProviderLifecycle::Ready));
        let after = run_out(&mut restored, "job:plan", 100);
        let expected = run_out(&mut twin, "job:plan", 100);
        assert_eq!(after, expected, "restored after {at}: the same result as the uninterrupted twin");
        assert_eq!((after.status, after.reason_code.as_str()), (JobStatus::Completed, "PLAN_FOUND"));
        let steps: Vec<String> = after.proposal.get("steps").and_then(Value::as_list).unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
        assert_eq!((steps, after.proposal.get("cost").and_then(Value::as_int), used(&after)), (plan.clone(), Some(cost), expansions), "and the direct search's");
        let receipt = restored.status("op:plan").unwrap();
        assert_eq!((receipt.status, receipt.code, detail(&receipt, "reason_code").as_deref()), (Status::Completed, None, Some("PLAN_FOUND")));
        assert_eq!(restored.provider_lifecycle("native:goap"), Some(ProviderLifecycle::Ready));
    }

    // (b) An infeasible problem whose proof takes n expansions.
    let fly = || GoapState::from([("can_fly".into(), true.into())]);
    let n = match plan_goap(initial(), fly(), fire_actions(), 1_000_000).unwrap() {
        GoapOutcome::ProvenInfeasible { expansions } => expansions,
        other => panic!("{other:?}"),
    };
    assert!(n >= 3, "{n}");
    for (budget, proven) in [(n - 1, false), (n, true)] {
        for at in [1, 2] {
            let job = format!("job:fly:{budget}:{at}");
            let mut rt = goap_runtime();
            submit(&mut rt, &format!("op:{job}"), "native:goap", &planning_job(&job, fly(), budget));
            for _ in 0..at {
                assert_eq!(rt.advance_job(&job, &WorkBudget::single("node_expansion", 1)).unwrap().status, JobStatus::Partial);
            }
            let mut twin = rt.clone();
            let mut restored = through_a_checkpoint(&rt);
            let res = run_out(&mut restored, &job, 100);
            assert_eq!(res, run_out(&mut twin, &job, 100), "budget {budget}, restored after {at}");
            assert!(used(&res) <= budget);
            let receipt = restored.status(&format!("op:{job}")).unwrap();
            if proven {
                assert_eq!((res.status, res.kind, res.reason_code.as_str(), used(&res)), (JobStatus::Completed, ResultKind::NoDecision, "PROVEN_INFEASIBLE", n));
                assert_eq!((receipt.status, receipt.code), (Status::Completed, None));
            } else {
                assert_eq!((res.status, res.reason_code.as_str(), used(&res)), (JobStatus::BudgetExhausted, "BUDGET_EXHAUSTED_NO_PROOF", n - 1));
                assert_eq!((receipt.status, receipt.code), (Status::Failed, Some(ErrorCode::WorkLimitReached)));
            }
            assert_eq!(restored.provider_lifecycle("native:goap"), Some(ProviderLifecycle::Ready));
        }
    }

    // (c) Typed actions as data, a default and an unknown.
    let add = |id: &str, cost: i64, delta: i64| GoapAction {
        id: id.into(),
        cost,
        preconditions: vec![Condition::AtLeast("coin".into(), 0)],
        effects: vec![
            Effect::Add { fact: "wood".into(), delta, min: Some(0), max: Some(9), default: Some(0) },
            Effect::Add { fact: "coin".into(), delta: -1, min: Some(0), max: None, default: None },
        ],
        requires_present: false,
    };
    let mut ctx = DecisionContext::new("job:typed", "agent:7", DecisionStage::Planning, 1, 1);
    ctx.payload = Value::map([
        ("initial", Value::map([("coin", Value::Int(5)), ("weather", Value::Unknown)])),
        ("goal", Value::List(vec![Condition::AtLeast("wood".into(), 5).to_value()])),
        ("actions", Value::List(vec![add("gather", 1, 1).to_value(), add("haul", 3, 2).to_value(), add("cart", 7, 5).to_value()])),
    ]);
    ctx.budget = WorkBudget::single("node_expansion", 500);
    let mut rt = goap_runtime();
    submit(&mut rt, "op:typed", "native:goap", &ctx);
    for _ in 0..2 {
        assert_eq!(rt.advance_job("job:typed", &WorkBudget::single("node_expansion", 1)).unwrap().status, JobStatus::Partial);
    }
    let mut twin = rt.clone();
    let mut restored = through_a_checkpoint(&rt);
    let res = run_out(&mut restored, "job:typed", 3);
    assert_eq!(res, run_out(&mut twin, "job:typed", 3));
    assert_eq!((res.status, res.reason_code.as_str()), (JobStatus::Completed, "PLAN_FOUND"), "{res:?}");

    // (d) An unrelated job after the restore.
    submit(&mut restored, "op:fresh", "native:goap", &planning_job("job:fresh", warm(), 100));
    let fresh = run_out(&mut restored, "job:fresh", 100);
    assert_eq!((fresh.status, fresh.reason_code.as_str()), (JobStatus::Completed, "PLAN_FOUND"));
    assert_eq!(restored.provider_lifecycle("native:goap"), Some(ProviderLifecycle::Ready));
}

/// The search continuation's data form and its refusals (spec 19: "A provider shall support explicit state migration
/// or rejection of incompatible checkpoints"; GEN-06): a `GoapSearch` read back from `to_value` after every number of
/// expansions continues expansion for expansion as the original; GOAP's provider state names its schema in the
/// descriptor (`state_schema`); a checkpoint whose GOAP state is of another schema, or malformed, is refused
/// `INVALID_SCHEMA` and the runtime it was restored into is left as it was.
#[test]
fn the_goap_continuation_reads_back_exactly_and_an_incompatible_one_is_refused() {
    use nexus::contract::Checkpoint;
    let initial = GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]);
    for goal in [warm(), GoapState::from([("can_fly".into(), true.into())])] {
        for at in 0..6 {
            let mut search = GoapSearch::new(initial.clone(), goal.clone(), fire_actions()).unwrap();
            search.step(at);
            let mut read = GoapSearch::from_value(&nexus::json::parse(&nexus::json::encode(&search.to_value())).unwrap()).unwrap();
            assert_eq!(read.to_value(), search.to_value());
            for _ in 0..8 {
                assert_eq!(read.step(1), search.step(1), "after {at} expansions");
                assert_eq!(read.expansions, search.expansions);
            }
        }
    }

    let provider = GoapProvider::new("native:goap", fire_actions()).unwrap();
    assert_eq!(provider.descriptor().state_schema.as_deref(), Some(GOAP_PROVIDER_STATE));
    assert!(provider.descriptor().checkpoint_supported);

    // A host provider beside GOAP, restored before it (providers restore in id order), so a refusal of GOAP's state
    // must also leave the host provider's state as it was.
    let with_host = || {
        let mut rt = goap_runtime();
        let host = HostCallbackProvider::new("host:nav", &[DecisionStage::ActionSelection], |ctx, _| {
            Ok(DecisionResult::no_decision(ctx, &format!("res:{}", ctx.job_id), "NOTHING_TO_DO"))
        })
        .unwrap();
        rt.register_provider(Box::new(host)).unwrap();
        rt
    };
    let mut rt = with_host();
    submit(&mut rt, "op:plan", "native:goap", &planning_job("job:plan", warm(), 100));
    rt.advance_job("job:plan", &WorkBudget::single("node_expansion", 1)).unwrap();
    submit(&mut rt, "op:nav", "host:nav", &DecisionContext::new("job:nav", "agent:2", DecisionStage::ActionSelection, 1, 1));
    let cp = Checkpoint::export_checkpoint(&rt).unwrap();
    for (what, state) in [
        ("another schema", Value::map([("schema", "oracle:goap_state@0".into()), ("jobs", Value::List(vec![]))])),
        ("a malformed search", Value::map([("schema", GOAP_PROVIDER_STATE.into()), ("jobs", Value::List(vec![Value::map([("context", planning_job("job:plan", warm(), 100).to_value()), ("search", Value::map([("open", Value::Int(3))]))])]))])),
    ] {
        let mut body = cp.get("body").unwrap().clone();
        let Value::Map(m) = &mut body else { panic!() };
        let Some(Value::Map(states)) = m.get_mut("provider_states") else { panic!() };
        states.insert("native:goap".into(), state);
        let bad_cp = Value::map([("checksum", nexus::json::hash(&body).as_str().into()), ("body", body)]);
        let mut other = with_host();
        submit(&mut other, "op:mine", "native:goap", &planning_job("job:mine", warm(), 100));
        submit(&mut other, "op:own", "host:nav", &DecisionContext::new("job:own", "agent:3", DecisionStage::ActionSelection, 1, 1));
        let before = Checkpoint::state_hash(&other);
        let err = Checkpoint::restore_checkpoint(&mut other, &bad_cp).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidSchema, "{what}: {err}");
        assert_eq!(Checkpoint::state_hash(&other), before, "{what}: the runtime is left as it was");
        assert_eq!(run_out(&mut other, "job:mine", 100).reason_code, "PLAN_FOUND", "{what}: its own job still plans");
        assert_eq!(other.advance_job("job:own", &WorkBudget::single("candidate_evaluation", 1)).unwrap().reason_code, "NOTHING_TO_DO", "{what}: the host provider kept its job");
    }
}

/// GEN-05 restoration for the other providers the library bundles (spec 19: a checkpoint holds "job contexts or
/// restorable references, job status, continuation state, ... outstanding requests"; D-26; D-33): each declares
/// checkpoint support, so each keeps its jobs across a checkpoint. A job begun before the checkpoint (as text, through
/// `nexus::contract::Checkpoint`) advances after the restore into a fresh runtime, with the providers registered again,
/// as on the uninterrupted twin, and no provider is marked failed:
/// - `UtilityProvider` ranks the job's candidates;
/// - `RecordedProvider` answers with its recorded result, the recording kept;
/// - `ExternalEndpointProvider` keeps its outstanding request: the begin message still in its outbox, the job waiting
///   for input, and a result the service delivers after the restore is the job's result.
#[test]
fn every_bundled_provider_keeps_its_jobs_across_a_checkpoint() {
    use nexus::contract::Checkpoint;
    use oracle::provider::{ExternalEndpointProvider, RecordedProvider};
    use std::collections::BTreeMap;
    let utility = UtilityProvider::new("native:utility", UtilityEvaluator { weights: BTreeMap::from([("food".to_string(), 2)]), min_score: 0 }).unwrap();
    let recorded_ctx = DecisionContext::new("job:rec", "agent:2", DecisionStage::ActionSelection, 1, 1);
    let mut recorded = RecordedProvider::new("replay:host", &[DecisionStage::ActionSelection]).unwrap();
    recorded.record("job:rec", DecisionResult::completed(&recorded_ctx, "res:rec", ResultKind::ActionProposal, Value::map([("action", "wait".into())])));
    let external = ExternalEndpointProvider::new(ProviderDescriptor::new("remote:advisor", "1.0.0", &[DecisionStage::ActionSelection]).unwrap());
    let fresh = || {
        let mut rt = DecisionRuntime::new(5);
        rt.register_provider(Box::new(utility.clone())).unwrap();
        rt.register_provider(Box::new(recorded.clone())).unwrap();
        rt.register_provider(Box::new(external.clone())).unwrap();
        rt
    };
    let mut rt = fresh();
    let mut utility_ctx = DecisionContext::new("job:util", "agent:1", DecisionStage::ActionSelection, 1, 1);
    utility_ctx.payload = Value::map([(
        "candidates",
        Value::List(vec![
            Value::map([("id", "eat".into()), ("factors", Value::map([("food", Value::Int(5))]))]),
            Value::map([("id", "sleep".into()), ("factors", Value::map([("food", Value::Int(1))]))]),
        ]),
    )]);
    submit(&mut rt, "op:util", "native:utility", &utility_ctx);
    submit(&mut rt, "op:rec", "replay:host", &recorded_ctx);
    let external_ctx = DecisionContext::new("job:ext", "agent:3", DecisionStage::ActionSelection, 1, 1);
    submit(&mut rt, "op:ext", "remote:advisor", &external_ctx);

    let text = nexus::json::encode(&Checkpoint::export_checkpoint(&rt).unwrap());
    let mut restored = fresh();
    Checkpoint::restore_checkpoint(&mut restored, &nexus::json::parse(&text).unwrap()).unwrap();
    assert_eq!(Checkpoint::state_hash(&restored), Checkpoint::state_hash(&rt));
    let mut twin = rt.clone();
    let slice = WorkBudget::single("candidate_evaluation", 10);
    for job in ["job:util", "job:rec", "job:ext"] {
        let after = restored.advance_job(job, &slice).unwrap_or_else(|e| panic!("{job}: {e:?}"));
        assert_eq!(after, twin.advance_job(job, &slice).unwrap(), "{job}");
    }
    let util = restored.get_result("job:util").unwrap();
    assert_eq!(util.proposal.get("action_type"), Some(&Value::from("eat")));
    assert_eq!(restored.get_result("job:rec").unwrap().proposal.get("action"), Some(&Value::from("wait")));
    let waiting = restored.advance_job("job:ext", &slice).unwrap();
    assert_eq!((waiting.status, waiting.reason_code.as_str()), (JobStatus::WaitingInput, "AWAITING_EXTERNAL"));
    for id in ["native:utility", "replay:host", "remote:advisor"] {
        assert_eq!(restored.provider_lifecycle(id), Some(ProviderLifecycle::Ready), "{id}");
    }
    assert!(restored.inspect().failed_providers.is_empty());

    // The outstanding request survives, and the service's answer after the restore is the job's result: the external
    // provider's state, as the restored runtime exports it, restored into the host's endpoint.
    let state = restored.export_checkpoint();
    let ext_state = state.get("body").and_then(|b| b.get("provider_states")).and_then(|p| p.get("remote:advisor")).cloned().unwrap();
    let mut endpoint = external.clone();
    endpoint.restore_state(&ext_state).unwrap();
    assert_eq!(
        endpoint.poll_outbox().map(|e| (e.schema_id, e.correlation_id)),
        Some((messages::envelope_schema(messages::BEGIN), "job:ext".to_string())),
        "the begin for job:ext is still to be sent as a canonical nexus::Envelope"
    );
    let answer = DecisionResult::completed(&external_ctx, "res:ext", ResultKind::ActionProposal, Value::map([("action", "flee".into())]));
    let env = decision_envelope(
        messages::RESULT,
        "ext:result:1",
        "session:1",
        "remote:advisor",
        "oracle:runtime",
        1,
        1,
        "job:ext",
        vec![],
        answer.to_value(),
    )
    .unwrap();
    endpoint.deliver_envelope(&env).unwrap();
    assert_eq!(endpoint.advance("job:ext", &slice).unwrap().proposal.get("action"), Some(&Value::from("flee")));
}

/// OR-R01.T4: "Partial, final, cancelled and failed results are queryable with their reason and work used."
/// (ORACLE §10, §11, §12, §25; NEXUS §8, §9, §20).
/// Exercises partial, completed (final), budget-exhausted (cooperative and overrun), cancelled (partial-then-cancelled
/// and queued-then-cancelled), and failed (provider error after partial work) jobs through `nexus::Provider::submit`,
/// `status`, `cancel`, `read_events`, and `Checkpoint` round-trip/migration.
#[test]
fn or_r01_t4_partial_final_cancelled_and_failed_jobs_report_reason_and_work_used() {
    use nexus::contract::Checkpoint;
    use nexus::{EventFilter, Observer};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    let work_of = |r: &nexus::Receipt, unit: &str| -> Option<i64> {
        r.details.get("oracle").and_then(|o| o.get("work_used")).and_then(|w| w.get(unit)).and_then(Value::as_int)
    };
    let ev_work = |e: &nexus::Event, unit: &str| -> Option<i64> {
        e.payload.get("work_used").and_then(|w| w.get(unit)).and_then(Value::as_int)
    };
    let adv_intent = |op: &str, job: &str, unit: &'static str, limit: i64| nexus::Intent {
        operation_id: op.into(),
        issuer_id: "host:test".into(),
        actor_ref: None,
        action_type: messages::ADVANCE.into(),
        schema_version: 1,
        effective_tick: None,
        expected_revisions: Default::default(),
        execution_epoch: None,
        parameters: Value::map([("job_id", job.into()), ("budget", Value::map([(unit, Value::Int(limit))]))]),
    };

    let mut rt = DecisionRuntime::new(41);
    rt.register_provider(Box::new(GoapProvider::new("native:goap", fire_actions()).unwrap())).unwrap();

    // Provider that exceeds its job budget on first advance.
    let greedy = HostCallbackProvider::new("host:greedy", &[DecisionStage::Planning], |ctx, _| {
        let mut r = DecisionResult::completed(ctx, "res:greedy", ResultKind::PlanProposal, Value::Null);
        r.work_used = BTreeMap::from([("node_expansion".into(), 5)]);
        Ok(r)
    })
    .unwrap();
    rt.register_provider(Box::new(greedy)).unwrap();

    // Provider that returns a partial result (work 2) on call 1, then fails Internal on call 2.
    let calls = Arc::new(Mutex::new(0u64));
    let calls_c = calls.clone();
    let flaky = HostCallbackProvider::new("host:flaky", &[DecisionStage::ActionSelection], move |ctx, _| {
        let mut c = calls_c.lock().unwrap();
        *c += 1;
        if *c == 1 {
            let mut r = DecisionResult::completed(ctx, "res:flaky:p1", ResultKind::Wait, Value::Null);
            r.status = JobStatus::Partial;
            r.reason_code = "SLICE_COMPLETE".into();
            r.work_used = BTreeMap::from([("candidate_evaluation".into(), 2)]);
            Ok(r)
        } else {
            Err(NexusError::new(ErrorCode::Internal, "solver crashed on slice 2"))
        }
    })
    .unwrap();
    rt.register_provider(Box::new(flaky)).unwrap();

    // 1. Partial -> Completed (final)
    submit(&mut rt, "op:final", "native:goap", &planning_job("job:final", warm(), 100));
    rt.submit(&adv_intent("op:final:adv:1", "job:final", "node_expansion", 1)).unwrap();
    let st_partial = rt.status("op:final").unwrap();
    assert_eq!(st_partial.status, Status::Running);
    assert_eq!(detail(&st_partial, "job_status").as_deref(), Some("partial"));
    assert_eq!(detail(&st_partial, "reason_code").as_deref(), Some("SLICE_COMPLETE"));
    assert_eq!(work_of(&st_partial, "node_expansion"), Some(1));

    let mut step = 1;
    while rt.status("op:final").unwrap().status != Status::Completed {
        step += 1;
        rt.submit(&adv_intent(&format!("op:final:adv:{step}"), "job:final", "node_expansion", 1)).unwrap();
        assert!(step < 50);
    }
    let st_final = rt.status("op:final").unwrap();
    assert_eq!(st_final.status, Status::Completed);
    assert_eq!(detail(&st_final, "job_status").as_deref(), Some("completed"));
    assert_eq!(detail(&st_final, "reason_code").as_deref(), Some("PLAN_FOUND"));
    let final_work = work_of(&st_final, "node_expansion").expect("final status must report work_used");
    assert!(final_work >= 2, "expected >= 2 expansions, got {final_work}");

    // 2. Cooperative budget exhaustion + hard overrun budget exhaustion
    submit(&mut rt, "op:exhaust", "native:goap", &planning_job("job:exhaust", warm(), 1));
    rt.submit(&adv_intent("op:exhaust:adv", "job:exhaust", "node_expansion", 1)).unwrap();
    let st_ex = rt.status("op:exhaust").unwrap();
    assert_eq!((st_ex.status, st_ex.code), (Status::Failed, Some(ErrorCode::WorkLimitReached)));
    assert_eq!(detail(&st_ex, "job_status").as_deref(), Some("budget_exhausted"));
    assert_eq!(detail(&st_ex, "reason_code").as_deref(), Some("BUDGET_EXHAUSTED_NO_PROOF"));
    assert_eq!(work_of(&st_ex, "node_expansion"), Some(1));

    submit(&mut rt, "op:overrun", "host:greedy", &planning_job("job:overrun", warm(), 2));
    let adv_over = rt.submit(&adv_intent("op:overrun:adv", "job:overrun", "node_expansion", 10)).unwrap();
    assert_eq!((adv_over.status, adv_over.code), (Status::Rejected, Some(ErrorCode::WorkLimitReached)));
    let st_over = rt.status("op:overrun").unwrap();
    assert_eq!((st_over.status, st_over.code), (Status::Failed, Some(ErrorCode::WorkLimitReached)));
    assert_eq!(detail(&st_over, "job_status").as_deref(), Some("budget_exhausted"));
    assert_eq!(detail(&st_over, "reason_code").as_deref(), Some("WORK_LIMIT_EXCEEDED"));
    assert_eq!(work_of(&st_over, "node_expansion"), Some(5));

    // 3. Cancelled: partial-then-cancelled (must NOT keep stale SLICE_COMPLETE reason!) and queued-then-cancelled.
    submit(&mut rt, "op:cancel_run", "native:goap", &planning_job("job:cancel_run", warm(), 100));
    rt.submit(&adv_intent("op:cancel_run:adv", "job:cancel_run", "node_expansion", 1)).unwrap();
    let c_run = rt.cancel("op:cancel_run", "OWNER_ABORTED").unwrap();
    assert_eq!(c_run.status, Status::Cancelled);
    let st_crun = rt.status("op:cancel_run").unwrap();
    assert_eq!(st_crun.status, Status::Cancelled);
    assert_eq!(detail(&st_crun, "job_status").as_deref(), Some("cancelled"));
    assert_eq!(detail(&st_crun, "reason_code").as_deref(), Some("OWNER_ABORTED"));
    assert_eq!(work_of(&st_crun, "node_expansion"), Some(1));

    let q_ctx = DecisionContext::new("job:cancel_q", "agent:1", DecisionStage::Planning, 1, 1);
    let q_intent = nexus::Intent {
        operation_id: "op:cancel_q".into(),
        issuer_id: "host:test".into(),
        actor_ref: None,
        action_type: messages::BEGIN.into(),
        schema_version: 1,
        effective_tick: None,
        expected_revisions: Default::default(),
        execution_epoch: None,
        parameters: Value::map([("provider_id", "native:goap".into()), ("context", q_ctx.to_value()), ("due_tick", Value::Int(50))]),
    };
    assert_eq!(rt.submit(&q_intent).unwrap().status, Status::Accepted);
    let c_q = rt.cancel("op:cancel_q", "QUEUE_ABORTED").unwrap();
    assert_eq!(c_q.status, Status::Cancelled);
    let st_cq = rt.status("op:cancel_q").unwrap();
    assert_eq!(st_cq.status, Status::Cancelled);
    assert_eq!(detail(&st_cq, "job_status").as_deref(), Some("cancelled"));
    assert_eq!(detail(&st_cq, "reason_code").as_deref(), Some("QUEUE_ABORTED"));
    assert_eq!(st_cq.details.get("oracle").and_then(|o| o.get("work_used")), Some(&Value::map([])));

    // 4. Failed: provider error after partial progress (reason_code must be INTERNAL, not stale SLICE_COMPLETE).
    let f_ctx = DecisionContext::new("job:flaky", "agent:1", DecisionStage::ActionSelection, 1, 1);
    submit(&mut rt, "op:flaky", "host:flaky", &f_ctx);
    rt.submit(&adv_intent("op:flaky:adv:1", "job:flaky", "candidate_evaluation", 2)).unwrap();
    assert_eq!(work_of(&rt.status("op:flaky").unwrap(), "candidate_evaluation"), Some(2));
    let adv_fail = rt.submit(&adv_intent("op:flaky:adv:2", "job:flaky", "candidate_evaluation", 2)).unwrap();
    assert_eq!((adv_fail.status, adv_fail.code), (Status::Rejected, Some(ErrorCode::Internal)));
    let st_fail = rt.status("op:flaky").unwrap();
    assert_eq!((st_fail.status, st_fail.code), (Status::Failed, Some(ErrorCode::Internal)));
    assert_eq!(detail(&st_fail, "job_status").as_deref(), Some("failed"));
    assert_eq!(detail(&st_fail, "reason_code").as_deref(), Some("INTERNAL"));
    assert_eq!(work_of(&st_fail, "candidate_evaluation"), Some(2));

    // 5. Decision journal carries work_used and reason_code for all four dispositions.
    let page = rt.read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &Observer::unrestricted("host"), 100).unwrap();
    let find_ev = |job: &str, etype: &str| {
        page.events
            .iter()
            .find(|e| e.event_type == etype && e.payload.get("job_id").and_then(Value::as_str) == Some(job))
            .unwrap_or_else(|| panic!("missing {etype} event for {job}: {:?}", page.events))
    };
    let ev_p = find_ev("job:final", "decision.partial");
    assert_eq!(ev_p.payload.get("reason_code"), Some(&Value::from("SLICE_COMPLETE")));
    assert_eq!(ev_work(ev_p, "node_expansion"), Some(1));

    let ev_c = find_ev("job:final", "decision.completed");
    assert_eq!(ev_c.payload.get("reason_code"), Some(&Value::from("PLAN_FOUND")));
    assert_eq!(ev_work(ev_c, "node_expansion"), Some(final_work));

    let ev_over = find_ev("job:overrun", "decision.budget_exhausted");
    assert_eq!(ev_over.payload.get("reason_code"), Some(&Value::from("WORK_LIMIT_EXCEEDED")));
    assert_eq!(ev_work(ev_over, "node_expansion"), Some(5));

    let ev_crun = find_ev("job:cancel_run", "decision.cancelled");
    assert_eq!(ev_crun.payload.get("reason_code"), Some(&Value::from("OWNER_ABORTED")));
    assert_eq!(ev_work(ev_crun, "node_expansion"), Some(1));

    let ev_cq = find_ev("job:cancel_q", "decision.cancelled");
    assert_eq!(ev_cq.payload.get("reason_code"), Some(&Value::from("QUEUE_ABORTED")));
    assert_eq!(ev_cq.payload.get("work_used"), Some(&Value::map([])));

    let ev_f = find_ev("job:flaky", "decision.failed");
    assert_eq!(ev_f.payload.get("reason_code"), Some(&Value::from("INTERNAL")));
    assert_eq!(ev_work(ev_f, "candidate_evaluation"), Some(2));

    // 6. Checkpoint round-trip preserves reason_code and work_used; unsupported versions rejected.
    let cp = Checkpoint::export_checkpoint(&rt).unwrap();
    let mut restored = DecisionRuntime::new(0);
    restored.register_provider(Box::new(GoapProvider::new("native:goap", fire_actions()).unwrap())).unwrap();
    Checkpoint::restore_checkpoint(&mut restored, &cp).unwrap();
    assert_eq!(detail(&restored.status("op:cancel_run").unwrap(), "reason_code").as_deref(), Some("OWNER_ABORTED"));
    assert_eq!(work_of(&restored.status("op:cancel_run").unwrap(), "node_expansion"), Some(1));
    assert_eq!(detail(&restored.status("op:flaky").unwrap(), "reason_code").as_deref(), Some("INTERNAL"));
    assert_eq!(work_of(&restored.status("op:flaky").unwrap(), "candidate_evaluation"), Some(2));
    assert_eq!(detail(&restored.status("op:overrun").unwrap(), "reason_code").as_deref(), Some("WORK_LIMIT_EXCEEDED"));
    assert_eq!(work_of(&restored.status("op:overrun").unwrap(), "node_expansion"), Some(5));

    // Unsupported checkpoint version rejected with IncompatibleVersion and zero mutation.
    let mut bad_body = cp.get("body").unwrap().as_map().unwrap().clone();
    bad_body.insert("version".into(), Value::Int(99));
    let bad_body_val = Value::Map(bad_body.into());
    let bad_cp = Value::map([("body", bad_body_val.clone()), ("checksum", nexus::json::hash(&bad_body_val).into())]);
    assert_eq!(Checkpoint::restore_checkpoint(&mut restored, &bad_cp).unwrap_err().code, ErrorCode::IncompatibleVersion);

    // Explicit v1 and v2 checkpoint migration succeeds and restores cleanly.
    for old_ver in [1i64, 2i64] {
        let legacy_body = Value::map([
            ("version", Value::Int(old_ver)),
            ("seed", Value::Int(77)),
            ("leases", Value::List(vec![])),
            ("jobs", Value::List(vec![])),
            ("accepted_result_ids", Value::List(vec![])),
            ("applied_outcomes", Value::List(vec![])),
        ]);
        let legacy_cp = Value::map([("body", legacy_body.clone()), ("checksum", nexus::json::hash(&legacy_body).into())]);
        let mut migrated = DecisionRuntime::new(0);
        Checkpoint::restore_checkpoint(&mut migrated, &legacy_cp).unwrap();
        assert_eq!(migrated.seed, 77);
    }
}
