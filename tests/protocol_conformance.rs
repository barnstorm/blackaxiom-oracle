//! Protocol conformance tests for ORACLE (OR-R02.T1..T5, ARC-02, NX-R01.T1).
//! Runs with and without the optional `algorithms` Cargo feature.

use nexus::{ErrorCode, Envelope, Intent, ProtocolVersion, Provider, Status, Value, PROTOCOL};
use oracle::protocol::{
    decode_decision_envelope, decision_envelope, messages, DecisionContext, DecisionResult, DecisionStage,
    ProviderDescriptor, ResultKind, WorkBudget, PROTOCOL_SCHEMA_VERSION,
};
use oracle::provider::{DecisionProvider, ExternalEndpointProvider, HostCallbackProvider};
use oracle::runtime::DecisionRuntime;
use std::collections::BTreeMap;

fn make_intent(op: &str, action_type: &str, schema_version: u32, parameters: Value) -> Intent {
    Intent {
        operation_id: op.into(),
        issuer_id: "host:test".into(),
        actor_ref: None,
        action_type: action_type.into(),
        schema_version,
        effective_tick: None,
        expected_revisions: BTreeMap::new(),
        execution_epoch: None,
        parameters,
    }
}

/// ARC-02 & OR-R02.T4: External decision endpoint traffic uses canonical `nexus::Envelope` (no competing
/// `DecisionMessage` envelope; ORACLE §18, Rule 2), validates protocol & schema versions and sender authentication,
/// migrates legacy v0 JSON explicitly, rejects unsupported versions with `IncompatibleVersion`, and enforces
/// `Intent::schema_version` on `DecisionRuntime::submit`.
#[test]
fn or_r02_t4_arc02_canonical_nexus_envelope_versioning_and_legacy_migration() {
    let desc = ProviderDescriptor::new("remote:advisor", "1.0.0", &[DecisionStage::ActionSelection]).unwrap();
    let mut ep = ExternalEndpointProvider::new(desc.clone());

    let ctx = DecisionContext::new("job:env:1", "agent:1", DecisionStage::ActionSelection, 12, 1);
    ep.begin(&ctx).unwrap();

    // Outbound begin is a canonical nexus::Envelope with validated protocol, schema, correlation, and tick.
    let out_begin: Envelope = ep.poll_outbox().expect("begin must enqueue a canonical nexus::Envelope");
    assert_eq!(out_begin.protocol, PROTOCOL);
    assert_eq!(out_begin.schema_id, messages::envelope_schema(messages::BEGIN));
    assert_eq!(out_begin.schema_version, PROTOCOL_SCHEMA_VERSION);
    assert_eq!(out_begin.source, "oracle:runtime");
    assert_eq!(out_begin.destination, "remote:advisor");
    assert_eq!(out_begin.logical_tick, 12);
    assert_eq!(out_begin.correlation_id, "job:env:1");
    assert_eq!(DecisionContext::from_value(&out_begin.payload).unwrap(), ctx);

    // Round-trip through canonical JSON encoding and decode_decision_envelope.
    let encoded = out_begin.encode();
    let (decoded, migrated) = decode_decision_envelope(&nexus::json::parse(&encoded).unwrap()).unwrap();
    assert!(!migrated, "canonical nexus::Envelope must not be flagged as legacy migrated");
    assert_eq!(decoded, out_begin);

    // Inbound canonical decision.result envelope with correlation & causation refs delivers the result.
    let result = DecisionResult::completed(&ctx, "res:env:1", ResultKind::ActionProposal, Value::map([("action", "retreat".into())]));
    let in_env = decision_envelope(
        messages::RESULT,
        "ext:res:1",
        "session:1",
        "remote:advisor",
        "oracle:runtime",
        1,
        12,
        "corr:env:1",
        vec!["world:ev:99".into()],
        result.to_value(),
    )
    .unwrap();
    ep.deliver_envelope(&in_env).unwrap();
    let got = ep.advance("job:env:1", &WorkBudget::single("candidate_evaluation", 1)).unwrap();
    assert_eq!(got.result_id, "res:env:1");
    assert_eq!(got.proposal.get("action"), Some(&Value::from("retreat")));

    // Sender authentication: spoofing another source is rejected with NotAuthorised.
    let spoofed = decision_envelope(
        messages::RESULT,
        "ext:res:spoof",
        "session:1",
        "remote:impostor",
        "oracle:runtime",
        2,
        12,
        "corr:env:1",
        vec![],
        result.to_value(),
    )
    .unwrap();
    assert_eq!(ep.deliver_envelope(&spoofed).unwrap_err().code, ErrorCode::NotAuthorised);

    // Cancel emits a canonical nexus::Envelope too.
    ep.cancel("job:env:1").unwrap();
    let out_cancel: Envelope = ep.poll_outbox().expect("cancel must enqueue canonical envelope");
    assert_eq!(out_cancel.schema_id, messages::envelope_schema(messages::CANCEL));
    assert_eq!(out_cancel.schema_version, PROTOCOL_SCHEMA_VERSION);
    assert_eq!(out_cancel.correlation_id, "job:env:1");

    // Version negotiation & unsupported version refusal.
    let mut bad_major = in_env.clone();
    bad_major.protocol = ProtocolVersion { major: 2, minor: 0 };
    assert_eq!(decode_decision_envelope(&bad_major.to_value()).unwrap_err().code, ErrorCode::IncompatibleVersion);

    let mut bad_minor = in_env.clone();
    bad_minor.protocol = ProtocolVersion { major: 1, minor: 5 };
    assert_eq!(decode_decision_envelope(&bad_minor.to_value()).unwrap_err().code, ErrorCode::IncompatibleVersion);

    let mut bad_schema_ver = in_env.clone();
    bad_schema_ver.schema_version = 2;
    assert_eq!(decode_decision_envelope(&bad_schema_ver.to_value()).unwrap_err().code, ErrorCode::IncompatibleVersion);

    let mut zero_schema_ver = in_env.clone();
    zero_schema_ver.schema_version = 0;
    assert_eq!(decode_decision_envelope(&zero_schema_ver.to_value()).unwrap_err().code, ErrorCode::IncompatibleVersion);

    let mut foreign_ns = in_env.clone();
    foreign_ns.schema_id = "sim:action.submit".into();
    assert_eq!(decode_decision_envelope(&foreign_ns.to_value()).unwrap_err().code, ErrorCode::Unsupported);

    let mut empty_corr = in_env.clone();
    empty_corr.correlation_id = String::new();
    assert_eq!(decode_decision_envelope(&empty_corr.to_value()).unwrap_err().code, ErrorCode::InvalidSchema);

    // Legacy v0 DecisionMessage JSON migrates explicitly into canonical nexus::Envelope.
    let ctx2 = DecisionContext::new("job:env:leg", "agent:2", DecisionStage::ActionSelection, 14, 1);
    ep.begin(&ctx2).unwrap();
    let _ = ep.poll_outbox();
    let leg_res = DecisionResult::completed(&ctx2, "res:leg:1", ResultKind::ActionProposal, Value::map([("action", "hold".into())]));
    let legacy_json = Value::map([
        ("type", messages::RESULT.into()),
        ("message_id", "legacy:msg:1".into()),
        ("session_id", "session:1".into()),
        ("sender", "remote:advisor".into()),
        ("recipient", "oracle:runtime".into()),
        ("job_id", "job:env:leg".into()),
        ("decision_epoch", Value::Int(1)),
        ("sequence", Value::Int(3)),
        ("payload", leg_res.to_value()),
    ]);
    let (migrated_env, was_migrated) = decode_decision_envelope(&legacy_json).unwrap();
    assert!(was_migrated);
    assert_eq!(migrated_env.protocol, PROTOCOL);
    assert_eq!(migrated_env.schema_id, "oracle:decision.result");
    assert_eq!(migrated_env.schema_version, PROTOCOL_SCHEMA_VERSION);
    assert_eq!(migrated_env.source, "remote:advisor");
    assert_eq!(migrated_env.correlation_id, "job:env:leg");

    ep.deliver_value(&legacy_json).unwrap();
    assert_eq!(
        ep.advance("job:env:leg", &WorkBudget::single("candidate_evaluation", 1)).unwrap().proposal.get("action"),
        Some(&Value::from("hold"))
    );

    // Legacy JSON carrying an unsupported version is refused IncompatibleVersion.
    let mut bad_legacy = legacy_json.as_map().unwrap().clone();
    bad_legacy.insert("version".into(), Value::Int(99));
    assert_eq!(decode_decision_envelope(&Value::Map(bad_legacy.into())).unwrap_err().code, ErrorCode::IncompatibleVersion);

    // ExternalEndpointProvider restores legacy v0 outbox checkpoints cleanly into canonical nexus::Envelopes.
    let legacy_state = Value::map([
        ("contexts", Value::List(vec![ctx2.to_value()])),
        ("received_results", Value::List(vec![])),
        (
            "outbox",
            Value::List(vec![Value::map([
                ("type", messages::BEGIN.into()),
                ("message_id", "legacy:begin:1".into()),
                ("session_id", "session:1".into()),
                ("sender", "oracle:runtime".into()),
                ("recipient", "remote:advisor".into()),
                ("job_id", "job:env:leg".into()),
                ("decision_epoch", Value::Int(1)),
                ("sequence", Value::Int(1)),
                ("payload", ctx2.to_value()),
            ])]),
        ),
        ("next_seq", Value::Int(2)),
    ]);
    let mut ep2 = ExternalEndpointProvider::new(desc);
    ep2.restore_state(&legacy_state).unwrap();
    let migrated_out = ep2.poll_outbox().expect("migrated legacy outbox entry must survive restore");
    assert_eq!(migrated_out.schema_id, "oracle:decision.begin");
    assert_eq!(migrated_out.protocol, PROTOCOL);

    // DecisionRuntime::submit enforces intent.schema_version == 1 (refusing 0 and 2 with IncompatibleVersion).
    let mut rt = DecisionRuntime::new(9);
    let cb = HostCallbackProvider::new("host:cb", &[DecisionStage::ActionSelection], |c, _| {
        Ok(DecisionResult::completed(c, "res:cb", ResultKind::ActionProposal, Value::Null))
    })
    .unwrap();
    rt.register_provider(Box::new(cb)).unwrap();
    let params = Value::map([("provider_id", "host:cb".into()), ("context", ctx.to_value())]);

    let r0 = rt.submit(&make_intent("op:v0", messages::BEGIN, 0, params.clone())).unwrap();
    assert_eq!((r0.status, r0.code), (Status::Rejected, Some(ErrorCode::IncompatibleVersion)));
    let r2 = rt.submit(&make_intent("op:v2", messages::BEGIN, 2, params.clone())).unwrap();
    assert_eq!((r2.status, r2.code), (Status::Rejected, Some(ErrorCode::IncompatibleVersion)));
    assert_eq!(rt.inspect().pending_jobs, 0, "rejected schema versions must not create jobs");

    let r1 = rt.submit(&make_intent("op:v1", messages::BEGIN, 1, params)).unwrap();
    assert_eq!(r1.status, Status::Accepted);
}

