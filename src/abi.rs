//! Native C ABI implementing `include/decision_sdk.h` (spec 17, D-04, D-32).
//! Panics never cross the ABI boundary; buffers are owned by the library and freed with `dec_buffer_free`.

use crate::protocol::{decode_decision_envelope, messages, DecisionContext, DecisionResult, DecisionStage, JobStatus, ProviderDescriptor, WorkBudget};
use crate::provider::{DecisionProvider, ExternalEndpointProvider};
use crate::runtime::DecisionRuntime;
use nexus::{json, ErrorCode, NexusError, Result, Value};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};

pub const DEC_ABI_VERSION: u32 = 1;
pub const DEC_OK: i32 = 0;
pub const DEC_PENDING: i32 = 1;
pub const DEC_EMPTY: i32 = 2;
pub const DEC_INVALID_ARGUMENT: i32 = 3;
pub const DEC_INVALID_STATE: i32 = 4;
pub const DEC_UNSUPPORTED: i32 = 5;
pub const DEC_STALE_CONTEXT: i32 = 6;
pub const DEC_REVOKED_EPOCH: i32 = 7;
pub const DEC_BUDGET_EXHAUSTED: i32 = 8;
pub const DEC_BACKPRESSURE: i32 = 9;
pub const DEC_INTERNAL_ERROR: i32 = 99;

pub type DecStatus = i32;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DecView {
    pub data: *const u8,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DecBuffer {
    pub data: *mut u8,
    pub len: usize,
}

impl DecBuffer {
    fn empty() -> DecBuffer {
        DecBuffer { data: std::ptr::null_mut(), len: 0 }
    }

    fn from_string(s: String) -> DecBuffer {
        let mut b = s.into_bytes().into_boxed_slice();
        let len = b.len();
        let data = b.as_mut_ptr();
        std::mem::forget(b);
        DecBuffer { data, len }
    }
}

/// SDK-owned writer valid only during a callback invocation.
pub struct DecWriter {
    pub messages: Vec<String>,
}

#[no_mangle]
pub unsafe extern "C" fn dec_write(writer: *mut DecWriter, message: DecView) -> DecStatus {
    if writer.is_null() || (message.data.is_null() && message.len != 0) {
        return DEC_INVALID_ARGUMENT;
    }
    let bytes = if message.len == 0 { &[] } else { std::slice::from_raw_parts(message.data, message.len) };
    match std::str::from_utf8(bytes) {
        Ok(s) => {
            (*writer).messages.push(s.to_string());
            DEC_OK
        }
        Err(_) => DEC_INVALID_ARGUMENT,
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DecProviderApiV1 {
    pub abi_version: u32,
    pub struct_size: u32,
    pub user_data: *mut c_void,
    pub describe: Option<unsafe extern "C" fn(*mut c_void, *mut DecWriter) -> DecStatus>,
    pub configure: Option<unsafe extern "C" fn(*mut c_void, DecView) -> DecStatus>,
    pub begin: Option<unsafe extern "C" fn(*mut c_void, DecView, *mut *mut c_void) -> DecStatus>,
    pub advance: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, DecView, *mut DecWriter) -> DecStatus>,
    pub receive: Option<unsafe extern "C" fn(*mut c_void, *mut c_void, DecView) -> DecStatus>,
    pub cancel: Option<unsafe extern "C" fn(*mut c_void, *mut c_void) -> DecStatus>,
    pub checkpoint: Option<unsafe extern "C" fn(*mut c_void, *mut DecWriter) -> DecStatus>,
    pub restore: Option<unsafe extern "C" fn(*mut c_void, DecView) -> DecStatus>,
    pub release_job: Option<unsafe extern "C" fn(*mut c_void, *mut c_void)>,
    pub release_provider: Option<unsafe extern "C" fn(*mut c_void)>,
}

struct CCallbackProvider {
    api: DecProviderApiV1,
    desc: ProviderDescriptor,
    job_handles: std::collections::BTreeMap<String, usize>,
    owned: bool,
}

impl Drop for CCallbackProvider {
    fn drop(&mut self) {
        if self.owned {
            if let Some(rel_job) = self.api.release_job {
                for (_, h) in std::mem::take(&mut self.job_handles) {
                    unsafe { rel_job(self.api.user_data, h as *mut c_void) };
                }
            }
            if let Some(rel_prov) = self.api.release_provider {
                unsafe { rel_prov(self.api.user_data) };
            }
        }
    }
}

impl DecisionProvider for CCallbackProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        self.desc.clone()
    }

    fn begin(&mut self, ctx: &DecisionContext) -> Result<()> {
        let Some(begin_fn) = self.api.begin else {
            return Err(NexusError::new(ErrorCode::Unsupported, "C provider missing begin callback"));
        };
        let encoded = json::encode(&ctx.to_value());
        let mut handle: *mut c_void = std::ptr::null_mut();
        let st = unsafe { begin_fn(self.api.user_data, DecView { data: encoded.as_ptr(), len: encoded.len() }, &mut handle) };
        if st != DEC_OK {
            return Err(NexusError::new(ErrorCode::Internal, format!("C begin failed with status {st}")));
        }
        self.job_handles.insert(ctx.job_id.clone(), handle as usize);
        Ok(())
    }

    fn advance(&mut self, job_id: &str, slice: &WorkBudget) -> Result<DecisionResult> {
        let Some(adv_fn) = self.api.advance else {
            return Err(NexusError::new(ErrorCode::Unsupported, "C provider missing advance callback"));
        };
        let handle = self
            .job_handles
            .get(job_id)
            .copied()
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown C job {job_id}")))?;
        let budget_json = json::encode(&slice.to_value());
        let mut writer = DecWriter { messages: Vec::new() };
        let st = unsafe {
            adv_fn(
                self.api.user_data,
                handle as *mut c_void,
                DecView { data: budget_json.as_ptr(), len: budget_json.len() },
                &mut writer,
            )
        };
        if st != DEC_OK {
            return Err(NexusError::new(ErrorCode::Internal, format!("C advance failed with status {st}")));
        }
        let msg = writer
            .messages
            .pop()
            .ok_or_else(|| NexusError::new(ErrorCode::InvalidSchema, "C advance wrote no result"))?;
        let val = json::parse(&msg)?;
        DecisionResult::from_value(&val)
    }

    fn cancel(&mut self, job_id: &str) -> Result<()> {
        if let Some(h) = self.job_handles.remove(job_id) {
            if let Some(cancel_fn) = self.api.cancel {
                unsafe { cancel_fn(self.api.user_data, h as *mut c_void) };
            }
            if let Some(rel_job) = self.api.release_job {
                unsafe { rel_job(self.api.user_data, h as *mut c_void) };
            }
        }
        Ok(())
    }

    fn boxed_clone(&self) -> Box<dyn DecisionProvider> {
        Box::new(CCallbackProvider {
            api: self.api,
            desc: self.desc.clone(),
            job_handles: std::collections::BTreeMap::new(),
            owned: false,
        })
    }
}

