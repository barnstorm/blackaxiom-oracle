//! Comprehensive C ABI conformance tests for `include/decision_sdk.h` and `oracle::abi` (ORACLE §17, D-32 C slice; OR-R03.T3).
//! Runs with and without the optional `algorithms` Cargo feature.

use nexus::json;
use nexus::Value;
use oracle::abi::*;
use oracle::protocol::{decision_envelope, messages, DecisionContext, DecisionResult, DecisionStage, ProviderDescriptor, ResultKind, WorkBudget};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

struct TestUserData {
    provider_id: String,
    configured_mode: std::sync::Mutex<String>,
    received_count: AtomicUsize,
    checkpoint_count: AtomicUsize,
    restore_count: AtomicUsize,
    cancel_count: AtomicUsize,
    release_job_count: AtomicUsize,
    release_provider_count: AtomicUsize,
    reenter_rt: std::sync::Mutex<Option<usize>>,
    reenter_status: AtomicI32,
}

impl TestUserData {
    fn new(id: &str) -> Self {
        TestUserData {
            provider_id: id.into(),
            configured_mode: std::sync::Mutex::new("init".into()),
            received_count: AtomicUsize::new(0),
            checkpoint_count: AtomicUsize::new(0),
            restore_count: AtomicUsize::new(0),
            cancel_count: AtomicUsize::new(0),
            release_job_count: AtomicUsize::new(0),
            release_provider_count: AtomicUsize::new(0),
            reenter_rt: std::sync::Mutex::new(None),
            reenter_status: AtomicI32::new(-1),
        }
    }
}

fn view_of(s: &str) -> DecView {
    DecView { data: s.as_ptr(), len: s.len() }
}

unsafe extern "C" fn cb_describe(ud: *mut c_void, writer: *mut DecWriter) -> DecStatus {
    let st = &*(ud as *const TestUserData);
    let d = ProviderDescriptor::new(&st.provider_id, "1.0.0", &[DecisionStage::ActionSelection]).unwrap();
    let js = json::encode(&d.to_value());
    dec_write(writer, view_of(&js))
}

unsafe extern "C" fn cb_configure(ud: *mut c_void, config: DecView) -> DecStatus {
    let st = &*(ud as *const TestUserData);
    let bytes = std::slice::from_raw_parts(config.data, config.len);
    let Ok(val) = json::parse_bytes(bytes) else {
        return DEC_INVALID_ARGUMENT;
    };
    let Some(mode) = val.get("mode").and_then(Value::as_str) else {
        return DEC_INVALID_ARGUMENT;
    };
    *st.configured_mode.lock().unwrap() = mode.to_string();
    DEC_OK
}

unsafe extern "C" fn cb_begin(_ud: *mut c_void, ctx: DecView, out_job: *mut *mut c_void) -> DecStatus {
    let bytes = std::slice::from_raw_parts(ctx.data, ctx.len);
    let Ok(val) = json::parse_bytes(bytes) else {
        return DEC_INVALID_ARGUMENT;
    };
    let Ok(parsed) = DecisionContext::from_value(&val) else {
        return DEC_INVALID_ARGUMENT;
    };
    *out_job = Box::into_raw(Box::new(parsed)) as *mut c_void;
    DEC_OK
}

unsafe extern "C" fn cb_advance(ud: *mut c_void, job: *mut c_void, _budget: DecView, writer: *mut DecWriter) -> DecStatus {
    let st = &*(ud as *const TestUserData);
    if let Some(rt_ptr) = *st.reenter_rt.lock().unwrap() {
        let dummy = dec_advance(rt_ptr as *mut DecRuntime, std::ptr::null_mut(), DecView { data: std::ptr::null(), len: 0 });
        // Attempt a non-null reentrant dec_receive call on the same runtime.
        let r = dec_receive(rt_ptr as *mut DecRuntime, view_of("{}"));
        st.reenter_status.store(if r != DEC_OK { r } else { dummy }, Ordering::SeqCst);
    }
    let ctx = &*(job as *const DecisionContext);
    let mode = st.configured_mode.lock().unwrap().clone();
    let mut res = DecisionResult::completed(
        ctx,
        &format!("cres:{}", ctx.job_id),
        ResultKind::ActionProposal,
        Value::map([("mode", mode.into())]),
    );
    res.work_used = BTreeMap::from([("candidate_evaluation".into(), 1)]);
    let js = json::encode(&res.to_value());
    dec_write(writer, view_of(&js))
}

