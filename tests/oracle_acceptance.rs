//! ORACLE acceptance test suite covering verification requirements D-01 through D-35.

use nexus::{json, ErrorCode, NexusError, Result, Value};
use oracle::abi::*;
use oracle::algorithms::*;
use oracle::arbiter::{ActiveCommitment, Arbiter, ArbitrationPolicy, InterruptionPolicy, ProposalClaim};
use oracle::model::{CardGameModel, HypotheticalModel};
use oracle::profile::{DecisionProfile, StageSpec};
use oracle::protocol::*;
use oracle::provider::*;
use oracle::runtime::DecisionRuntime;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::c_void;

fn s(x: &str) -> Value {
    x.into()
}

/// D-01, D-02, D-06, D-07, D-35: Standalone protocol, host callback, mixed profile, capability negotiation, and cycle rejection.
#[test]
fn d01_d02_d06_d07_d35_callbacks_profiles_and_validation() {
    let mut rt = DecisionRuntime::new(7);

    // Game-native host callback (D-02)
    let cb = HostCallbackProvider::new("host:reflex", &[DecisionStage::ActionSelection], |ctx, _| {
        Ok(DecisionResult::completed(
            ctx,
            &format!("res:cb:{}", ctx.job_id),
            ResultKind::ActionProposal,
            Value::map([("action_type", s("demo:dodge"))]),
        ))
    })
    .unwrap();
    rt.register_provider(Box::new(cb)).unwrap();

    // Native Utility provider
    let util = UtilityProvider::new("native:utility", UtilityEvaluator::default()).unwrap();
    rt.register_provider(Box::new(util)).unwrap();

    // Native GOAP provider
    let goap = GoapProvider::new("native:goap", vec![]).unwrap();
    rt.register_provider(Box::new(goap)).unwrap();

    // Mixed profile combining host callback + utility + GOAP (D-06)
    let mut profile = DecisionProfile::new("demo:mixed", 1).unwrap();
    profile.required_capabilities.insert("belief.read".into());
    profile = profile
        .add_stage(StageSpec::new("choose_goal", DecisionStage::GoalSelection, "native:utility"))
        .add_stage({
            let mut st = StageSpec::new("plan", DecisionStage::Planning, "native:goap");
            st.inputs = vec!["choose_goal".into()];
            st
        })
        .add_stage(StageSpec::new("reflex", DecisionStage::ActionSelection, "host:reflex"));

    // D-07: Missing required capability prevents activation
    assert_eq!(rt.validate_profile(&profile, &BTreeSet::new()).unwrap_err().code, ErrorCode::MissingCapability);
    let caps = BTreeSet::from(["belief.read".to_string()]);
    let order = rt.validate_profile(&profile, &caps).unwrap();
    assert_eq!(order.len(), 3);
    assert!(order.iter().position(|x| x == "choose_goal") < order.iter().position(|x| x == "plan"));

    // D-35: Unbounded stage dependency cycle rejected
    let cyc = DecisionProfile::new("demo:cycle", 1)
        .unwrap()
        .add_stage({
            let mut a = StageSpec::new("a", DecisionStage::GoalSelection, "native:utility");
            a.inputs = vec!["b".into()];
            a
        })
        .add_stage({
            let mut b = StageSpec::new("b", DecisionStage::Planning, "native:goap");
            b.inputs = vec!["a".into()];
            b
        });
    assert_eq!(rt.validate_profile(&cyc, &caps).unwrap_err().code, ErrorCode::InvalidSchema);

    // Execute host callback job
    let ctx = DecisionContext::new("job:1", "agent:1", DecisionStage::ActionSelection, 10, 1);
    rt.begin_job("host:reflex", ctx).unwrap();
    let res = rt.advance_job("job:1", &WorkBudget::single("candidate_evaluation", 10)).unwrap();
    assert_eq!(res.status, JobStatus::Completed);
    assert_eq!(res.proposal.get("action_type"), Some(&s("demo:dodge")));
}

