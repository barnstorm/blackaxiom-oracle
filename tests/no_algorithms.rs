//! OR-R03.T4 / ORACLE §2 DEC-002: A consumer without optional algorithms can use ORACLE's protocol,
//! `DecisionRuntime`, `HostCallbackProvider`, `nexus::Provider`, `Checkpoint`, and C ABI with its own
//! decision implementation (`cargo test --no-default-features`).

use nexus::contract::Checkpoint;
use nexus::{json, EventFilter, Intent, Observer, Provider, Status, Value};
use oracle::abi::*;
use oracle::protocol::{messages, DecisionContext, DecisionResult, DecisionStage, ProviderDescriptor, ResultKind, WorkBudget};
use oracle::provider::HostCallbackProvider;
use oracle::runtime::DecisionRuntime;
use std::collections::BTreeMap;
use std::ffi::c_void;

/// Runs under `--no-default-features` to prove the crate builds and runs a custom `HostCallbackProvider` and C ABI
/// callback consumer with zero `oracle::algorithms` code compiled in.
#[cfg(not(feature = "algorithms"))]
#[test]
fn or_r03_t4_custom_host_callback_and_c_abi_run_without_algorithms_feature() {
    assert!(
        include_str!("../Cargo.toml").contains("algorithms = []"),
        "Cargo.toml must declare the optional algorithms feature"
    );
    assert!(
        include_str!("../src/lib.rs").contains(r#"#[cfg(feature = "algorithms")]"#),
        "src/lib.rs must gate oracle::algorithms behind the optional feature"
    );
    run_custom_consumer_without_algorithms();
}

#[test]
fn or_r03_t4_custom_consumer_works_regardless_of_algorithms_feature() {
    run_custom_consumer_without_algorithms();
}

fn run_custom_consumer_without_algorithms() {
    // 1. Custom game-native HostCallbackProvider through nexus::Provider and Checkpoint.
    let mut rt = DecisionRuntime::new(91);
    let custom = HostCallbackProvider::new("game:custom_ai", &[DecisionStage::ActionSelection], |ctx, _| {
        let mut r = DecisionResult::completed(
            ctx,
            &format!("custom:{}", ctx.job_id),
            ResultKind::ActionProposal,
            Value::map([("action_type", "game:parry".into())]),
        );
        r.work_used = BTreeMap::from([("candidate_evaluation".into(), 1)]);
        r.reason_code = "GAME_RULE".into();
        Ok(r)
    })
    .unwrap();
    rt.register_provider(Box::new(custom)).unwrap();

    let ctx = DecisionContext::new("job:noalgo:1", "hero:1", DecisionStage::ActionSelection, 3, 1);
    let begin = Intent {
        operation_id: "op:noalgo:begin".into(),
        issuer_id: "game:host".into(),
        actor_ref: None,
        action_type: messages::BEGIN.into(),
        schema_version: 1,
        effective_tick: None,
        expected_revisions: BTreeMap::new(),
        execution_epoch: None,
        parameters: Value::map([("provider_id", "game:custom_ai".into()), ("context", ctx.to_value())]),
    };
    assert_eq!(rt.submit(&begin).unwrap().status, Status::Accepted);

    let adv = Intent {
        operation_id: "op:noalgo:adv".into(),
        issuer_id: "game:host".into(),
        actor_ref: None,
        action_type: messages::ADVANCE.into(),
        schema_version: 1,
        effective_tick: None,
        expected_revisions: BTreeMap::new(),
        execution_epoch: None,
        parameters: Value::map([("job_id", "job:noalgo:1".into()), ("budget", Value::map([("candidate_evaluation", Value::Int(5))]))]),
    };
    let adv_rec = rt.submit(&adv).unwrap();
    assert_eq!(adv_rec.status, Status::Completed);
    let st = rt.status("op:noalgo:begin").unwrap();
    assert_eq!(st.status, Status::Completed);
    assert_eq!(st.details.get("oracle").and_then(|o| o.get("reason_code")), Some(&Value::from("GAME_RULE")));

    let cp = Checkpoint::export_checkpoint(&rt).unwrap();
    let mut restored = DecisionRuntime::new(0);
    Checkpoint::restore_checkpoint(&mut restored, &cp).unwrap();
    let evs = restored
        .read_events(nexus::journal::DECISION, 0, None, &EventFilter::any(), &Observer::unrestricted("game"), 10)
        .unwrap();
    assert_eq!(evs.events.len(), 1);

    // 2. Custom C ABI callback consumer without algorithms linked.
    unsafe extern "C" fn desc_fn(_ud: *mut c_void, w: *mut DecWriter) -> DecStatus {
        let d = ProviderDescriptor::new("c:custom_noalgo", "1.0.0", &[DecisionStage::ActionSelection]).unwrap();
        let js = json::encode(&d.to_value());
        dec_write(w, DecView { data: js.as_ptr(), len: js.len() })
    }
    unsafe extern "C" fn begin_fn(_ud: *mut c_void, _ctx: DecView, out: *mut *mut c_void) -> DecStatus {
        *out = Box::into_raw(Box::new(7u64)) as *mut c_void;
        DEC_OK
    }
    unsafe extern "C" fn adv_fn(_ud: *mut c_void, _job: *mut c_void, _b: DecView, w: *mut DecWriter) -> DecStatus {
        let c = DecisionContext::new("cjob:noalgo", "hero:2", DecisionStage::ActionSelection, 1, 1);
        let r = DecisionResult::completed(&c, "cres:noalgo", ResultKind::ActionProposal, Value::map([("action_type", "game:block".into())]));
        let js = json::encode(&r.to_value());
        dec_write(w, DecView { data: js.as_ptr(), len: js.len() })
    }
    unsafe extern "C" fn rel_job_fn(_ud: *mut c_void, j: *mut c_void) {
        if !j.is_null() {
            drop(Box::from_raw(j as *mut u64));
        }
    }

    unsafe {
        let mut c_rt: *mut DecRuntime = std::ptr::null_mut();
        assert_eq!(dec_create(DecView { data: std::ptr::null(), len: 0 }, &mut c_rt), DEC_OK);
        let api = DecProviderApiV1 {
            abi_version: DEC_ABI_VERSION,
            struct_size: std::mem::size_of::<DecProviderApiV1>() as u32,
            user_data: std::ptr::null_mut(),
            describe: Some(desc_fn),
            configure: None,
            begin: Some(begin_fn),
            advance: Some(adv_fn),
            receive: None,
            cancel: None,
            checkpoint: None,
            restore: None,
            release_job: Some(rel_job_fn),
            release_provider: None,
        };
        let mut prov: *mut DecProvider = std::ptr::null_mut();
        assert_eq!(dec_register_callbacks(c_rt, &api, &mut prov), DEC_OK);
        let cctx = DecisionContext::new("cjob:noalgo", "hero:2", DecisionStage::ActionSelection, 1, 1);
        let cjs = json::encode(&cctx.to_value());
        let mut job: *mut DecJob = std::ptr::null_mut();
        assert_eq!(dec_begin(c_rt, prov, DecView { data: cjs.as_ptr(), len: cjs.len() }, &mut job), DEC_OK);
        let wb = json::encode(&WorkBudget::single("candidate_evaluation", 1).to_value());
        assert_eq!(dec_advance(c_rt, job, DecView { data: wb.as_ptr(), len: wb.len() }), DEC_OK);
        let mut buf = DecBuffer { data: std::ptr::null_mut(), len: 0 };
        assert_eq!(dec_result(c_rt, job, &mut buf), DEC_OK);
        let parsed = DecisionResult::from_value(&json::parse_bytes(std::slice::from_raw_parts(buf.data, buf.len)).unwrap()).unwrap();
        assert_eq!(parsed.proposal.get("action_type"), Some(&Value::from("game:block")));
        dec_buffer_free(buf);
        dec_release_job(c_rt, job);
        dec_release_provider(c_rt, prov);
        dec_destroy(c_rt);
    }
}