unsafe extern "C" fn cb_receive(ud: *mut c_void, _job: *mut c_void, _msg: DecView) -> DecStatus {
    let st = &*(ud as *const TestUserData);
    st.received_count.fetch_add(1, Ordering::SeqCst);
    DEC_OK
}

unsafe extern "C" fn cb_cancel(ud: *mut c_void, _job: *mut c_void) -> DecStatus {
    let st = &*(ud as *const TestUserData);
    st.cancel_count.fetch_add(1, Ordering::SeqCst);
    DEC_OK
}

unsafe extern "C" fn cb_checkpoint(ud: *mut c_void, writer: *mut DecWriter) -> DecStatus {
    let st = &*(ud as *const TestUserData);
    st.checkpoint_count.fetch_add(1, Ordering::SeqCst);
    let mode = st.configured_mode.lock().unwrap().clone();
    let js = json::encode(&Value::map([("mode", mode.into())]));
    dec_write(writer, view_of(&js))
}

unsafe extern "C" fn cb_restore(ud: *mut c_void, state: DecView) -> DecStatus {
    let st = &*(ud as *const TestUserData);
    st.restore_count.fetch_add(1, Ordering::SeqCst);
    let bytes = std::slice::from_raw_parts(state.data, state.len);
    let Ok(val) = json::parse_bytes(bytes) else {
        return DEC_INVALID_ARGUMENT;
    };
    if let Some(mode) = val.get("mode").and_then(Value::as_str) {
        *st.configured_mode.lock().unwrap() = mode.to_string();
        DEC_OK
    } else {
        DEC_INVALID_ARGUMENT
    }
}

unsafe extern "C" fn cb_release_job(ud: *mut c_void, job: *mut c_void) {
    let st = &*(ud as *const TestUserData);
    st.release_job_count.fetch_add(1, Ordering::SeqCst);
    if !job.is_null() {
        drop(Box::from_raw(job as *mut DecisionContext));
    }
}

unsafe extern "C" fn cb_release_provider(ud: *mut c_void) {
    let st = &*(ud as *const TestUserData);
    st.release_provider_count.fetch_add(1, Ordering::SeqCst);
}

fn make_api(ud: *mut TestUserData) -> DecProviderApiV1 {
    DecProviderApiV1 {
        abi_version: DEC_ABI_VERSION,
        struct_size: std::mem::size_of::<DecProviderApiV1>() as u32,
        user_data: ud as *mut c_void,
        describe: Some(cb_describe),
        configure: Some(cb_configure),
        begin: Some(cb_begin),
        advance: Some(cb_advance),
        receive: Some(cb_receive),
        cancel: Some(cb_cancel),
        checkpoint: Some(cb_checkpoint),
        restore: Some(cb_restore),
        release_job: Some(cb_release_job),
        release_provider: Some(cb_release_provider),
    }
}

