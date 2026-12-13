//! Decision provider trait and core provider adapters:
//! - `HostCallbackProvider` (game-native direct callback, D-02)
//! - `RecordedProvider` (deterministic replay of recorded nondeterministic responses, D-25)
//! - `ExternalEndpointProvider` (nonblocking message-based external service adapter, D-05)

use crate::protocol::{
    decode_decision_envelope, decision_envelope, messages, validate_decision_envelope, DecisionContext,
    DecisionResult, DecisionStage, Determinism, JobStatus, ProviderDescriptor, ResultKind, WorkBudget,
};
use nexus::{Envelope, ErrorCode, NexusError, Result, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

/// Core decision provider interface supporting both synchronous and resumable jobs,
/// checkpoints, idempotent outcome adaptation, and same-tick provisional state (spec 7, 11, 19, 20).
pub trait DecisionProvider {
    fn descriptor(&self) -> ProviderDescriptor;

    fn configure(&mut self, _config: &Value) -> Result<()> {
        Ok(())
    }

    /// Starts a job with an immutable context. Immediate providers may compute the result immediately;
    /// resumable providers initialize private continuation state.
    fn begin(&mut self, ctx: &DecisionContext) -> Result<()>;

    /// Advances a job by at most `slice` work units, returning the current result/disposition.
    fn advance(&mut self, job_id: &str, slice: &WorkBudget) -> Result<DecisionResult>;

    /// Cancels a job and discards its continuation state.
    fn cancel(&mut self, _job_id: &str) -> Result<()> {
        Ok(())
    }

    /// Delivers a committed action outcome for adaptation (must be idempotent by `outcome_id`).
    fn on_outcome(&mut self, _outcome_id: &str, _outcome: &Value) -> Result<()> {
        Ok(())
    }

    /// Delivers an inbound protocol message payload to a provider that supports message pumping (spec 17, 18).
    fn receive(&mut self, _job_id: Option<&str>, _message: &Value) -> Result<()> {
        Err(NexusError::new(ErrorCode::Unsupported, "provider does not accept inbound messages"))
    }

    /// Drains any outbound canonical `nexus::Envelope` messages queued by this provider (spec 17, 18).
    fn drain_outbox(&mut self) -> Vec<Envelope> {
        Vec::new()
    }

    /// Releases any provider-private handle associated with a terminal job (spec 17 C ABI `release_job`).
    fn release_job_handle(&mut self, _job_id: &str) {}

    /// Exports private provider state for checkpointing.
    fn export_state(&self) -> Value {
        Value::Null
    }

    /// Restores private provider state from a checkpoint.
    fn restore_state(&mut self, _state: &Value) -> Result<()> {
        Ok(())
    }

    /// Same-tick provisional transaction: snapshot state before provisional work (spec 20, D-27/D-28).
    fn prepare(&mut self, _tx_id: &str) -> Result<()> {
        Ok(())
    }

    /// Commits provisional changes for `tx_id` (idempotent).
    fn commit(&mut self, _tx_id: &str) -> Result<()> {
        Ok(())
    }

    /// Discards provisional changes for `tx_id` and restores pre-prepare state (idempotent).
    fn abort(&mut self, _tx_id: &str) -> Result<()> {
        Ok(())
    }

    fn boxed_clone(&self) -> Box<dyn DecisionProvider>;
}

/// The jobs' contexts as data, for a provider whose only continuation is each job's context.
pub(crate) fn contexts_to_value(contexts: &BTreeMap<String, DecisionContext>) -> Value {
    Value::List(contexts.values().map(DecisionContext::to_value).collect())
}

/// The jobs' contexts read back from `contexts_to_value`'s form.
pub(crate) fn contexts_from_value(v: Option<&Value>) -> Result<BTreeMap<String, DecisionContext>> {
    let items = match v {
        None | Some(Value::Null) => return Ok(BTreeMap::new()),
        Some(Value::List(items)) => items,
        Some(other) => return Err(NexusError::new(ErrorCode::InvalidSchema, format!("a provider's contexts are a list, not {other:?}"))),
    };
    items.iter().map(|c| DecisionContext::from_value(c).map(|c| (c.job_id.clone(), c))).collect()
}

/// Results by key as data, `[{key, result}]`, and back.
fn results_to_value(results: &BTreeMap<String, DecisionResult>) -> Value {
    Value::List(results.iter().map(|(k, r)| Value::map([("key", k.as_str().into()), ("result", r.to_value())])).collect())
}

fn results_from_value(v: Option<&Value>) -> Result<BTreeMap<String, DecisionResult>> {
    let mut out = BTreeMap::new();
    for item in v.and_then(Value::as_list).unwrap_or(&[]) {
        let key = item.get("key").and_then(Value::as_str).ok_or_else(|| NexusError::new(ErrorCode::InvalidSchema, "a stored result names its key"))?;
        let result = DecisionResult::from_value(item.get("result").ok_or_else(|| NexusError::new(ErrorCode::InvalidSchema, "a stored result has its result"))?)?;
        out.insert(key.to_string(), result);
    }
    Ok(out)
}

type CallbackFn = Arc<dyn Fn(&DecisionContext, &WorkBudget) -> Result<DecisionResult> + Send + Sync>;

/// Game-native host callback provider (Phase 3 / D-02).
#[derive(Clone)]
pub struct HostCallbackProvider {
    desc: ProviderDescriptor,
    callback: CallbackFn,
    contexts: BTreeMap<String, DecisionContext>,
    outcomes_seen: BTreeSet<String>,
    provisional_backup: Option<BTreeSet<String>>,
}

impl HostCallbackProvider {
    pub fn new(
        id: &str,
        stages: &[DecisionStage],
        callback: impl Fn(&DecisionContext, &WorkBudget) -> Result<DecisionResult> + Send + Sync + 'static,
    ) -> Result<Self> {
        let desc = ProviderDescriptor::new(id, "1.0.0", stages)?;
        Ok(HostCallbackProvider {
            desc,
            callback: Arc::new(callback),
            contexts: BTreeMap::new(),
            outcomes_seen: BTreeSet::new(),
            provisional_backup: None,
        })
    }
}

impl DecisionProvider for HostCallbackProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        self.desc.clone()
    }

    fn begin(&mut self, ctx: &DecisionContext) -> Result<()> {
        self.contexts.insert(ctx.job_id.clone(), ctx.clone());
        Ok(())
    }

    fn advance(&mut self, job_id: &str, slice: &WorkBudget) -> Result<DecisionResult> {
        let ctx = self
            .contexts
            .get(job_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
        (self.callback)(ctx, slice)
    }

    fn cancel(&mut self, job_id: &str) -> Result<()> {
        self.contexts.remove(job_id);
        Ok(())
    }

    fn on_outcome(&mut self, outcome_id: &str, _outcome: &Value) -> Result<()> {
        self.outcomes_seen.insert(outcome_id.into());
        Ok(())
    }

    /// The jobs' contexts and the outcomes seen (spec 19: a checkpoint holds "job contexts" and the "outcome cursor"),
    /// so a job begun before a checkpoint is advanced after the restore. The callback is the host's code, registered
    /// again with the provider, and is not part of the state.
    fn export_state(&self) -> Value {
        Value::map([
            ("contexts", Value::List(self.contexts.values().map(DecisionContext::to_value).collect())),
            ("outcomes_seen", Value::List(self.outcomes_seen.iter().map(|s| s.as_str().into()).collect())),
        ])
    }

    fn restore_state(&mut self, state: &Value) -> Result<()> {
        if *state == Value::Null {
            return Ok(());
        }
        let list = |k: &str| state.get(k).and_then(Value::as_list).unwrap_or(&[]);
        let contexts = list("contexts").iter().map(DecisionContext::from_value).collect::<Result<Vec<_>>>()?;
        self.contexts = contexts.into_iter().map(|c| (c.job_id.clone(), c)).collect();
        self.outcomes_seen = list("outcomes_seen").iter().filter_map(|v| v.as_str().map(str::to_string)).collect();
        Ok(())
    }

    fn prepare(&mut self, _tx_id: &str) -> Result<()> {
        self.provisional_backup = Some(self.outcomes_seen.clone());
        Ok(())
    }

    fn commit(&mut self, _tx_id: &str) -> Result<()> {
        self.provisional_backup = None;
        Ok(())
    }

    fn abort(&mut self, _tx_id: &str) -> Result<()> {
        if let Some(prev) = self.provisional_backup.take() {
            self.outcomes_seen = prev;
        }
        Ok(())
    }

    fn boxed_clone(&self) -> Box<dyn DecisionProvider> {
        Box::new(self.clone())
    }
}