pub struct DecRuntime {
    pub inner: DecisionRuntime,
    pub outbox: VecDeque<String>,
}

pub struct DecProvider {
    pub id: String,
}

pub struct DecJob {
    pub job_id: String,
}

unsafe fn view_bytes<'a>(v: DecView) -> std::result::Result<&'a [u8], DecStatus> {
    if v.data.is_null() && v.len != 0 {
        return Err(DEC_INVALID_ARGUMENT);
    }
    Ok(if v.len == 0 { &[] } else { std::slice::from_raw_parts(v.data, v.len) })
}

fn err_status(e: &NexusError) -> DecStatus {
    match e.code {
        ErrorCode::InvalidSchema => DEC_INVALID_ARGUMENT,
        ErrorCode::InvalidTransition => DEC_INVALID_STATE,
        ErrorCode::Unsupported | ErrorCode::MissingCapability => DEC_UNSUPPORTED,
        ErrorCode::StaleCursor => DEC_STALE_CONTEXT,
        ErrorCode::NotAuthorised => DEC_REVOKED_EPOCH,
        ErrorCode::WorkLimitReached => DEC_BUDGET_EXHAUSTED,
        _ => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub extern "C" fn dec_abi_version() -> u32 {
    DEC_ABI_VERSION
}

#[no_mangle]
pub unsafe extern "C" fn dec_create(config: DecView, out: *mut *mut DecRuntime) -> DecStatus {
    if out.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    *out = std::ptr::null_mut();
    let bytes = match view_bytes(config) {
        Ok(b) => b,
        Err(c) => return c,
    };
    match catch_unwind(AssertUnwindSafe(|| -> Result<DecRuntime> {
        let v = if bytes.is_empty() { Value::map([]) } else { json::parse_bytes(bytes)? };
        let seed = v.get("seed").and_then(Value::as_int).unwrap_or(1) as u64;
        Ok(DecRuntime { inner: DecisionRuntime::new(seed), outbox: VecDeque::new() })
    })) {
        Ok(Ok(rt)) => {
            *out = Box::into_raw(Box::new(rt));
            DEC_OK
        }
        Ok(Err(e)) => err_status(&e),
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_register_callbacks(
    r: *mut DecRuntime,
    api: *const DecProviderApiV1,
    out: *mut *mut DecProvider,
) -> DecStatus {
    if r.is_null() || api.is_null() || out.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    *out = std::ptr::null_mut();
    let copied = *api;
    if copied.abi_version != DEC_ABI_VERSION || copied.struct_size as usize != std::mem::size_of::<DecProviderApiV1>() {
        return DEC_INVALID_ARGUMENT;
    }
    match catch_unwind(AssertUnwindSafe(|| -> Result<String> {
        let desc = if let Some(desc_fn) = copied.describe {
            let mut writer = DecWriter { messages: Vec::new() };
            let st = desc_fn(copied.user_data, &mut writer);
            if st != DEC_OK {
                return Err(NexusError::new(ErrorCode::Internal, format!("describe failed {st}")));
            }
            let s = writer.messages.pop().ok_or_else(|| NexusError::new(ErrorCode::InvalidSchema, "empty describe"))?;
            ProviderDescriptor::from_value(&json::parse(&s)?)?
        } else {
            ProviderDescriptor::new("c:provider", "1.0.0", &[DecisionStage::ActionSelection])?
        };
        let id = desc.id.clone();
        let prov = CCallbackProvider { api: copied, desc, job_handles: std::collections::BTreeMap::new(), owned: true };
        (*r).inner.register_provider(Box::new(prov))?;
        Ok(id)
    })) {
        Ok(Ok(id)) => {
            *out = Box::into_raw(Box::new(DecProvider { id }));
            DEC_OK
        }
        Ok(Err(e)) => err_status(&e),
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_register_endpoint(
    r: *mut DecRuntime,
    descriptor: DecView,
    out: *mut *mut DecProvider,
) -> DecStatus {
    if r.is_null() || out.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    *out = std::ptr::null_mut();
    let bytes = match view_bytes(descriptor) {
        Ok(b) => b,
        Err(c) => return c,
    };
    match catch_unwind(AssertUnwindSafe(|| -> Result<String> {
        let desc = ProviderDescriptor::from_value(&json::parse_bytes(bytes)?)?;
        let id = desc.id.clone();
        (*r).inner.register_provider(Box::new(ExternalEndpointProvider::new(desc)))?;
        Ok(id)
    })) {
        Ok(Ok(id)) => {
            *out = Box::into_raw(Box::new(DecProvider { id }));
            DEC_OK
        }
        Ok(Err(e)) => err_status(&e),
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_begin(
    r: *mut DecRuntime,
    p: *mut DecProvider,
    context: DecView,
    out: *mut *mut DecJob,
) -> DecStatus {
    if r.is_null() || p.is_null() || out.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    *out = std::ptr::null_mut();
    let bytes = match view_bytes(context) {
        Ok(b) => b,
        Err(c) => return c,
    };
    match catch_unwind(AssertUnwindSafe(|| -> Result<String> {
        let ctx = DecisionContext::from_value(&json::parse_bytes(bytes)?)?;
        let jid = ctx.job_id.clone();
        (*r).inner.begin_job(&(*p).id, ctx)?;
        Ok(jid)
    })) {
        Ok(Ok(job_id)) => {
            *out = Box::into_raw(Box::new(DecJob { job_id }));
            DEC_OK
        }
        Ok(Err(e)) => err_status(&e),
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_advance(r: *mut DecRuntime, job: *mut DecJob, budget: DecView) -> DecStatus {
    if r.is_null() || job.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    let bytes = match view_bytes(budget) {
        Ok(b) => b,
        Err(c) => return c,
    };
    match catch_unwind(AssertUnwindSafe(|| -> Result<JobStatus> {
        let wb = if bytes.is_empty() { WorkBudget::default() } else { WorkBudget::from_value(&json::parse_bytes(bytes)?)? };
        let res = (*r).inner.advance_job(&(*job).job_id, &wb)?;
        Ok(res.status)
    })) {
        Ok(Ok(JobStatus::BudgetExhausted)) => DEC_BUDGET_EXHAUSTED,
        Ok(Ok(_)) => DEC_OK,
        Ok(Err(e)) => err_status(&e),
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_receive(r: *mut DecRuntime, message: DecView) -> DecStatus {
    if r.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    let bytes = match view_bytes(message) {
        Ok(b) => b,
        Err(c) => return c,
    };
    match catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        let (env, _) = decode_decision_envelope(&json::parse_bytes(bytes)?)?;
        let msg_type = messages::from_envelope_schema(&env.schema_id)?;
        if msg_type == messages::RESULT {
            let res = DecisionResult::from_value(&env.payload)?;
            (*r).inner.accept_external_result_traced(res, Some(env.correlation_id), &env.causation_refs)?;
        }
        Ok(())
    })) {
        Ok(Ok(())) => DEC_OK,
        Ok(Err(e)) => err_status(&e),
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_poll(r: *mut DecRuntime, out: *mut DecBuffer) -> DecStatus {
    if r.is_null() || out.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    *out = DecBuffer::empty();
    match catch_unwind(AssertUnwindSafe(|| {
        if let Some(m) = (*r).outbox.pop_front() {
            *out = DecBuffer::from_string(m);
            DEC_OK
        } else {
            DEC_EMPTY
        }
    })) {
        Ok(st) => st,
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_result(r: *mut DecRuntime, job: *mut DecJob, out: *mut DecBuffer) -> DecStatus {
    if r.is_null() || job.is_null() || out.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    *out = DecBuffer::empty();
    match catch_unwind(AssertUnwindSafe(|| {
        match (*r).inner.get_result(&(*job).job_id) {
            Some(res) => {
                *out = DecBuffer::from_string(json::encode(&res.to_value()));
                DEC_OK
            }
            None => DEC_PENDING,
        }
    })) {
        Ok(st) => st,
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_cancel(r: *mut DecRuntime, job: *mut DecJob) -> DecStatus {
    if r.is_null() || job.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    match catch_unwind(AssertUnwindSafe(|| (*r).inner.cancel_job(&(*job).job_id))) {
        Ok(Ok(())) => DEC_OK,
        Ok(Err(e)) => err_status(&e),
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_checkpoint(r: *mut DecRuntime, out: *mut DecBuffer) -> DecStatus {
    if r.is_null() || out.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    *out = DecBuffer::empty();
    match catch_unwind(AssertUnwindSafe(|| {
        let cp = (*r).inner.export_checkpoint();
        *out = DecBuffer::from_string(json::encode(&cp));
    })) {
        Ok(()) => DEC_OK,
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_restore(r: *mut DecRuntime, checkpoint: DecView) -> DecStatus {
    if r.is_null() {
        return DEC_INVALID_ARGUMENT;
    }
    let bytes = match view_bytes(checkpoint) {
        Ok(b) => b,
        Err(c) => return c,
    };
    match catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        let v = json::parse_bytes(bytes)?;
        (*r).inner.restore_checkpoint(&v)
    })) {
        Ok(Ok(())) => DEC_OK,
        Ok(Err(e)) => err_status(&e),
        Err(_) => DEC_INTERNAL_ERROR,
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_release_job(_r: *mut DecRuntime, job: *mut DecJob) {
    if !job.is_null() {
        drop(Box::from_raw(job));
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_destroy(r: *mut DecRuntime) {
    if !r.is_null() {
        drop(Box::from_raw(r));
    }
}

#[no_mangle]
pub unsafe extern "C" fn dec_buffer_free(buffer: DecBuffer) {
    if !buffer.data.is_null() {
        let slice = std::ptr::slice_from_raw_parts_mut(buffer.data, buffer.len);
        drop(Box::from_raw(slice));
    }
}