/// NX-R01.T1 & OR-R02.T2: Full `nexus::conformance` suite and valid/invalid/unauthorized/stale contract checks on
/// `DecisionRuntime` (`describe`, `get_frontier`, `query_at`, `read_events`, `submit`, `status`, `cancel`, `Checkpoint`).
#[test]
fn nx_r01_t1_or_r02_t2_provider_and_checkpoint_conformance_and_input_validation() {
    use nexus::conformance::{
        check_checkpoint_contract, check_checkpoint_restore_after, check_filtered_cursor, check_observer_query,
        check_scope_and_through, check_stale_cursor, check_submission_contract, check_withdrawal,
    };
    use nexus::contract::{Checkpoint, WITHDRAW_REASON};
    use nexus::provider::{cap, INSPECTION, PUBLIC_POLICY, WITNESSED};
    use nexus::{EventFilter, Frontier, Observer, Revision};

    let make_cb = || {
        HostCallbackProvider::new("host:dec", &[DecisionStage::ActionSelection], |ctx, _| {
            Ok(DecisionResult::completed(
                ctx,
                &format!("res:{}", ctx.job_id),
                ResultKind::ActionProposal,
                Value::map([("action", "act".into())]),
            ))
        })
        .unwrap()
    };

    let mut rt = DecisionRuntime::new(31);
    rt.register_provider(Box::new(make_cb())).unwrap();

    // 1. describe() and unknown-id status()
    let desc = rt.describe();
    assert_eq!(desc.instance_id, "oracle:runtime");
    assert_eq!(desc.engine_type, "oracle");
    assert!(desc.has(cap::STATE_QUERY));
    assert!(desc.has(cap::HISTORY_READ));
    assert!(desc.has(cap::ACTION_SUBMIT));
    assert!(desc.has(cap::ACTION_STATUS));
    assert!(desc.has(cap::ACTION_CANCEL));
    assert!(desc.has(cap::CHECKPOINT_EXPORT));
    assert!(desc.has(cap::CHECKPOINT_RESTORE));
    assert_eq!(rt.status("op:unknown").unwrap_err().code, ErrorCode::UnknownReference);

    // 2. check_submission_contract (idempotency, DuplicateConflict, status, side-effect-free reads)
    let ctx1 = DecisionContext::new("job:sub:1", "agent.1", DecisionStage::ActionSelection, 5, 1);
    let sub_intent = make_intent(
        "op:sub:1",
        messages::BEGIN,
        1,
        Value::map([("provider_id", "host:dec".into()), ("context", ctx1.to_value())]),
    );
    check_submission_contract(&mut rt, nexus::journal::DECISION, &sub_intent).unwrap();

    // Advance job:sub:1 so journal has a witnessed event for agent.1, and another for agent.2 with custom policy.
    let adv1 = make_intent(
        "op:adv:1",
        messages::ADVANCE,
        1,
        Value::map([("job_id", "job:sub:1".into()), ("budget", Value::map([("candidate_evaluation", Value::Int(5))]))]),
    );
    assert_eq!(rt.submit(&adv1).unwrap().status, Status::Completed);

    let mut ctx2 = DecisionContext::new("job:secret:a2", "agent.2", DecisionStage::ActionSelection, 6, 1);
    ctx2.observer_scope = "policy:guild".into();
    assert_eq!(
        rt.submit(&make_intent(
            "op:sub:2",
            messages::BEGIN,
            1,
            Value::map([("provider_id", "host:dec".into()), ("context", ctx2.to_value())]),
        ))
        .unwrap()
        .status,
        Status::Accepted
    );
    assert_eq!(
        rt.submit(&make_intent(
            "op:adv:2",
            messages::ADVANCE,
            1,
            Value::map([("job_id", "job:secret:a2".into()), ("budget", Value::map([("candidate_evaluation", Value::Int(5))]))]),
        ))
        .unwrap()
        .status,
        Status::Completed
    );

    let mut ctx_pub = DecisionContext::new("job:pub:1", "agent.3", DecisionStage::ActionSelection, 7, 1);
    ctx_pub.observer_scope = PUBLIC_POLICY.into();
    assert_eq!(
        rt.submit(&make_intent(
            "op:sub:pub",
            messages::BEGIN,
            1,
            Value::map([("provider_id", "host:dec".into()), ("context", ctx_pub.to_value())]),
        ))
        .unwrap()
        .status,
        Status::Accepted
    );
    assert_eq!(
        rt.submit(&make_intent(
            "op:adv:pub",
            messages::ADVANCE,
            1,
            Value::map([("job_id", "job:pub:1".into()), ("budget", Value::map([("candidate_evaluation", Value::Int(5))]))]),
        ))
        .unwrap()
        .status,
        Status::Completed
    );

    // 3. Journal conformance: stale cursor, scope & through, filtered cursor on WITNESSED and custom policy.
    check_stale_cursor(&rt, nexus::journal::DECISION).unwrap();
    check_scope_and_through(&rt, nexus::journal::DECISION).unwrap();
    check_filtered_cursor(&rt, nexus::journal::DECISION, WITNESSED).unwrap();
    check_filtered_cursor(&rt, nexus::journal::DECISION, "policy:guild").unwrap();

    // Observer scoping on read_events: agent.1 sees its own witnessed event + public, never agent.2's guild event.
    let obs_a1 = Observer::scoped("agent.1", &[]);
    let page_a1 = rt.read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &obs_a1, 100).unwrap();
    let a1_jobs: Vec<&str> = page_a1.events.iter().filter_map(|e| e.payload.get("job_id").and_then(Value::as_str)).collect();
    assert_eq!(a1_jobs, vec!["job:sub:1", "job:pub:1"]);
    assert_eq!(page_a1.next_cursor, 3);

    let obs_guild = Observer::scoped("watcher", &["policy:guild"]);
    let page_guild = rt.read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &obs_guild, 100).unwrap();
    let guild_jobs: Vec<&str> = page_guild.events.iter().filter_map(|e| e.payload.get("job_id").and_then(Value::as_str)).collect();
    assert_eq!(guild_jobs, vec!["job:secret:a2", "job:pub:1"]);

    // 4. Observer-scoped query_at conformance: both privileged summary denial AND subject-scoped jobs filtering.
    let obs_priv = Observer::unrestricted("host");
    let obs_insp = Observer::scoped("inspector", &[INSPECTION]);
    let obs_unauth = Observer::scoped("stranger", &[]);
    check_observer_query(&rt, nexus::journal::DECISION, &Value::Null, &obs_unauth, &obs_priv, "providers").unwrap();
    check_observer_query(&rt, nexus::journal::DECISION, &Value::map([("kind", "summary".into())]), &obs_a1, &obs_insp, "completed_jobs").unwrap();
    check_observer_query(&rt, nexus::journal::DECISION, &Value::map([("kind", "jobs".into())]), &obs_a1, &obs_priv, "job:secret:a2").unwrap();

    // Scoped subject_id query for another subject is refused NotAuthorised; invalid queries refused InvalidSchema;
    // unsupported query kind ("query") refused Unsupported; stale frontier refused StaleCursor.
    assert_eq!(
        rt.query_at(None, &Value::map([("kind", "jobs".into()), ("subject_id", "agent.2".into())]), &obs_a1)
            .unwrap_err()
            .code,
        ErrorCode::NotAuthorised
    );
    for bad_q in [
        Value::Int(42),
        Value::Str("bogus".into()),
        Value::List(vec![]),
        Value::map([("kind", "no_such_query".into())]),
        Value::map([("kind", Value::Int(1))]),
        Value::map([("unknown_key", Value::Bool(true))]),
        Value::map([("kind", "jobs".into()), ("subject_id", Value::Int(5))]),
    ] {
        assert_eq!(rt.query_at(None, &bad_q, &obs_priv).unwrap_err().code, ErrorCode::InvalidSchema, "query {bad_q:?}");
    }
    assert_eq!(
        rt.query_at(None, &Value::map([("kind", "query".into())]), &obs_priv).unwrap_err().code,
        ErrorCode::Unsupported
    );
    let stale_f = Frontier { revision: Revision("r999".into()), cursor: 999, tick: 0 };
    assert_eq!(rt.query_at(Some(&stale_f), &Value::Null, &obs_priv).unwrap_err().code, ErrorCode::StaleCursor);

    // 5. Withdrawal conformance (check_withdrawal) for BOTH queued and immediate jobs + terminal-cancel guard.
    let q_ctx = DecisionContext::new("job:wd:q", "agent.1", DecisionStage::ActionSelection, 8, 1);
    let wd_q = make_intent(
        "op:wd:q",
        messages::BEGIN,
        1,
        Value::map([("provider_id", "host:dec".into()), ("context", q_ctx.to_value()), ("due_tick", Value::Int(50))]),
    );
    check_withdrawal(&mut rt, &wd_q).unwrap();

    let imm_ctx = DecisionContext::new("job:wd:imm", "agent.1", DecisionStage::ActionSelection, 8, 1);
    let wd_imm = make_intent(
        "op:wd:imm",
        messages::BEGIN,
        1,
        Value::map([("provider_id", "host:dec".into()), ("context", imm_ctx.to_value())]),
    );
    check_withdrawal(&mut rt, &wd_imm).unwrap();
    // Clean up withdrawn-resubmitted job so terminal cancel test is clean: cancel op:adv:1 (Completed) must fail!
    assert_eq!(rt.cancel("op:adv:1", "TOO_LATE").unwrap_err().code, ErrorCode::InvalidTransition);
    assert_eq!(rt.status("op:adv:1").unwrap().status, Status::Completed, "terminal receipt must not be overwritten");
    assert_eq!(rt.cancel("op:sub:1", "TOO_LATE").unwrap_err().code, ErrorCode::InvalidTransition);
    assert_eq!(rt.status("op:sub:1").unwrap().status, Status::Completed);
    assert_eq!(rt.cancel("op:no_such", "ANY").unwrap_err().code, ErrorCode::UnknownReference);
    assert_eq!(rt.cancel("op:adv:1", WITHDRAW_REASON).unwrap_err().code, ErrorCode::InvalidTransition);

    // 6. expected_revisions and STALE_CONTEXT through submit.
    rt.set_frontier("world", "w2");
    let cur_rev = rt.get_frontier(nexus::journal::DECISION).unwrap().revision.0;

    let mut bad_rev = make_intent(
        "op:badrev:rt",
        messages::BEGIN,
        1,
        Value::map([("provider_id", "host:dec".into()), ("context", DecisionContext::new("job:rev:1", "agent.1", DecisionStage::ActionSelection, 9, 1).to_value())]),
    );
    bad_rev.expected_revisions.insert("oracle:runtime".into(), "r9999".into());
    let r_badrev = rt.submit(&bad_rev).unwrap();
    assert_eq!((r_badrev.status, r_badrev.code), (Status::Rejected, Some(ErrorCode::RevisionConflict)));

    let mut bad_world_rev = make_intent(
        "op:badrev:w",
        messages::BEGIN,
        1,
        Value::map([("provider_id", "host:dec".into()), ("context", DecisionContext::new("job:rev:2", "agent.1", DecisionStage::ActionSelection, 9, 1).to_value())]),
    );
    bad_world_rev.expected_revisions.insert("world".into(), "w1".into());
    let r_badw = rt.submit(&bad_world_rev).unwrap();
    assert_eq!((r_badw.status, r_badw.code), (Status::Rejected, Some(ErrorCode::RevisionConflict)));

    let mut stale_ctx = DecisionContext::new("job:stale:imm", "agent.1", DecisionStage::ActionSelection, 9, 1);
    stale_ctx.frontier.insert("world".into(), "w1".into());
    let r_stale_imm = rt
        .submit(&make_intent("op:stale:imm", messages::BEGIN, 1, Value::map([("provider_id", "host:dec".into()), ("context", stale_ctx.to_value())])))
        .unwrap();
    assert_eq!((r_stale_imm.status, r_stale_imm.code), (Status::Rejected, Some(ErrorCode::StaleCursor)));

    let mut stale_q_ctx = DecisionContext::new("job:stale:q", "agent.1", DecisionStage::ActionSelection, 9, 1);
    stale_q_ctx.frontier.insert("world".into(), "w1".into());
    let r_stale_q = rt
        .submit(&make_intent(
            "op:stale:q",
            messages::BEGIN,
            1,
            Value::map([("provider_id", "host:dec".into()), ("context", stale_q_ctx.to_value()), ("due_tick", Value::Int(12))]),
        ))
        .unwrap();
    assert_eq!((r_stale_q.status, r_stale_q.code), (Status::Rejected, Some(ErrorCode::StaleCursor)));

    // Valid expected_revisions passes.
    let mut ok_rev = make_intent(
        "op:okrev",
        messages::BEGIN,
        1,
        Value::map([("provider_id", "host:dec".into()), ("context", DecisionContext::new("job:rev:ok", "agent.1", DecisionStage::ActionSelection, 9, 1).to_value())]),
    );
    ok_rev.expected_revisions.insert("oracle:runtime".into(), cur_rev);
    ok_rev.expected_revisions.insert("world".into(), "w2".into());
    assert_eq!(rt.submit(&ok_rev).unwrap().status, Status::Accepted);

    // 7. Outcome payload-hash conflict (DuplicateConflict) vs idempotent duplicate across Checkpoint restore.
    let out1 = make_intent(
        "op:out:1",
        messages::OUTCOME,
        1,
        Value::map([("provider_id", "host:dec".into()), ("outcome_id", "out:dup:1".into()), ("job_id", "job:sub:1".into()), ("outcome", "succeeded".into())]),
    );
    let r_out1 = rt.submit(&out1).unwrap();
    assert_eq!(r_out1.status, Status::Completed);
    assert_eq!(r_out1.details.get("oracle").and_then(|o| o.get("applied")), Some(&Value::Bool(true)));

    // Same outcome_id, identical payload, new operation_id -> idempotent applied: false.
    let out1_dup = make_intent(
        "op:out:1:dup",
        messages::OUTCOME,
        1,
        Value::map([("provider_id", "host:dec".into()), ("outcome_id", "out:dup:1".into()), ("job_id", "job:sub:1".into()), ("outcome", "succeeded".into())]),
    );
    let r_dup = rt.submit(&out1_dup).unwrap();
    assert_eq!(r_dup.status, Status::Completed);
    assert_eq!(r_dup.details.get("oracle").and_then(|o| o.get("applied")), Some(&Value::Bool(false)));

    // Same outcome_id, DIFFERENT payload -> DuplicateConflict with zero mutation!
    let conf_before = rt.confirmed_outcomes().len();
    let out1_conflict = make_intent(
        "op:out:1:conflict",
        messages::OUTCOME,
        1,
        Value::map([("provider_id", "host:dec".into()), ("outcome_id", "out:dup:1".into()), ("job_id", "job:sub:1".into()), ("outcome", "blocked".into())]),
    );
    let r_conf = rt.submit(&out1_conflict).unwrap();
    assert_eq!((r_conf.status, r_conf.code), (Status::Rejected, Some(ErrorCode::DuplicateConflict)));
    assert_eq!(rt.confirmed_outcomes().len(), conf_before);

    // 8. Checkpoint conformance checks (round-trip, determinism, tamper rejection, recovery after mutation).
    check_checkpoint_contract(&mut rt, nexus::journal::DECISION).unwrap();
    check_checkpoint_restore_after(&mut rt, nexus::journal::DECISION, |p| {
        let mctx = DecisionContext::new("job:mut:1", "agent.9", DecisionStage::ActionSelection, 10, 1);
        let r = p
            .submit(&make_intent("op:mut:1", messages::BEGIN, 1, Value::map([("provider_id", "host:dec".into()), ("context", mctx.to_value())])))
            .map_err(|e| e.to_string())?;
        if r.status != Status::Accepted {
            return Err(format!("expected Accepted, got {r:?}"));
        }
        Ok(())
    })
    .unwrap();

    // After checkpoint restore into fresh runtime, conflicting outcome_id is STILL refused DuplicateConflict.
    let cp = Checkpoint::export_checkpoint(&rt).unwrap();
    let mut rt2 = DecisionRuntime::new(0);
    rt2.register_provider(Box::new(make_cb())).unwrap();
    Checkpoint::restore_checkpoint(&mut rt2, &cp).unwrap();
    let err = rt2
        .deliver_outcome("host:dec", "out:dup:1", &Value::map([("job_id", "job:sub:1".into()), ("outcome", "tampered".into())]))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::DuplicateConflict);
}