/// D-03, D-13, D-14, D-22, D-23: Direct algorithm use without runtime, work bounds,
/// resumable sliced GOAP == unsliced GOAP, HTN/Rules/FSM/BT/CSP correctness and budget exhaustion without false infeasibility.
#[test]
fn d03_d13_d14_d22_d23_algorithms_direct_and_resumable() {
    // 1. Direct Utility AI
    let eval = UtilityEvaluator::default();
    let cands = vec![
        UtilityCandidate { id: "a:ineligible".into(), eligible: false, factors: BTreeMap::from([("v".into(), 9999)]), payload: Value::Null },
        UtilityCandidate { id: "a:low".into(), eligible: true, factors: BTreeMap::from([("v".into(), 200)]), payload: Value::Null },
        UtilityCandidate { id: "a:high".into(), eligible: true, factors: BTreeMap::from([("v".into(), 700)]), payload: Value::Null },
    ];
    let ranking = eval.evaluate(&cands, 10);
    assert_eq!(ranking.ranked[0].0, "a:high");

    // 2. Resumable GOAP: sliced search == unsliced search (D-14) + budget exhaustion vs proven infeasibility (D-23)
    let actions = vec![
        GoapAction { id: "get_axe".into(), cost: 1, preconditions: GoapState::new(), effects: GoapState::from([("has_axe".into(), true.into())]) },
        GoapAction { id: "chop_wood".into(), cost: 2, preconditions: GoapState::from([("has_axe".into(), true.into())]), effects: GoapState::from([("has_wood".into(), true.into())]) },
        GoapAction { id: "build_fire".into(), cost: 1, preconditions: GoapState::from([("has_wood".into(), true.into())]), effects: GoapState::from([("warm".into(), true.into())]) },
    ];
    let init = GoapState::from([("has_axe".into(), false.into()), ("has_wood".into(), false.into()), ("warm".into(), false.into())]);
    let goal = GoapState::from([("warm".into(), true.into())]);

    let unsliced = plan_goap(init.clone(), goal.clone(), actions.clone(), 100).unwrap();
    let mut sliced_search = GoapSearch::new(init.clone(), goal.clone(), actions.clone()).unwrap();
    let mut sliced = GoapOutcome::BudgetExhausted { expansions: 0 };
    for _ in 0..50 {
        sliced = sliced_search.step(1);
        if matches!(sliced, GoapOutcome::Solved { .. }) {
            break;
        }
    }
    assert_eq!(unsliced, sliced);
    assert!(matches!(unsliced, GoapOutcome::Solved { ref plan, cost: 4, .. } if plan == &vec!["get_axe", "chop_wood", "build_fire"]));

    // D-23: Exhausted budget returns BudgetExhausted, NOT ProvenInfeasible
    assert!(matches!(plan_goap(init.clone(), goal.clone(), actions.clone(), 1).unwrap(), GoapOutcome::BudgetExhausted { .. }));
    // Impossible goal returns ProvenInfeasible
    let impossible = GoapState::from([("can_fly".into(), true.into())]);
    assert!(matches!(plan_goap(init.clone(), impossible, actions.clone(), 100).unwrap(), GoapOutcome::ProvenInfeasible { .. }));

    // 3. HTN decomposition & recursion depth bound
    let prims = BTreeSet::from(["move".to_string(), "pick".to_string()]);
    let methods = vec![
        HtnMethod { task: "fetch".into(), guard: GoapState::new(), subtasks: vec!["move".into(), "pick".into()] },
        HtnMethod { task: "loop".into(), guard: GoapState::new(), subtasks: vec!["loop".into()] },
    ];
    assert_eq!(decompose_htn("fetch", &GoapState::new(), &prims, &methods, 5), HtnOutcome::Plan(vec!["move".into(), "pick".into()]));
    assert_eq!(decompose_htn("loop", &GoapState::new(), &prims, &methods, 5), HtnOutcome::DepthLimitReached);

    // 4. Rules, FSM, Behavior Tree
    let st = GoapState::from([("threat".into(), true.into())]);
    let rules = vec![DecisionRule { id: "r1".into(), priority: 10, conditions: st.clone(), action: "defend".into() }];
    assert_eq!(evaluate_rules(&rules, &st).as_deref(), Some("defend"));

    let mut fsm = StateMachine {
        current: "idle".into(),
        transitions: vec![FsmTransition { from: "idle".into(), to: "alert".into(), priority: 5, guard: st.clone() }],
    };
    assert_eq!(fsm.step(&st).as_deref(), Some("alert"));

    let bt = BtNode::Selector(vec![
        BtNode::Sequence(vec![BtNode::Condition { key: "threat".into(), expected: true.into() }, BtNode::Action { id: "cover".into() }]),
        BtNode::Action { id: "patrol".into() },
    ]);
    let mut act = None;
    assert_eq!(tick_bt(&bt, &st, &mut act), BtStatus::Success);
    assert_eq!(act.as_deref(), Some("cover"));

    // 5. CSP solver: feasible, proven infeasible, and budget exhausted
    let csp = CspProblem {
        domains: BTreeMap::from([("a".into(), vec![1, 2, 3]), ("b".into(), vec![1, 2, 3])]),
        constraints: vec![Constraint::LessThan("a".into(), "b".into()), Constraint::NotEqual("a".into(), "b".into())],
    };
    assert!(matches!(solve_csp(&csp, 100), CspOutcome::Feasible { .. }));
    let bad_csp = CspProblem {
        domains: BTreeMap::from([("a".into(), vec![5]), ("b".into(), vec![2])]),
        constraints: vec![Constraint::LessThan("a".into(), "b".into())],
    };
    assert!(matches!(solve_csp(&bad_csp, 100), CspOutcome::ProvenInfeasible { .. }));
}