/// Replays recorded responses from an externally nondeterministic provider without querying it again (spec 19, D-25).
#[derive(Clone)]
pub struct RecordedProvider {
    desc: ProviderDescriptor,
    recordings: BTreeMap<String, DecisionResult>, // keyed by context_hash or job_id
    contexts: BTreeMap<String, DecisionContext>,
}

impl RecordedProvider {
    pub fn new(id: &str, stages: &[DecisionStage]) -> Result<Self> {
        let mut desc = ProviderDescriptor::new(id, "1.0.0", stages)?;
        desc.determinism = Determinism::ExternallyNondeterministic;
        Ok(RecordedProvider { desc, recordings: BTreeMap::new(), contexts: BTreeMap::new() })
    }

    pub fn record(&mut self, key: &str, result: DecisionResult) {
        self.recordings.insert(key.into(), result);
    }
}

impl DecisionProvider for RecordedProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        self.desc.clone()
    }

    fn begin(&mut self, ctx: &DecisionContext) -> Result<()> {
        self.contexts.insert(ctx.job_id.clone(), ctx.clone());
        Ok(())
    }

    /// The jobs' contexts and the recordings (spec 19: "job contexts", and a replay "shall consume its recorded
    /// responses").
    fn export_state(&self) -> Value {
        Value::map([("contexts", contexts_to_value(&self.contexts)), ("recordings", results_to_value(&self.recordings))])
    }

    /// Reads `export_state`'s form whole before replacing anything; `Null` restores no jobs and keeps the recordings.
    fn restore_state(&mut self, state: &Value) -> Result<()> {
        if *state == Value::Null {
            self.contexts.clear();
            return Ok(());
        }
        let contexts = contexts_from_value(state.get("contexts"))?;
        let recordings = results_from_value(state.get("recordings"))?;
        self.contexts = contexts;
        self.recordings = recordings;
        Ok(())
    }

    fn advance(&mut self, job_id: &str, _slice: &WorkBudget) -> Result<DecisionResult> {
        let ctx = self
            .contexts
            .get(job_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
        let hash = ctx.context_hash();
        if let Some(rec) = self.recordings.get(&hash).or_else(|| self.recordings.get(job_id)) {
            let mut out = rec.clone();
            out.job_id = ctx.job_id.clone();
            out.decision_epoch = ctx.decision_epoch;
            Ok(out)
        } else {
            Ok(DecisionResult::no_decision(ctx, &format!("rec:miss:{job_id}"), "NO_RECORDED_RESPONSE"))
        }
    }

    fn boxed_clone(&self) -> Box<dyn DecisionProvider> {
        Box::new(self.clone())
    }
}