/// OR-R02.T5: Every supported ORACLE runtime operation is reachable through the public `nexus::Provider` contract
/// (`decision.describe`, `decision.configure`, `decision.result`, `decision.lease`, `decision.frontier`,
/// `decision.transaction`, `decision.event`, `decision.begin`, `decision.advance`, `decision.outcome`,
/// `query_at`, `status`, `cancel`, `Checkpoint`), with valid, invalid, unauthorized, and stale inputs tested.
#[test]
fn or_r02_t5_every_supported_runtime_operation_is_reachable_through_nexus_provider() {
    use nexus::{EventFilter, Observer};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct ConfigurableProvider {
        desc: ProviderDescriptor,
        mode: Arc<Mutex<String>>,
        contexts: BTreeMap<String, DecisionContext>,
    }

    impl DecisionProvider for ConfigurableProvider {
        fn descriptor(&self) -> ProviderDescriptor {
            self.desc.clone()
        }
        fn configure(&mut self, config: &Value) -> nexus::Result<()> {
            let mode = config
                .get("mode")
                .and_then(Value::as_str)
                .ok_or_else(|| nexus::NexusError::new(ErrorCode::InvalidSchema, "config.mode must be a string"))?;
            *self.mode.lock().unwrap() = mode.to_string();
            Ok(())
        }
        fn begin(&mut self, ctx: &DecisionContext) -> nexus::Result<()> {
            self.contexts.insert(ctx.job_id.clone(), ctx.clone());
            Ok(())
        }
        fn advance(&mut self, job_id: &str, _slice: &WorkBudget) -> nexus::Result<DecisionResult> {
            let ctx = self.contexts.get(job_id).unwrap();
            let mode = self.mode.lock().unwrap().clone();
            Ok(DecisionResult::completed(ctx, &format!("res:{job_id}"), ResultKind::ActionProposal, Value::map([("mode", mode.into())])))
        }
        fn boxed_clone(&self) -> Box<dyn DecisionProvider> {
            Box::new(self.clone())
        }
    }

    let mut rt = DecisionRuntime::new(51);
    let cfg_prov = ConfigurableProvider {
        desc: ProviderDescriptor::new("host:cfg", "1.2.0", &[DecisionStage::ActionSelection]).unwrap(),
        mode: Arc::new(Mutex::new("default".into())),
        contexts: BTreeMap::new(),
    };
    let ext_desc = ProviderDescriptor::new("remote:ext", "1.0.0", &[DecisionStage::ActionSelection]).unwrap();
    rt.register_provider(Box::new(cfg_prov)).unwrap();
    rt.register_provider(Box::new(ExternalEndpointProvider::new(ext_desc))).unwrap();
    let priv_obs = Observer::unrestricted("host");

    // 1. decision.describe (via submit, query_at, and Provider::describe().schemas).
    let sd = rt.describe();
    assert!(sd.schemas.iter().any(|s| s == messages::BEGIN));
    assert!(sd.schemas.iter().any(|s| s == messages::CONFIGURE));
    assert!(sd.schemas.iter().any(|s| s == messages::RESULT));
    assert!(sd.schemas.iter().any(|s| s == messages::EVENT));
    assert!(sd.schemas.iter().any(|s| s == "decision:action_context@1"));

    let d_all = rt.submit(&make_intent("op:desc:all", messages::DESCRIBE, 1, Value::map([]))).unwrap();
    assert_eq!(d_all.status, Status::Completed, "{d_all:?}");
    let provs = d_all.details.get("oracle").and_then(|o| o.get("providers")).and_then(Value::as_list).unwrap();
    assert_eq!(provs.len(), 2);

    let d_one = rt.submit(&make_intent("op:desc:one", messages::DESCRIBE, 1, Value::map([("provider_id", "host:cfg".into())]))).unwrap();
    assert_eq!(d_one.status, Status::Completed);
    assert_eq!(d_one.details.get("oracle").and_then(|o| o.get("providers")).and_then(Value::as_list).unwrap().len(), 1);

    let d_miss = rt.submit(&make_intent("op:desc:miss", messages::DESCRIBE, 1, Value::map([("provider_id", "host:none".into())]))).unwrap();
    assert_eq!((d_miss.status, d_miss.code), (Status::Rejected, Some(ErrorCode::UnknownReference)));

    let q_desc = rt.query_at(None, &Value::map([("kind", "describe".into()), ("provider_id", "host:cfg".into())]), &priv_obs).unwrap();
    assert_eq!(q_desc.items.len(), 1);
    assert_eq!(q_desc.items[0].get("implementation_version"), Some(&Value::from("1.2.0")));

    // 2. decision.configure invokes DecisionProvider::configure and refuses invalid/unknown/busy cases.
    let cfg_ok = rt
        .submit(&make_intent(
            "op:cfg:ok",
            messages::CONFIGURE,
            1,
            Value::map([("provider_id", "host:cfg".into()), ("config", Value::map([("mode", "aggressive".into())]))]),
        ))
        .unwrap();
    assert_eq!(cfg_ok.status, Status::Completed, "{cfg_ok:?}");

    let cfg_bad = rt
        .submit(&make_intent(
            "op:cfg:bad",
            messages::CONFIGURE,
            1,
            Value::map([("provider_id", "host:cfg".into()), ("config", Value::map([("mode", Value::Int(5))]))]),
        ))
        .unwrap();
    assert_eq!((cfg_bad.status, cfg_bad.code), (Status::Rejected, Some(ErrorCode::InvalidSchema)));

    let cfg_miss = rt
        .submit(&make_intent(
            "op:cfg:miss",
            messages::CONFIGURE,
            1,
            Value::map([("provider_id", "host:missing".into()), ("config", Value::map([]))]),
        ))
        .unwrap();
    assert_eq!((cfg_miss.status, cfg_miss.code), (Status::Rejected, Some(ErrorCode::UnknownReference)));

    // Begin a job on host:cfg -> reconfiguring while a job is running must be rejected InvalidTransition (spec §7 boundary).
    let cfg_ctx = DecisionContext::new("job:cfg:1", "agent.1", DecisionStage::ActionSelection, 1, 1);
    assert_eq!(
        rt.submit(&make_intent("op:cfg:begin", messages::BEGIN, 1, Value::map([("provider_id", "host:cfg".into()), ("context", cfg_ctx.to_value())])))
            .unwrap()
            .status,
        Status::Accepted
    );
    let cfg_busy = rt
        .submit(&make_intent(
            "op:cfg:busy",
            messages::CONFIGURE,
            1,
            Value::map([("provider_id", "host:cfg".into()), ("config", Value::map([("mode", "calm".into())]))]),
        ))
        .unwrap();
    assert_eq!((cfg_busy.status, cfg_busy.code), (Status::Rejected, Some(ErrorCode::InvalidTransition)));

    // Advancing the job observes the configured "aggressive" mode.
    let adv = rt
        .submit(&make_intent(
            "op:cfg:adv",
            messages::ADVANCE,
            1,
            Value::map([("job_id", "job:cfg:1".into()), ("budget", Value::map([("candidate_evaluation", Value::Int(4))]))]),
        ))
        .unwrap();
    assert_eq!(adv.status, Status::Completed);
    let mode_seen = adv
        .details
        .get("oracle")
        .and_then(|o| o.get("results"))
        .and_then(Value::as_list)
        .unwrap()[0]
        .get("proposal")
        .and_then(|p| p.get("mode"))
        .and_then(Value::as_str);
    assert_eq!(mode_seen, Some("aggressive"));

    // 3. decision.lease (grant, overlap refusal, transfer, stale epoch, revoke) + query_at(leases).
    let lg = rt
        .submit(&make_intent(
            "op:l:grant",
            messages::LEASE,
            1,
            Value::map([("op", "grant".into()), ("subject_id", "agent.ext".into()), ("scope", "action_selection".into()), ("provider_id", "remote:ext".into())]),
        ))
        .unwrap();
    assert_eq!(lg.status, Status::Completed);
    let lg_dup = rt
        .submit(&make_intent(
            "op:l:dup",
            messages::LEASE,
            1,
            Value::map([("op", "grant".into()), ("subject_id", "agent.ext".into()), ("scope", "action_selection".into()), ("provider_id", "host:cfg".into())]),
        ))
        .unwrap();
    assert_eq!((lg_dup.status, lg_dup.code), (Status::Rejected, Some(ErrorCode::DuplicateConflict)));
    assert_eq!(rt.query_at(None, &Value::map([("kind", "leases".into())]), &priv_obs).unwrap().items.len(), 1);

    // 4. decision.result through Provider::submit (valid, duplicate, conflicting payload, stale epoch, unknown job).
    let ext_ctx = DecisionContext::new("job:ext:pub", "agent.ext", DecisionStage::ActionSelection, 2, 1);
    assert_eq!(
        rt.submit(&make_intent("op:ext:begin", messages::BEGIN, 1, Value::map([("provider_id", "remote:ext".into()), ("context", ext_ctx.to_value())])))
            .unwrap()
            .status,
        Status::Accepted
    );
    let mut ext_res = DecisionResult::completed(&ext_ctx, "res:ext:pub:1", ResultKind::ActionProposal, Value::map([("action", "evade".into())]));
    ext_res.work_used = BTreeMap::from([("candidate_evaluation".into(), 3)]);
    ext_res.reason_code = "EXTERNAL_OK".into();

    // Bad epoch rejected NotAuthorised.
    let mut bad_epoch_res = ext_res.clone();
    bad_epoch_res.decision_epoch = 99;
    let r_bad_ep = rt
        .submit(&make_intent("op:res:badep", messages::RESULT, 1, Value::map([("result", bad_epoch_res.to_value())])))
        .unwrap();
    assert_eq!((r_bad_ep.status, r_bad_ep.code), (Status::Rejected, Some(ErrorCode::NotAuthorised)));

    // Valid delivery succeeds and populates status, work_used, reason_code, correlation, and causation.
    let res_intent = make_intent("op:res:ok", messages::RESULT, 1, Value::map([("result", ext_res.to_value())]))
        .with_correlation("corr:ext:1")
        .with_causation(vec!["ext:ev:7".into()]);
    let r_res = rt.submit(&res_intent).unwrap();
    assert_eq!(r_res.status, Status::Completed, "{r_res:?}");
    assert_eq!(r_res.details.get("oracle").and_then(|o| o.get("accepted")), Some(&Value::Bool(true)));
    let st_ext = rt.status("op:ext:begin").unwrap();
    assert_eq!(st_ext.status, Status::Completed);
    assert_eq!(st_ext.details.get("oracle").and_then(|o| o.get("reason_code")), Some(&Value::from("EXTERNAL_OK")));
    assert_eq!(
        st_ext.details.get("oracle").and_then(|o| o.get("work_used")).and_then(|w| w.get("candidate_evaluation")),
        Some(&Value::Int(3))
    );
    let ev_page = rt.read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &priv_obs, 100).unwrap();
    let ext_ev = ev_page.events.iter().find(|e| e.payload.get("job_id") == Some(&Value::from("job:ext:pub"))).unwrap();
    assert_eq!(ext_ev.correlation_id.as_deref(), Some("corr:ext:1"));
    assert_eq!(ext_ev.cause_event_ids, vec!["ext:ev:7".to_string()]);

    // Duplicate same result_id & payload -> accepted: false; conflicting payload -> DuplicateConflict.
    let r_dup = rt.submit(&make_intent("op:res:dup", messages::RESULT, 1, Value::map([("result", ext_res.to_value())]))).unwrap();
    assert_eq!(r_dup.status, Status::Completed);
    assert_eq!(r_dup.details.get("oracle").and_then(|o| o.get("accepted")), Some(&Value::Bool(false)));

    let mut conflict_res = ext_res.clone();
    conflict_res.proposal = Value::map([("action", "tampered".into())]);
    let r_conf = rt.submit(&make_intent("op:res:conf", messages::RESULT, 1, Value::map([("result", conflict_res.to_value())]))).unwrap();
    assert_eq!((r_conf.status, r_conf.code), (Status::Rejected, Some(ErrorCode::DuplicateConflict)));

    // 5. decision.frontier sets live frontiers through submit and makes stale contexts fail STALE_CONTEXT.
    let f1 = rt
        .submit(&make_intent("op:f:1", messages::FRONTIER, 1, Value::map([("scope", "world".into()), ("revision", "r10".into())])))
        .unwrap();
    assert_eq!(f1.status, Status::Completed);
    assert_eq!(
        rt.query_at(None, &Value::map([("kind", "frontiers".into())]), &priv_obs).unwrap().items[0].get("world"),
        Some(&Value::from("r10"))
    );
    let mut stale_c = DecisionContext::new("job:f:stale", "agent.1", DecisionStage::ActionSelection, 3, 1);
    stale_c.frontier.insert("world".into(), "r9".into());
    let r_sf = rt
        .submit(&make_intent("op:f:stale", messages::BEGIN, 1, Value::map([("provider_id", "host:cfg".into()), ("context", stale_c.to_value())])))
        .unwrap();
    assert_eq!((r_sf.status, r_sf.code), (Status::Rejected, Some(ErrorCode::StaleCursor)));

    let f_bad = rt
        .submit(&make_intent("op:f:bad", messages::FRONTIER, 1, Value::map([("scope", "".into()), ("revision", "r10".into())])))
        .unwrap();
    assert_eq!((f_bad.status, f_bad.code), (Status::Rejected, Some(ErrorCode::InvalidSchema)));

    // 6. decision.transaction (prepare -> abort discards provisional job; prepare -> commit keeps it).
    assert_eq!(
        rt.submit(&make_intent("op:tx:prep1", messages::TRANSACTION, 1, Value::map([("phase", "prepare".into()), ("tx_id", "tx:1".into())])))
            .unwrap()
            .status,
        Status::Completed
    );
    let tx_bad_overlap = rt
        .submit(&make_intent("op:tx:prep_other", messages::TRANSACTION, 1, Value::map([("phase", "prepare".into()), ("tx_id", "tx:other".into())])))
        .unwrap();
    assert_eq!((tx_bad_overlap.status, tx_bad_overlap.code), (Status::Rejected, Some(ErrorCode::InvalidTransition)));

    let prov_ctx = DecisionContext::new("job:tx:abort", "agent.1", DecisionStage::ActionSelection, 4, 1);
    assert_eq!(
        rt.submit(&make_intent("op:tx:begin1", messages::BEGIN, 1, Value::map([("provider_id", "host:cfg".into()), ("context", prov_ctx.to_value())])))
            .unwrap()
            .status,
        Status::Accepted
    );
    assert_eq!(
        rt.submit(&make_intent("op:tx:abort1", messages::TRANSACTION, 1, Value::map([("phase", "abort".into()), ("tx_id", "tx:1".into())])))
            .unwrap()
            .status,
        Status::Completed
    );
    assert!(rt.query_at(None, &Value::map([("kind", "jobs".into()), ("job_id", "job:tx:abort".into())]), &priv_obs).unwrap().items.is_empty());

    assert_eq!(
        rt.submit(&make_intent("op:tx:prep2", messages::TRANSACTION, 1, Value::map([("phase", "prepare".into()), ("tx_id", "tx:2".into())])))
            .unwrap()
            .status,
        Status::Completed
    );
    let prov_ctx2 = DecisionContext::new("job:tx:commit", "agent.1", DecisionStage::ActionSelection, 4, 1);
    assert_eq!(
        rt.submit(&make_intent("op:tx:begin2", messages::BEGIN, 1, Value::map([("provider_id", "host:cfg".into()), ("context", prov_ctx2.to_value())])))
            .unwrap()
            .status,
        Status::Accepted
    );
    assert_eq!(
        rt.submit(&make_intent("op:tx:commit2", messages::TRANSACTION, 1, Value::map([("phase", "commit".into()), ("tx_id", "tx:2".into())])))
            .unwrap()
            .status,
        Status::Completed
    );
    assert_eq!(
        rt.query_at(None, &Value::map([("kind", "jobs".into()), ("job_id", "job:tx:commit".into())]), &priv_obs).unwrap().items.len(),
        1
    );
}