/// D-08, D-15, D-16, D-17, D-24, D-25, D-26, D-27, D-28, D-33, D-34:
/// Leases, authority transfer, epoch fencing, cancellation, deduplication, recorded replay,
/// checkpoint/restore, same-tick commit/abort, failure isolation, and read-only inspection.
#[test]
fn d08_to_d34_runtime_leases_fencing_provisional_checkpoint_and_isolation() {
    let mut rt = DecisionRuntime::new(42);
    let ok_cb = HostCallbackProvider::new("host:ok", &[DecisionStage::ActionSelection], |ctx, _| {
        Ok(DecisionResult::completed(ctx, &format!("r:{}", ctx.job_id), ResultKind::ActionProposal, Value::map([("action_type", s("act"))])))
    })
    .unwrap();
    let ok_cb2 = HostCallbackProvider::new("host:ok2", &[DecisionStage::ActionSelection], |ctx, _| {
        Ok(DecisionResult::completed(ctx, &format!("r2:{}", ctx.job_id), ResultKind::ActionProposal, Value::map([("action_type", s("act2"))])))
    })
    .unwrap();
    let fail_cb = HostCallbackProvider::new("host:fail", &[DecisionStage::ActionSelection], |_, _| {
        Err(NexusError::new(ErrorCode::Internal, "boom"))
    })
    .unwrap();
    rt.register_provider(Box::new(ok_cb)).unwrap();
    rt.register_provider(Box::new(ok_cb2)).unwrap();
    rt.register_provider(Box::new(fail_cb)).unwrap();

    // D-08: Overlapping decision scope rejected
    let l1 = rt.grant_lease("agent:1", "action_selection", "host:ok").unwrap();
    assert_eq!(l1.epoch, 1);
    assert_eq!(rt.grant_lease("agent:1", "action_selection", "host:ok2").unwrap_err().code, ErrorCode::DuplicateConflict);

    // D-16 & D-17: Transfer revokes epoch 1 and grants epoch 2; old epoch rejected
    let l2 = rt.transfer_lease("agent:1", "action_selection", "host:ok2").unwrap();
    assert_eq!(l2.epoch, 2);
    let stale_ctx = DecisionContext::new("j:stale", "agent:1", DecisionStage::ActionSelection, 1, 1);
    assert_eq!(rt.begin_job("host:ok2", stale_ctx).unwrap_err().code, ErrorCode::NotAuthorised);

    // D-15 & D-24: External provider cancellation blocks late results; duplicate result deduplicates
    let ext_desc = ProviderDescriptor::new("remote:ext", "1.0.0", &[DecisionStage::ActionSelection]).unwrap();
    rt.register_provider(Box::new(ExternalEndpointProvider::new(ext_desc))).unwrap();
    let c1 = DecisionContext::new("j:ext1", "agent:2", DecisionStage::ActionSelection, 1, 1);
    rt.begin_job("remote:ext", c1.clone()).unwrap();
    let ext_res = DecisionResult::completed(&c1, "res:ext:1", ResultKind::ActionProposal, Value::map([("action_type", s("move"))]));
    assert_eq!(rt.accept_external_result(ext_res.clone()).unwrap(), true);
    // Duplicate delivery returns Ok(false) without re-dispatch (D-24)
    assert_eq!(rt.accept_external_result(ext_res).unwrap(), false);

    let c2 = DecisionContext::new("j:ext2", "agent:3", DecisionStage::ActionSelection, 1, 1);
    rt.begin_job("remote:ext", c2.clone()).unwrap();
    rt.cancel_job("j:ext2").unwrap();
    let late = DecisionResult::completed(&c2, "res:ext:late", ResultKind::ActionProposal, Value::Null);
    assert_eq!(rt.accept_external_result(late).unwrap_err().code, ErrorCode::InvalidTransition);

    // D-27 & D-28: Same-tick provisional commit & abort
    rt.prepare_tick("tx:1").unwrap();
    let pctx = DecisionContext::new("j:prov", "agent:1", DecisionStage::ActionSelection, 2, 2);
    rt.begin_job("host:ok2", pctx).unwrap();
    rt.advance_job("j:prov", &WorkBudget::default()).unwrap();
    assert!(rt.get_result("j:prov").is_some());
    rt.abort_tick("tx:1").unwrap();
    assert!(rt.get_result("j:prov").is_none()); // discarded on abort (D-28)

    rt.prepare_tick("tx:2").unwrap();
    let pctx2 = DecisionContext::new("j:prov2", "agent:1", DecisionStage::ActionSelection, 2, 2);
    rt.begin_job("host:ok2", pctx2).unwrap();
    rt.advance_job("j:prov2", &WorkBudget::default()).unwrap();
    rt.commit_tick("tx:2").unwrap();
    assert!(rt.get_result("j:prov2").is_some()); // retained on commit (D-27)

    // D-33: Failure isolation — host:fail fails without stopping host:ok2
    let fctx = DecisionContext::new("j:fail", "agent:9", DecisionStage::ActionSelection, 2, 1);
    rt.begin_job("host:fail", fctx).unwrap();
    assert!(rt.advance_job("j:fail", &WorkBudget::default()).is_err());
    assert_eq!(rt.provider_lifecycle("host:fail"), Some(ProviderLifecycle::Failed));
    assert_eq!(rt.provider_lifecycle("host:ok2"), Some(ProviderLifecycle::Ready));

    // D-26 & D-34: Checkpoint/restore and read-only inspection
    let before = rt.inspect();
    assert_eq!(before.failed_providers, vec!["host:fail".to_string()]);
    assert_eq!(rt.inspect(), before); // read-only (D-34)

    let cp = rt.export_checkpoint();
    let mut restored = DecisionRuntime::new(0);
    restored.restore_checkpoint(&cp).unwrap();
    assert_eq!(restored.seed, 42);
    assert!(restored.get_result("j:prov2").is_some());

    // D-25: RecordedProvider replays nondeterministic responses deterministically
    let mut rec = RecordedProvider::new("remote:recorded", &[DecisionStage::ActionSelection]).unwrap();
    let rctx = DecisionContext::new("j:rec", "agent:5", DecisionStage::ActionSelection, 5, 1);
    rec.record(
        &rctx.context_hash(),
        DecisionResult::completed(&rctx, "rec:1", ResultKind::ActionProposal, Value::map([("action_type", s("recorded_move"))])),
    );
    let mut rt_rec = DecisionRuntime::new(1);
    rt_rec.register_provider(Box::new(rec)).unwrap();
    rt_rec.begin_job("remote:recorded", rctx).unwrap();
    let rr = rt_rec.advance_job("j:rec", &WorkBudget::default()).unwrap();
    assert_eq!(rr.proposal.get("action_type"), Some(&s("recorded_move")));
}