/// Nonblocking message-pump adapter for an external/remote decision service over canonical `nexus::Envelope`
/// (ORACLE §18, D-05, D-24; Rule 2: one shared envelope).
#[derive(Clone)]
pub struct ExternalEndpointProvider {
    desc: ProviderDescriptor,
    pub outbox: VecDeque<Envelope>,
    contexts: BTreeMap<String, DecisionContext>,
    received_results: BTreeMap<String, DecisionResult>,
    next_seq: u64,
}

impl ExternalEndpointProvider {
    pub fn new(desc: ProviderDescriptor) -> Self {
        ExternalEndpointProvider {
            desc,
            outbox: VecDeque::new(),
            contexts: BTreeMap::new(),
            received_results: BTreeMap::new(),
            next_seq: 1,
        }
    }

    /// Delivers a canonical inbound `nexus::Envelope` (`oracle:decision.result`) from the external service,
    /// validating protocol/schema versions and sender identity (ORACLE §18: "Authenticate the sender").
    pub fn deliver_envelope(&mut self, env: &Envelope) -> Result<()> {
        validate_decision_envelope(env)?;
        if env.source != self.desc.id {
            return Err(NexusError::new(
                ErrorCode::NotAuthorised,
                format!("envelope source {} does not match registered endpoint {}", env.source, self.desc.id),
            ));
        }
        let msg_type = messages::from_envelope_schema(&env.schema_id)?;
        if msg_type == messages::RESULT {
            let res = DecisionResult::from_value(&env.payload)?;
            self.received_results.insert(res.job_id.clone(), res);
            Ok(())
        } else {
            Err(NexusError::new(
                ErrorCode::Unsupported,
                format!("external endpoint {} does not accept inbound message {msg_type}", self.desc.id),
            ))
        }
    }

    /// Decodes a canonical `nexus::Envelope` or explicitly migrates a legacy v0 `DecisionMessage` JSON payload
    /// and delivers it via [`deliver_envelope`](Self::deliver_envelope).
    pub fn deliver_value(&mut self, v: &Value) -> Result<()> {
        let (env, _) = decode_decision_envelope(v)?;
        self.deliver_envelope(&env)
    }