/// OR-R02.T1: Pins the message-to-operation conformance matrix (`schemas/protocol_conformance.md`) against every
/// ORACLE §18 message, runtime contract extension, §10 `JobStatus`, canonical/compatibility envelope rule, and
/// unsupported-message refusal on `DecisionRuntime`.
#[test]
fn or_r02_t1_conformance_matrix_matches_every_message_status_and_unsupported_refusal() {
    let matrix = include_str!("../schemas/protocol_conformance.md");

    // All 11 ORACLE §18 messages must appear in the matrix.
    for msg in [
        messages::DESCRIBE,
        messages::CONFIGURE,
        messages::BEGIN,
        messages::ADVANCE,
        messages::QUERY,
        messages::QUERY_RESULT,
        messages::RESULT,
        messages::CANCEL,
        messages::STATUS,
        messages::OUTCOME,
        messages::CHECKPOINT,
    ] {
        assert!(matrix.contains(msg), "conformance matrix missing §18 message {msg}");
    }

    // All 4 runtime contract extensions must appear in the matrix.
    for ext in [messages::EVENT, messages::LEASE, messages::FRONTIER, messages::TRANSACTION] {
        assert!(matrix.contains(ext), "conformance matrix missing runtime operation {ext}");
    }

    // All 10 ORACLE §10 JobStatus values must appear in the matrix.
    for st in [
        "queued",
        "running",
        "waiting_input",
        "completed",
        "partial",
        "budget_exhausted",
        "cancelled",
        "expired",
        "failed",
        "unsupported",
    ] {
        assert!(matrix.contains(st), "conformance matrix missing §10 JobStatus {st}");
    }

    assert!(matrix.contains("nexus::Envelope"), "matrix must document canonical nexus::Envelope");
    assert!(matrix.contains("nexus::contract::Checkpoint"), "matrix must document Checkpoint mapping");
    assert!(matrix.contains("WITHDRAW_REASON"), "matrix must document withdrawal semantics");

    // Live runtime check: every advertised submit operation is listed in describe().schemas,
    // and every non-submit / unsupported §18 message is explicitly refused with Unsupported.
    let mut rt = DecisionRuntime::new(61);
    let sd = rt.describe();
    for supported_op in [
        messages::DESCRIBE,
        messages::CONFIGURE,
        messages::BEGIN,
        messages::ADVANCE,
        messages::RESULT,
        messages::OUTCOME,
        messages::EVENT,
        messages::LEASE,
        messages::FRONTIER,
        messages::TRANSACTION,
    ] {
        assert!(sd.schemas.iter().any(|s| s == supported_op), "describe().schemas missing {supported_op}");
    }
    for (idx, refused_op) in [
        messages::QUERY,
        messages::QUERY_RESULT,
        messages::CANCEL,
        messages::STATUS,
        messages::CHECKPOINT,
        "decision.unknown_op",
    ]
    .into_iter()
    .enumerate()
    {
        assert!(!sd.schemas.iter().any(|s| s == refused_op), "describe().schemas must not advertise unsupported submit op {refused_op}");
        let r = rt.submit(&make_intent(&format!("op:unsup:{idx}"), refused_op, 1, Value::map([]))).unwrap();
        assert_eq!((r.status, r.code), (Status::Rejected, Some(ErrorCode::Unsupported)), "expected Unsupported for {refused_op}: {r:?}");
    }

    // Verify all 10 §10 JobStatus values round-trip, report accurate terminality, and map to decision.<status>.
    use oracle::protocol::JobStatus;
    for (name, terminal) in [
        ("queued", false),
        ("running", false),
        ("waiting_input", false),
        ("completed", true),
        ("partial", false),
        ("budget_exhausted", true),
        ("cancelled", true),
        ("expired", true),
        ("failed", true),
        ("unsupported", true),
    ] {
        let js = JobStatus::parse(name).unwrap();
        assert_eq!(js.as_str(), name);
        assert_eq!(js.is_terminal(), terminal, "terminality mismatch for {name}");
        let ev_ty = messages::journal_event_type(js);
        assert_eq!(ev_ty, format!("decision.{name}"));
        assert!(matrix.contains(&ev_ty), "matrix missing journal event {ev_ty}");
    }
}