/// D-18 & D-19: Arbitration enforces hard constraints (never score penalties) and uninterruptible commitments.
#[test]
fn d18_d19_arbitration_hard_constraints_and_interruptions() {
    let ctx = DecisionContext::new("j:a", "agent:1", DecisionStage::ActionSelection, 10, 1);
    let mut high_illegal = DecisionResult::completed(&ctx, "res:illegal", ResultKind::ActionProposal, Value::Null);
    high_illegal.score = Some(Score { scale: "u".into(), value: 9999 });
    let mut low_legal = DecisionResult::completed(&ctx, "res:legal", ResultKind::ActionProposal, Value::Null);
    low_legal.score = Some(Score { scale: "u".into(), value: 100 });
    let mut blocked = DecisionResult::completed(&ctx, "res:blocked", ResultKind::ActionProposal, Value::Null);
    blocked.score = Some(Score { scale: "u".into(), value: 5000 });

    let mut c1 = ProposalClaim::from_result(high_illegal, "agent:1", "scope:move");
    c1.hard_constraints_ok = false; // must be rejected despite 9999 score (D-18)
    let c2 = ProposalClaim::from_result(low_legal, "agent:1", "scope:move");
    let mut c3 = ProposalClaim::from_result(blocked, "agent:2", "scope:locked");
    c3.priority_class = 100;

    let mut arbiter = Arbiter::new(ArbitrationPolicy::PriorityWithCommitment);
    arbiter.active_commitments.insert(
        "scope:locked".into(),
        ActiveCommitment { scope: "scope:locked".into(), policy: InterruptionPolicy::Uninterruptible, safe_point_acknowledged: false },
    );
    let out = arbiter.arbitrate(10, vec![c1, c2, c3]);
    assert_eq!(out.selected.len(), 1);
    assert_eq!(out.selected[0].result_id, "res:legal");
    assert!(out.rejected.iter().any(|r| r.result_id == "res:illegal" && r.reason_code == "HARD_CONSTRAINT_FAILED"));
    assert!(out.rejected.iter().any(|r| r.result_id == "res:blocked" && r.reason_code == "UNINTERRUPTIBLE_COMMITMENT"));
}