#[test]
fn or_r03_t3_c_abi_callbacks_ownership_lifecycle_outbox_receive_and_errors() {
    unsafe {
        assert_eq!(dec_abi_version(), DEC_ABI_VERSION);

        // 1. Null pointers & invalid arguments & {null, 0} buffer init on error.
        assert_eq!(dec_create(DecView { data: std::ptr::null(), len: 0 }, std::ptr::null_mut()), DEC_INVALID_ARGUMENT);
        let mut rt: *mut DecRuntime = std::ptr::null_mut();
        assert_eq!(dec_create(DecView { data: std::ptr::null(), len: 5 }, &mut rt), DEC_INVALID_ARGUMENT);
        assert!(rt.is_null());

        assert_eq!(dec_create(DecView { data: std::ptr::null(), len: 0 }, &mut rt), DEC_OK);
        assert!(!rt.is_null());

        // Garbage-initialized output buffer MUST be reset to {null, 0} on every error path.
        let garbage_ptr = 0x1234usize as *mut u8;
        let mut buf = DecBuffer { data: garbage_ptr, len: 999 };
        assert_eq!(dec_poll(rt, &mut buf), DEC_EMPTY);
        assert!(buf.data.is_null() && buf.len == 0, "dec_poll must zero buffer on DEC_EMPTY");

        buf = DecBuffer { data: garbage_ptr, len: 999 };
        assert_eq!(dec_result(rt, std::ptr::null_mut(), &mut buf), DEC_INVALID_ARGUMENT);
        assert!(buf.data.is_null() && buf.len == 0, "dec_result must zero buffer on error");

        buf = DecBuffer { data: garbage_ptr, len: 999 };
        assert_eq!(dec_checkpoint(std::ptr::null_mut(), &mut buf), DEC_INVALID_ARGUMENT);
        assert!(buf.data.is_null() && buf.len == 0, "dec_checkpoint must zero buffer on error");

        assert_eq!(dec_write(std::ptr::null_mut(), view_of("x")), DEC_INVALID_ARGUMENT);
        assert_eq!(dec_receive(std::ptr::null_mut(), view_of("{}")), DEC_INVALID_ARGUMENT);
        assert_eq!(dec_cancel(rt, std::ptr::null_mut()), DEC_INVALID_ARGUMENT);
        assert_eq!(dec_restore(rt, view_of("{not json")), DEC_INVALID_ARGUMENT);

        // 2. Bad abi_version / bad struct_size rejected without calling release_provider.
        let mut ud1 = Box::new(TestUserData::new("c:cb"));
        let mut bad_api = make_api(&mut *ud1);
        bad_api.abi_version = 99;
        let mut prov: *mut DecProvider = std::ptr::null_mut();
        assert_eq!(dec_register_callbacks(rt, &bad_api, &mut prov), DEC_INVALID_ARGUMENT);
        assert!(prov.is_null());
        assert_eq!(ud1.release_provider_count.load(Ordering::SeqCst), 0);

        bad_api.abi_version = DEC_ABI_VERSION;
        bad_api.struct_size = 4;
        assert_eq!(dec_register_callbacks(rt, &bad_api, &mut prov), DEC_INVALID_ARGUMENT);
        assert_eq!(ud1.release_provider_count.load(Ordering::SeqCst), 0);

        // 3. Valid registration succeeds; DUPLICATE registration fails and MUST NOT invoke release_provider!
        let api1 = make_api(&mut *ud1);
        assert_eq!(dec_register_callbacks(rt, &api1, &mut prov), DEC_OK);
        assert!(!prov.is_null());

        let mut ud_dup = Box::new(TestUserData::new("c:cb"));
        let api_dup = make_api(&mut *ud_dup);
        let mut prov_dup: *mut DecProvider = std::ptr::null_mut();
        let dup_st = dec_register_callbacks(rt, &api_dup, &mut prov_dup);
        assert_ne!(dup_st, DEC_OK, "duplicate provider ID must fail registration");
        assert!(prov_dup.is_null());
        assert_eq!(
            ud_dup.release_provider_count.load(Ordering::SeqCst),
            0,
            "ORACLE §17: on failed registration, ownership remains with caller (release_provider must NOT be called)"
        );

        // 4. Wire configure, receive (via outcome), checkpoint, restore, cancel, release_job, reentrancy!
        let cfg_env = decision_envelope(
            messages::CONFIGURE,
            "abi:cfg:1",
            "session:1",
            "host:c",
            "oracle:runtime",
            1,
            1,
            "corr:cfg:1",
            vec![],
            Value::map([("provider_id", "c:cb".into()), ("config", Value::map([("mode", "stealth".into())]))]),
        )
        .unwrap();
        assert_eq!(dec_receive(rt, view_of(&cfg_env.encode())), DEC_OK);
        assert_eq!(ud1.configured_mode.lock().unwrap().as_str(), "stealth");

        let ctx1 = DecisionContext::new("cjob:1", "agent:c", DecisionStage::ActionSelection, 1, 1);
        let mut job1: *mut DecJob = std::ptr::null_mut();
        assert_eq!(dec_begin(rt, prov, view_of(&json::encode(&ctx1.to_value())), &mut job1), DEC_OK);

        // Before advance: dec_result returns DEC_PENDING with {null, 0} buffer.
        buf = DecBuffer { data: garbage_ptr, len: 123 };
        assert_eq!(dec_result(rt, job1, &mut buf), DEC_PENDING);
        assert!(buf.data.is_null() && buf.len == 0);

        // Reentrancy check during advance callback.
        *ud1.reenter_rt.lock().unwrap() = Some(rt as usize);
        assert_eq!(dec_advance(rt, job1, view_of(&json::encode(&WorkBudget::single("candidate_evaluation", 10).to_value()))), DEC_OK);
        *ud1.reenter_rt.lock().unwrap() = None;
        assert_eq!(ud1.reenter_status.load(Ordering::SeqCst), DEC_INVALID_STATE, "reentering runtime from callback must be refused");

        // Result reflects configured "stealth" mode!
        assert_eq!(dec_result(rt, job1, &mut buf), DEC_OK);
        let parsed = DecisionResult::from_value(&json::parse_bytes(std::slice::from_raw_parts(buf.data, buf.len)).unwrap()).unwrap();
        assert_eq!(parsed.proposal.get("mode"), Some(&Value::from("stealth")));
        dec_buffer_free(buf);

        // Deliver outcome via dec_receive -> triggers CCallbackProvider::on_outcome -> api.receive!
        let out_env = decision_envelope(
            messages::OUTCOME,
            "abi:out:1",
            "session:1",
            "host:c",
            "oracle:runtime",
            2,
            2,
            "corr:out:1",
            vec!["world:ev:1".into()],
            Value::map([("provider_id", "c:cb".into()), ("outcome_id", "out:c:1".into()), ("job_id", "cjob:1".into()), ("outcome", "ok".into())]),
        )
        .unwrap();
        assert_eq!(dec_receive(rt, view_of(&out_env.encode())), DEC_OK);
        assert_eq!(ud1.received_count.load(Ordering::SeqCst), 1, "receive callback must be invoked on outcome");

        // Checkpoint & restore invoke api.checkpoint and api.restore!
        let mut cp_buf = DecBuffer { data: std::ptr::null_mut(), len: 0 };
        assert_eq!(dec_checkpoint(rt, &mut cp_buf), DEC_OK);
        assert_eq!(ud1.checkpoint_count.load(Ordering::SeqCst), 1);
        *ud1.configured_mode.lock().unwrap() = "mutated".into();
        assert_eq!(dec_restore(rt, DecView { data: cp_buf.data, len: cp_buf.len }), DEC_OK);
        assert_eq!(ud1.restore_count.load(Ordering::SeqCst), 1);
        assert_eq!(ud1.configured_mode.lock().unwrap().as_str(), "stealth", "restore callback must restore provider state");
        dec_buffer_free(cp_buf);

        // Begin job2 and cancel it -> invokes api.cancel and releases its private handle exactly once.
        let ctx2 = DecisionContext::new("cjob:2", "agent:c", DecisionStage::ActionSelection, 2, 1);
        let mut job2: *mut DecJob = std::ptr::null_mut();
        assert_eq!(dec_begin(rt, prov, view_of(&json::encode(&ctx2.to_value())), &mut job2), DEC_OK);
        assert_eq!(dec_cancel(rt, job2), DEC_OK);
        assert_eq!(ud1.cancel_count.load(Ordering::SeqCst), 1);
        assert_eq!(ud1.release_job_count.load(Ordering::SeqCst), 1);
        // Cancelling an already-cancelled job fails DEC_INVALID_STATE.
        assert_eq!(dec_cancel(rt, job2), DEC_INVALID_STATE);

        dec_release_job(rt, job1);
        dec_release_job(rt, job2);
        dec_release_provider(rt, prov);

        // 5. External endpoint registration -> dec_begin -> dec_poll (canonical nexus::Envelope!) -> dec_receive -> dec_result -> dec_cancel -> dec_poll!
        let ep_desc = ProviderDescriptor::new("remote:c_ep", "1.0.0", &[DecisionStage::ActionSelection]).unwrap();
        let mut ep_prov: *mut DecProvider = std::ptr::null_mut();
        assert_eq!(dec_register_endpoint(rt, view_of(&json::encode(&ep_desc.to_value())), &mut ep_prov), DEC_OK);
        let ep_ctx = DecisionContext::new("epjob:1", "agent:ep", DecisionStage::ActionSelection, 5, 1);
        let mut ep_job: *mut DecJob = std::ptr::null_mut();
        assert_eq!(dec_begin(rt, ep_prov, view_of(&json::encode(&ep_ctx.to_value())), &mut ep_job), DEC_OK);

        // dec_poll MUST drain ExternalEndpointProvider::outbox as canonical nexus::Envelope!
        let mut poll_buf = DecBuffer { data: std::ptr::null_mut(), len: 0 };
        assert_eq!(dec_poll(rt, &mut poll_buf), DEC_OK, "dec_poll must return outbound begin envelope");
        let polled_env = nexus::Envelope::from_value(&json::parse_bytes(std::slice::from_raw_parts(poll_buf.data, poll_buf.len)).unwrap()).unwrap();
        assert_eq!(polled_env.schema_id, messages::envelope_schema(messages::BEGIN));
        assert_eq!(polled_env.destination, "remote:c_ep");
        assert_eq!(polled_env.correlation_id, "epjob:1");
        dec_buffer_free(poll_buf);
        assert_eq!(dec_poll(rt, &mut poll_buf), DEC_EMPTY);

        // Deliver external result via dec_receive using canonical nexus::Envelope!
        let ep_res = DecisionResult::completed(&ep_ctx, "epres:1", ResultKind::ActionProposal, Value::map([("action", "flank".into())]));
        let res_env = decision_envelope(
            messages::RESULT,
            "ep:res:1",
            "session:1",
            "remote:c_ep",
            "oracle:runtime",
            1,
            5,
            "corr:ep:1",
            vec!["ep:ev:1".into()],
            ep_res.to_value(),
        )
        .unwrap();
        assert_eq!(dec_receive(rt, view_of(&res_env.encode())), DEC_OK);
        assert_eq!(dec_result(rt, ep_job, &mut buf), DEC_OK);
        let got_ep = DecisionResult::from_value(&json::parse_bytes(std::slice::from_raw_parts(buf.data, buf.len)).unwrap()).unwrap();
        assert_eq!(got_ep.proposal.get("action"), Some(&Value::from("flank")));
        dec_buffer_free(buf);

        // Unsupported message in dec_receive MUST return DEC_UNSUPPORTED (NEVER DEC_OK!).
        let unsup_env = decision_envelope(
            messages::QUERY,
            "ep:q:1",
            "session:1",
            "remote:c_ep",
            "oracle:runtime",
            2,
            5,
            "epjob:1",
            vec![],
            Value::map([]),
        )
        .unwrap();
        assert_eq!(dec_receive(rt, view_of(&unsup_env.encode())), DEC_UNSUPPORTED);

        // Cancel an endpoint job -> dec_poll emits oracle:decision.cancel envelope!
        let ep_ctx2 = DecisionContext::new("epjob:2", "agent:ep", DecisionStage::ActionSelection, 6, 1);
        let mut ep_job2: *mut DecJob = std::ptr::null_mut();
        assert_eq!(dec_begin(rt, ep_prov, view_of(&json::encode(&ep_ctx2.to_value())), &mut ep_job2), DEC_OK);
        assert_eq!(dec_poll(rt, &mut poll_buf), DEC_OK); // drain begin
        dec_buffer_free(poll_buf);
        assert_eq!(dec_cancel(rt, ep_job2), DEC_OK);
        assert_eq!(dec_poll(rt, &mut poll_buf), DEC_OK, "dec_poll must return outbound cancel envelope");
        let cancel_env = nexus::Envelope::from_value(&json::parse_bytes(std::slice::from_raw_parts(poll_buf.data, poll_buf.len)).unwrap()).unwrap();
        assert_eq!(cancel_env.schema_id, messages::envelope_schema(messages::CANCEL));
        dec_buffer_free(poll_buf);

        // Explicit status error codes: DEC_STALE_CONTEXT, DEC_REVOKED_EPOCH, DEC_BUDGET_EXHAUSTED.
        (*rt).inner.set_frontier("world", "r2");
        let mut stale_ctx = DecisionContext::new("epjob:stale", "agent:ep", DecisionStage::ActionSelection, 6, 1);
        stale_ctx.frontier.insert("world".into(), "r1".into());
        let mut dummy_job: *mut DecJob = std::ptr::null_mut();
        assert_eq!(dec_begin(rt, ep_prov, view_of(&json::encode(&stale_ctx.to_value())), &mut dummy_job), DEC_STALE_CONTEXT);
        assert!(dummy_job.is_null());

        (*rt).inner.grant_lease("agent:ep", "action_selection", "remote:c_ep").unwrap();
        let bad_ep_ctx = DecisionContext::new("epjob:revoked", "agent:ep", DecisionStage::ActionSelection, 6, 99);
        assert_eq!(dec_begin(rt, ep_prov, view_of(&json::encode(&bad_ep_ctx.to_value())), &mut dummy_job), DEC_REVOKED_EPOCH);
        assert!(dummy_job.is_null());

        // Budget overrun returns DEC_BUDGET_EXHAUSTED on dec_advance.
        let mut tiny_ctx = DecisionContext::new("cjob:over", "agent:c", DecisionStage::ActionSelection, 7, 1);
        tiny_ctx.budget = WorkBudget::single("candidate_evaluation", 0);
        let mut prov_b: *mut DecProvider = std::ptr::null_mut();
        let mut ud_b = Box::new(TestUserData::new("c:over"));
        let api_b = make_api(&mut *ud_b);
        assert_eq!(dec_register_callbacks(rt, &api_b, &mut prov_b), DEC_OK);
        let mut job_over: *mut DecJob = std::ptr::null_mut();
        assert_eq!(dec_begin(rt, prov_b, view_of(&json::encode(&tiny_ctx.to_value())), &mut job_over), DEC_OK);
        assert_eq!(dec_advance(rt, job_over, DecView { data: std::ptr::null(), len: 0 }), DEC_BUDGET_EXHAUSTED);
        dec_release_job(rt, job_over);
        dec_release_provider(rt, prov_b);

        dec_release_job(rt, ep_job);
        dec_release_job(rt, ep_job2);
        dec_release_provider(rt, ep_prov);

        // 6. Destroy runtime -> releases remaining private job handles (total 2 jobs = 2 releases!) and calls release_provider exactly once!
        dec_destroy(rt);
        assert_eq!(ud1.release_job_count.load(Ordering::SeqCst), 2, "every private job handle must be released exactly once");
        assert_eq!(ud1.release_provider_count.load(Ordering::SeqCst), 1, "release_provider must be called exactly once on destroy");
    }
}