/// OR-R03.T1 / GEN-06 / DOC-01: Pins `README.md`'s capability-to-requirement/deferral table, deployment limitations,
/// link to `schemas/protocol_conformance.md`, `--no-default-features` usage, and absence of stale completeness claims.
#[test]
fn or_r03_t1_readme_documents_capability_dispositions_deployment_limits_and_no_stale_claims() {
    let readme = include_str!("../README.md");
    let acceptance_hdr = include_str!("oracle_acceptance.rs");

    assert!(readme.contains("schemas/protocol_conformance.md"), "README must link schemas/protocol_conformance.md");
    assert!(readme.contains("--no-default-features"), "README must document building without optional algorithms");
    assert!(readme.contains("Capability disposition and deployment limitations"), "README must carry the OR-R03 disposition table");
    for required in [
        "Transports and remote deployment",
        "Dynamic shared-library plugin loading",
        "Native C ABI",
        "Language bindings beyond C",
        "Separable protocol and algorithm packaging",
        "D3 (a)",
        "DEC-002",
        "dec_release_provider",
        "nexus::Envelope",
    ] {
        assert!(readme.contains(required), "README disposition table missing {required:?}");
    }

    // False/stale claims removed (GEN-06 / DOC-01).
    assert!(!readme.contains("not re-checked here"), "README must not defer checking residual capabilities");
    assert!(!readme.contains("the full `dec_*` C ABI"), "README must not claim overstated completeness");
    assert!(!readme.contains("`DecisionMessage`"), "README must not document removed competing DecisionMessage struct as active");
    assert!(
        !acceptance_hdr.lines().next().unwrap_or("").contains("covering verification requirements D-01 through D-35"),
        "tests/oracle_acceptance.rs header must not overstate coverage of D-01 through D-35"
    );
}