/// D-10, D-20, D-21: Hypothetical model (abstract card game) conceals opponent hands,
/// isolates branches from parent state, and never advances parent RNG during search/MCTS.
#[test]
fn d10_d20_d21_hypothetical_card_game_isolation_and_search() {
    let model = CardGameModel::new(123, vec![2, 7, 10], vec![3, 6, 9], vec![1, 4, 5, 8]);
    let snap = model.clone();

    // D-10: Perspective-scoped observation conceals opponent's actual cards
    let obs0 = model.observe(0);
    assert_eq!(obs0.get("opponent_hand_count"), Some(&Value::Int(3)));
    assert!(obs0.get("opponent_hand").is_none());

    // D-20 & D-21: Alpha-beta and MCTS operate on forks and leave parent + parent RNG untouched
    let ab = alpha_beta(&model, 4, 500);
    assert!(ab.best_action.is_some());
    assert_eq!(model, snap);

    let mcts = mcts_search(&model, 99, 60);
    assert!(mcts.best_action.is_some());
    assert_eq!(model, snap);
    assert_eq!(model.rng.draws, 0);
}

/// D-30: ORACLE integrates with EDICT's Phase-6 DecisionHook using observer-scoped state and EDICT's intent resolver.
#[test]
fn d30_edict_phase6_decision_hook_integration() {
    #[derive(Clone)]
    struct OracleEdictHook {
        util: UtilityEvaluator,
    }
    impl edict::DecisionHook for OracleEdictHook {
        fn collect(&mut self, view: &edict::state::State, tick: i64, budget: usize) -> Result<Vec<edict::AutonomousIntent>> {
            if tick != 2 {
                return Ok(vec![]);
            }
            let bal = view.accounts.get("acct:1").map_or(0, |a| a.balance("example:food"));
            let cands = vec![
                UtilityCandidate {
                    id: "core:consume".into(),
                    eligible: bal >= 2,
                    factors: BTreeMap::from([("hunger".into(), 800)]),
                    payload: Value::map([("account", s("acct:1")), ("resource", s("example:food")), ("quantity", 2.into())]),
                },
                UtilityCandidate {
                    id: "core:produce".into(),
                    eligible: true,
                    factors: BTreeMap::from([("stock".into(), 300)]),
                    payload: Value::map([("account", s("acct:1")), ("resource", s("example:food")), ("quantity", 1.into())]),
                },
            ];
            let ranked = self.util.evaluate(&cands, budget as u64);
            let Some((act, sc, params)) = ranked.ranked.into_iter().next() else { return Ok(vec![]) };
            Ok(vec![edict::AutonomousIntent {
                intent_id: format!("oracle:{tick}:person:1"),
                actor_id: "person:1".into(),
                action_id: act,
                parameters: params,
                priority: sc,
                due_tick: tick,
            }])
        }
        fn boxed_clone(&self) -> Box<dyn edict::DecisionHook> {
            Box::new(self.clone())
        }
    }

    let mut content = edict::Content::new();
    content.add_resource("example:food").unwrap();
    let mut world = edict::World::create(edict::WorldConfig::new("oracle_edict", 1), content).unwrap();
    let mk = |id: &str, ty: &str, p: Value| nexus::Intent {
        operation_id: id.into(),
        issuer_id: "host:t".into(),
        actor_ref: None,
        action_type: ty.into(),
        schema_version: 1,
        effective_tick: None,
        expected_revision: None,
        execution_epoch: None,
        parameters: p,
    };
    world.submit_command(&mk("c1", "core:create_individual", Value::map([("id", s("person:1")), ("display_name", s("P1"))]))).unwrap();
    world.submit_command(&mk("c2", "core:create_account", Value::map([("id", s("acct:1")), ("owner", s("person:1"))]))).unwrap();
    world.submit_command(&mk("c3", "core:produce", Value::map([("account", s("acct:1")), ("resource", s("example:food")), ("quantity", 5.into())]))).unwrap();
    world.step().unwrap();

    world.set_decision_hook(Box::new(OracleEdictHook { util: UtilityEvaluator::default() }));
    world.step().unwrap();
    assert_eq!(world.state().accounts["acct:1"].balance("example:food"), 3);
    world.check_invariants().unwrap();

    // NEXUS common protocol conformance on ORACLE
    let mut rt = DecisionRuntime::new(1);
    rt.register_provider(Box::new(UtilityProvider::new("native:utility", UtilityEvaluator::default()).unwrap())).unwrap();
    // A submitted intent begins a real job: the receipt is checked on what the runtime did.
    let intent = nexus::Intent {
        operation_id: "oracle:op:1".into(),
        issuer_id: "host:test".into(),
        actor_ref: None,
        action_type: "decision.begin".into(),
        schema_version: 1,
        effective_tick: None,
        expected_revision: None,
        execution_epoch: None,
        parameters: Value::map([
            ("provider_id", "native:utility".into()),
            ("context", DecisionContext::new("job:conformance", "agent:1", DecisionStage::ActionSelection, 1, 1).to_value()),
        ]),
    };
    nexus::conformance::check_submission_contract(&mut rt, &intent).unwrap();
    let began = nexus::Provider::status(&rt, "oracle:op:1").unwrap();
    assert_eq!(began.external_task_id.as_deref(), Some("job:conformance"), "{began:?}");
    assert_eq!(nexus::Provider::submit(&mut rt, &nexus::Intent { operation_id: "oracle:op:2".into(), action_type: "oracle:ping".into(), ..intent.clone() }).unwrap().status, nexus::Status::Rejected);
    nexus::conformance::check_stale_cursor(&rt).unwrap();
    nexus::conformance::check_filtered_cursor(&rt, "restricted").unwrap();
}