/// The directory that holds the library this test was built with.
///
/// `cargo test` builds the cdylib with the test but does not copy it up to `target/<profile>`; only `cargo build` does.
/// So it is looked for where the build leaves it, under the nearest ancestor of this test's executable that holds one:
/// the directory itself, `deps/` (the classic layout) and `build/<package>/<unit>/out/` (the build-directory layout, where
/// the library's unit is a sibling of the test's). Of those the most recently built is the one this run built, so an
/// older copy a past `cargo build` left in the profile directory is not preferred over it.
fn library_dir(lib_name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    for dir in exe.ancestors().skip(1) {
        let mut found: Vec<PathBuf> = [dir.to_path_buf(), dir.join("deps")]
            .into_iter()
            .map(|d| d.join(lib_name))
            .filter(|p| p.is_file())
            .collect();
        if let Ok(units) = std::fs::read_dir(dir.join("build").join(env!("CARGO_PKG_NAME"))) {
            found.extend(
                units
                    .flatten()
                    .map(|u| u.path().join("out").join(lib_name))
                    .filter(|p| p.is_file()),
            );
        }
        let built = |p: &PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
        if let Some(newest) = found.into_iter().max_by_key(built) {
            return newest.parent().expect("a file has a directory").to_path_buf();
        }
    }
    panic!("no {lib_name} built under any ancestor of {}", exe.display())
}

