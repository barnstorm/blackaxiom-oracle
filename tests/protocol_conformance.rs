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
    assert_eq!(decode_decision_envelope(&Value::Map(bad_legacy)).unwrap_err().code, ErrorCode::IncompatibleVersion);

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