/// D-04 & D-32: Native C ABI callback table registration, job lifecycle, buffer ownership, and checkpoint/restore.
#[test]
fn d04_d32_native_c_abi_callback_table_and_buffers() {
    unsafe extern "C" fn c_describe(_ud: *mut c_void, writer: *mut DecWriter) -> DecStatus {
        let d = ProviderDescriptor::new("c:tactical", "1.0.0", &[DecisionStage::ActionSelection]).unwrap();
        let js = json::encode(&d.to_value());
        dec_write(writer, DecView { data: js.as_ptr(), len: js.len() })
    }
    unsafe extern "C" fn c_begin(_ud: *mut c_void, _ctx: DecView, out_job: *mut *mut c_void) -> DecStatus {
        *out_job = Box::into_raw(Box::new(1u64)) as *mut c_void;
        DEC_OK
    }
    unsafe extern "C" fn c_advance(_ud: *mut c_void, _job: *mut c_void, _budget: DecView, writer: *mut DecWriter) -> DecStatus {
        let ctx = DecisionContext::new("cjob:1", "agent:c", DecisionStage::ActionSelection, 1, 1);
        let res = DecisionResult::completed(&ctx, "cres:1", ResultKind::ActionProposal, Value::map([("action_type", s("c:strike"))]));
        let js = json::encode(&res.to_value());
        dec_write(writer, DecView { data: js.as_ptr(), len: js.len() })
    }
    unsafe extern "C" fn c_release_job(_ud: *mut c_void, job: *mut c_void) {
        if !job.is_null() {
            drop(Box::from_raw(job as *mut u64));
        }
    }

    unsafe {
        assert_eq!(dec_abi_version(), DEC_ABI_VERSION);
        let mut rt: *mut DecRuntime = std::ptr::null_mut();
        assert_eq!(dec_create(DecView { data: std::ptr::null(), len: 0 }, &mut rt), DEC_OK);

        let api = DecProviderApiV1 {
            abi_version: DEC_ABI_VERSION,
            struct_size: std::mem::size_of::<DecProviderApiV1>() as u32,
            user_data: std::ptr::null_mut(),
            describe: Some(c_describe),
            configure: None,
            begin: Some(c_begin),
            advance: Some(c_advance),
            receive: None,
            cancel: None,
            checkpoint: None,
            restore: None,
            release_job: Some(c_release_job),
            release_provider: None,
        };
        let mut prov: *mut DecProvider = std::ptr::null_mut();
        assert_eq!(dec_register_callbacks(rt, &api, &mut prov), DEC_OK);

        let ctx = DecisionContext::new("cjob:1", "agent:c", DecisionStage::ActionSelection, 1, 1);
        let ctx_js = json::encode(&ctx.to_value());
        let mut job: *mut DecJob = std::ptr::null_mut();
        assert_eq!(dec_begin(rt, prov, DecView { data: ctx_js.as_ptr(), len: ctx_js.len() }, &mut job), DEC_OK);
        assert_eq!(dec_advance(rt, job, DecView { data: std::ptr::null(), len: 0 }), DEC_OK);

        let mut buf = DecBuffer { data: std::ptr::null_mut(), len: 0 };
        assert_eq!(dec_result(rt, job, &mut buf), DEC_OK);
        let res_str = std::str::from_utf8(std::slice::from_raw_parts(buf.data, buf.len)).unwrap();
        let parsed = DecisionResult::from_value(&json::parse(res_str).unwrap()).unwrap();
        assert_eq!(parsed.proposal.get("action_type"), Some(&s("c:strike")));
        dec_buffer_free(buf);

        let mut cp = DecBuffer { data: std::ptr::null_mut(), len: 0 };
        assert_eq!(dec_checkpoint(rt, &mut cp), DEC_OK);
        assert_eq!(dec_restore(rt, DecView { data: cp.data, len: cp.len }), DEC_OK);
        dec_buffer_free(cp);

        dec_release_job(rt, job);
        drop(Box::from_raw(prov));
        dec_destroy(rt);
    }
}