/// OR-R03.T3: Compiles and executes a real C11 client (`tests/c_smoke.c`) against `include/decision_sdk.h` and the
/// built `oracle` shared library (`cdylib`).
#[test]
fn or_r03_t3_compiled_c11_client_smoke_test() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    let c_src = manifest_dir.join("tests").join("c_smoke.c");

    #[cfg(target_os = "windows")]
    let lib_name = "oracle.dll";
    #[cfg(target_os = "macos")]
    let lib_name = "liboracle.dylib";
    #[cfg(all(unix, not(target_os = "macos")))]
    let lib_name = "liboracle.so";

    let target_profile_dir = library_dir(lib_name);
    let lib_file = target_profile_dir.join(lib_name);

    let compiler = ["gcc", "clang", "cc"]
        .into_iter()
        .find(|cc| Command::new(cc).arg("--version").output().map(|o| o.status.success()).unwrap_or(false))
        .expect("a C compiler (gcc, clang, or cc) must be available to run the C11 ABI smoke test");

    let unique = format!("oracle_c_smoke_{}", std::process::id());
    #[cfg(target_os = "windows")]
    let out_bin = std::env::temp_dir().join(format!("{unique}.exe"));
    #[cfg(not(target_os = "windows"))]
    let out_bin = std::env::temp_dir().join(&unique);

    let mut compile_cmd = Command::new(compiler);
    compile_cmd
        .arg("-std=c11")
        .arg("-Wall")
        .arg("-Wextra")
        .arg("-Werror")
        .arg("-I")
        .arg(&include_dir)
        .arg(&c_src)
        .arg(&lib_file)
        .arg("-o")
        .arg(&out_bin);
    #[cfg(all(unix, not(target_os = "macos")))]
    compile_cmd.arg(format!("-Wl,-rpath,{}", target_profile_dir.display()));
    #[cfg(target_os = "macos")]
    compile_cmd.arg(format!("-Wl,-rpath,{}", target_profile_dir.display()));

    let compile_out = compile_cmd.output().expect("failed to invoke C compiler");
    assert!(
        compile_out.status.success(),
        "C11 compilation with {compiler} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&compile_out.stdout),
        String::from_utf8_lossy(&compile_out.stderr)
    );

    let mut run_cmd = Command::new(&out_bin);
    #[cfg(target_os = "windows")]
    {
        let existing_path = std::env::var_os("PATH").unwrap_or_default();
        let mut new_path = target_profile_dir.as_os_str().to_os_string();
        new_path.push(";");
        new_path.push(existing_path);
        run_cmd.env("PATH", new_path);
    }
    let run_out = run_cmd.output().expect("failed to run compiled C11 smoke binary");
    let _ = std::fs::remove_file(&out_bin);
    assert!(
        run_out.status.success(),
        "compiled C11 smoke test failed (exit {:?}):\nstdout: {}\nstderr: {}",
        run_out.status.code(),
        String::from_utf8_lossy(&run_out.stdout),
        String::from_utf8_lossy(&run_out.stderr)
    );
}