    pub fn poll_outbox(&mut self) -> Option<Envelope> {
        self.outbox.pop_front()
    }
}

impl DecisionProvider for ExternalEndpointProvider {
    fn descriptor(&self) -> ProviderDescriptor {
        self.desc.clone()
    }

    fn begin(&mut self, ctx: &DecisionContext) -> Result<()> {
        self.contexts.insert(ctx.job_id.clone(), ctx.clone());
        let seq = self.next_seq;
        self.next_seq += 1;
        let env = decision_envelope(
            messages::BEGIN,
            &format!("ext:begin:{seq}"),
            "session:1",
            "oracle:runtime",
            &self.desc.id,
            seq,
            ctx.logical_tick,
            &ctx.job_id,
            Vec::new(),
            ctx.to_value(),
        )?;
        self.outbox.push_back(env);
        Ok(())
    }

    fn advance(&mut self, job_id: &str, _slice: &WorkBudget) -> Result<DecisionResult> {
        let ctx = self
            .contexts
            .get(job_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
        if let Some(res) = self.received_results.get(job_id) {
            return Ok(res.clone());
        }
        let mut waiting = DecisionResult::completed(ctx, &format!("wait:{job_id}"), ResultKind::Wait, Value::Null);
        waiting.status = JobStatus::WaitingInput;
        waiting.reason_code = "AWAITING_EXTERNAL".into();
        Ok(waiting)
    }

    fn cancel(&mut self, job_id: &str) -> Result<()> {
        let removed = self.contexts.remove(job_id);
        let (tick, epoch) = removed.as_ref().map_or((0, 0), |c| (c.logical_tick, c.decision_epoch));
        let seq = self.next_seq;
        self.next_seq += 1;
        let env = decision_envelope(
            messages::CANCEL,
            &format!("ext:cancel:{seq}"),
            "session:1",
            "oracle:runtime",
            &self.desc.id,
            seq,
            tick,
            job_id,
            Vec::new(),
            Value::map([("job_id", job_id.into()), ("decision_epoch", Value::Int(epoch as i64))]),
        )?;
        self.outbox.push_back(env);
        Ok(())
    }

    fn receive(&mut self, _job_id: Option<&str>, message: &Value) -> Result<()> {
        self.deliver_value(message)
    }

    fn drain_outbox(&mut self) -> Vec<Envelope> {
        self.outbox.drain(..).collect()
    }

    /// The jobs' contexts, the results received, the canonical `nexus::Envelope` messages not yet sent and the message
    /// sequence (spec 19: "outstanding requests"), so a request begun before a checkpoint is still sent, and still
    /// answered, after it.
    fn export_state(&self) -> Value {
        Value::map([
            ("contexts", contexts_to_value(&self.contexts)),
            ("received_results", results_to_value(&self.received_results)),
            ("outbox", Value::List(self.outbox.iter().map(Envelope::to_value).collect())),
            ("next_seq", Value::Int(self.next_seq as i64)),
        ])
    }

    /// Reads `export_state`'s form whole before replacing anything (migrating legacy v0 outbox JSON entries into
    /// canonical `nexus::Envelope`s); `Null` restores no jobs.
    fn restore_state(&mut self, state: &Value) -> Result<()> {
        if *state == Value::Null {
            self.contexts.clear();
            self.received_results.clear();
            self.outbox.clear();
            return Ok(());
        }
        let contexts = contexts_from_value(state.get("contexts"))?;
        let received = results_from_value(state.get("received_results"))?;
        let outbox = state
            .get("outbox")
            .and_then(Value::as_list)
            .unwrap_or(&[])
            .iter()
            .map(|v| decode_decision_envelope(v).map(|(env, _)| env))
            .collect::<Result<VecDeque<_>>>()?;
        let next_seq = match state.get("next_seq") {
            Some(Value::Int(n)) if *n >= 1 => *n as u64,
            other => return Err(NexusError::new(ErrorCode::InvalidSchema, format!("next_seq must be a positive integer, not {other:?}"))),
        };
        self.contexts = contexts;
        self.received_results = received;
        self.outbox = outbox;
        self.next_seq = next_seq;
        Ok(())
    }

    fn boxed_clone(&self) -> Box<dyn DecisionProvider> {
        Box::new(self.clone())
    }
}
