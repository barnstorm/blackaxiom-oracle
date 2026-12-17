//! Optional decision runtime: provider lifecycle, authority/lease fencing, job scheduling,
//! deduplication, same-tick provisional transactions, checkpoint/restore, and read-only inspection
//! (spec 6, 7, 11, 12, 19, 20, 25, 26).

use crate::profile::DecisionProfile;
use crate::protocol::{
    bad, DecisionContext, DecisionResult, JobStatus, ProviderDescriptor, ProviderLifecycle, WorkBudget,
};
use crate::provider::DecisionProvider;
use nexus::message::{req, req_int, req_str};
use nexus::{json, ErrorCode, NexusError, Result, Tick, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Revocable decision lease for a `(subject_id, scope)` with monotonic fencing epoch (spec 6, D-08, D-16, D-17).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionLease {
    pub subject_id: String,
    pub scope: String,
    pub provider_id: String,
    pub epoch: u64,
    pub active: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionTrace {
    pub job_id: String,
    pub subject_id: String,
    pub provider_id: String,
    pub context_hash: String,
    pub result_id: String,
    pub status: JobStatus,
    pub reason_code: String,
    /// Cumulative work consumed by the job at this trace, per work unit (ORACLE §10, §12, §25; OR-R01.T4).
    pub work_used: BTreeMap<String, u64>,
    /// Logical tick at which this trace was recorded (NEXUS §10; NX-R01.T3).
    pub tick: Tick,
    /// Observer scope governing visibility of this decision event (ORACLE §9, NEXUS §8).
    pub observer_scope: String,
    /// Correlation identifier linking this decision trace across parts (NEXUS §5, §20; NX-R01.T3).
    pub correlation_id: Option<String>,
    /// Causal event references that triggered or preceded this decision trace (NEXUS §10; NX-R01.T3).
    pub cause_event_ids: Vec<String>,
}

fn merge_causes(target: &mut Vec<String>, extra: &[String]) {
    for c in extra {
        if !c.is_empty() && !target.iter().any(|existing| existing == c) {
            target.push(c.clone());
        }
    }
}

fn effective_observer_scope(ctx: &DecisionContext) -> String {
    if ctx.observer_scope.is_empty() {
        ctx.subject_id.clone()
    } else {
        ctx.observer_scope.clone()
    }
}

struct RegisteredProvider {
    provider: Box<dyn DecisionProvider>,
    lifecycle: ProviderLifecycle,
}

impl Clone for RegisteredProvider {
    fn clone(&self) -> Self {
        RegisteredProvider { provider: self.provider.boxed_clone(), lifecycle: self.lifecycle }
    }
}

/// What makes a scheduled job due or triggers reevaluation (spec 11.2, OR-02.T3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobTrigger {
    /// Periodically due every `every_ticks` ticks (must be >= 1).
    Interval { every_ticks: Tick },
    /// Must start at or before `tick`, otherwise expired.
    Deadline { tick: Tick },
    /// Reevaluates when a confirmed outcome delivered via `deliver_outcome` differs from `predicted`.
    UnexpectedOutcome { predicted: Value },
    /// Becomes due immediately when an event with matching `event_type` is notified.
    Event { event_type: String },
}

impl JobTrigger {
    /// As data: one key naming the kind, `{"interval": n}`, `{"deadline": t}`, `{"unexpected_outcome": predicted}` or
    /// `{"event": type}`.
    pub fn to_value(&self) -> Value {
        match self {
            JobTrigger::Interval { every_ticks } => Value::map([("interval", Value::Int(*every_ticks))]),
            JobTrigger::Deadline { tick } => Value::map([("deadline", Value::Int(*tick))]),
            JobTrigger::UnexpectedOutcome { predicted } => Value::map([("unexpected_outcome", predicted.clone())]),
            JobTrigger::Event { event_type } => Value::map([("event", event_type.as_str().into())]),
        }
    }

    /// From `to_value`'s form; anything else is refused with `InvalidSchema`.
    pub fn from_value(v: &Value) -> Result<Self> {
        let Some(m) = v.as_map().filter(|m| m.len() == 1) else {
            return Err(bad(&format!("a trigger is one of interval, deadline, unexpected_outcome or event: {v:?}")));
        };
        let (kind, value) = m.iter().next().unwrap();
        match (kind.as_str(), value) {
            ("interval", Value::Int(n)) if *n >= 1 => Ok(JobTrigger::Interval { every_ticks: *n }),
            ("interval", _) => Err(bad(&format!("an interval trigger is an integer of at least 1 tick, not {value:?}"))),
            ("deadline", Value::Int(t)) => Ok(JobTrigger::Deadline { tick: *t }),
            ("unexpected_outcome", predicted) => Ok(JobTrigger::UnexpectedOutcome { predicted: predicted.clone() }),
            ("event", Value::Str(event_type)) => Ok(JobTrigger::Event { event_type: event_type.to_string() }),
            _ => Err(bad(&format!("not a trigger: {v:?}"))),
        }
    }
}

/// A queued decision job with its priority, schedule ticks, triggers, and causal trace metadata (spec 11.2, 12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScheduledJob {
    pub provider_id: String,
    pub context: DecisionContext,
    pub priority: i64,
    pub due_tick: Tick,
    pub enqueued_tick: Tick,
    pub triggers: Vec<JobTrigger>,
    pub correlation_id: Option<String>,
    pub cause_event_ids: Vec<String>,
}

impl ScheduledJob {
    pub fn new(provider_id: &str, context: DecisionContext, priority: i64, due_tick: Tick, enqueued_tick: Tick) -> Self {
        ScheduledJob {
            provider_id: provider_id.into(),
            context,
            priority,
            due_tick,
            enqueued_tick,
            triggers: Vec::new(),
            correlation_id: None,
            cause_event_ids: Vec::new(),
        }
    }

    pub fn with_trigger(mut self, trigger: JobTrigger) -> Self {
        self.triggers.push(trigger);
        self
    }

    pub fn with_triggers(mut self, triggers: Vec<JobTrigger>) -> Self {
        self.triggers.extend(triggers);
        self
    }

    pub fn with_correlation(mut self, correlation_id: impl Into<String>) -> Self {
        self.correlation_id = Some(correlation_id.into());
        self
    }

    pub fn with_causation(mut self, cause_event_ids: Vec<String>) -> Self {
        self.cause_event_ids = cause_event_ids;
        self
    }
}

/// Confirmed action outcome delivered through `deliver_outcome`, separate from any proposed/predicted result (spec 10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmedOutcome {
    pub outcome_id: String,
    pub provider_id: String,
    pub subject_id: Option<String>,
    pub job_id: Option<String>,
    pub outcome: Value,
    pub tick: Tick,
}

#[derive(Clone, Debug)]
struct JobRecord {
    provider_id: String,
    context: DecisionContext,
    context_hash: String,
    status: JobStatus,
    work_used: BTreeMap<String, u64>,
    result: Option<DecisionResult>,
    cancelled: bool,
    priority: i64,
    triggers: Vec<JobTrigger>,
    /// The code of the error that failed the job, kept for its receipt (NEXUS 20: stable codes).
    failure: Option<ErrorCode>,
    /// Authoritative reason code for the job's current disposition (overrides any prior partial result on
    /// cancellation, failure, or budget overrun; ORACLE §10, §25; OR-R01.T4).
    reason_code: Option<String>,
    /// Correlation identifier from the initiating/driving contract operation (NEXUS §5, §20; NX-R01.T3).
    correlation_id: Option<String>,
    /// Causal event references carried onto traces emitted by this job (NEXUS §10; NX-R01.T3).
    cause_event_ids: Vec<String>,
}

/// Read-only runtime snapshot for diagnostics and inspection (spec 25, 12, D-34).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeInspector {
    pub provider_count: usize,
    pub active_leases: usize,
    pub pending_jobs: usize,
    pub completed_jobs: usize,
    pub accepted_results: usize,
    pub queue_depth: usize,
    pub oldest_job_age: Tick,
    pub failed_providers: Vec<String>,
}

/// Coordinates providers, leases, jobs, scheduling triggers, provisional transactions, and checkpoints.
#[derive(Clone)]
pub struct DecisionRuntime {
    pub seed: u64,
    providers: BTreeMap<String, RegisteredProvider>,
    leases: BTreeMap<(String, String), DecisionLease>,
    jobs: BTreeMap<String, JobRecord>,
    queue: Vec<ScheduledJob>,
    live_frontiers: BTreeMap<String, String>,
    /// Deduplication map of accepted result IDs to canonical payload hash (D-24, NEXUS §9).
    accepted_result_ids: BTreeMap<String, String>,
    /// Deduplication map of applied outcome IDs to canonical payload hash (spec 18, NEXUS §9; OR-R02.T2).
    applied_outcomes: BTreeMap<String, String>,
    /// Confirmed outcomes delivered via `deliver_outcome`, distinct from proposals (spec 10, OR-02.T3).
    confirmed_outcomes: Vec<ConfirmedOutcome>,
    traces: Vec<DecisionTrace>,
    active_tx: Option<(String, BTreeMap<String, JobRecord>, BTreeMap<String, String>, Vec<ScheduledJob>)>,
    nexus_receipts: BTreeMap<String, (String, nexus::Receipt)>,
    current_tick: Tick,
    aging_rate: i64,
    last_scheduled_subject: Option<String>,
    next_auto_seq: u64,
}

impl DecisionRuntime {
    pub fn new(seed: u64) -> Self {
        DecisionRuntime {
            seed,
            providers: BTreeMap::new(),
            leases: BTreeMap::new(),
            jobs: BTreeMap::new(),
            queue: Vec::new(),
            live_frontiers: BTreeMap::new(),
            accepted_result_ids: BTreeMap::new(),
            applied_outcomes: BTreeMap::new(),
            confirmed_outcomes: Vec::new(),
            traces: Vec::new(),
            active_tx: None,
            nexus_receipts: BTreeMap::new(),
            current_tick: 0,
            aging_rate: 1,
            last_scheduled_subject: None,
            next_auto_seq: 1,
        }
    }

    // ---------------------------------------------------------------- providers & profiles

    pub fn register_provider(&mut self, provider: Box<dyn DecisionProvider>) -> Result<()> {
        let desc = provider.descriptor();
        if self.providers.contains_key(&desc.id) {
            return Err(NexusError::new(ErrorCode::DuplicateConflict, format!("provider {} already registered", desc.id)));
        }
        nexus::message::negotiate((nexus::PROTOCOL, nexus::PROTOCOL), (desc.protocol_min, desc.protocol_max))?;
        self.providers.insert(desc.id, RegisteredProvider { provider, lifecycle: ProviderLifecycle::Ready });
        Ok(())
    }

    pub fn provider_lifecycle(&self, id: &str) -> Option<ProviderLifecycle> {
        self.providers.get(id).map(|p| p.lifecycle)
    }

    pub fn descriptors(&self) -> BTreeMap<String, ProviderDescriptor> {
        self.providers.iter().map(|(id, p)| (id.clone(), p.provider.descriptor())).collect()
    }

    pub fn validate_profile(&self, profile: &DecisionProfile, available_caps: &BTreeSet<String>) -> Result<Vec<String>> {
        profile.validate(&self.descriptors(), available_caps)
    }

    /// Configures a registered provider at a safe boundary (ORACLE §7, §18 `decision.configure`; OR-R02.T5).
    /// Refuses unknown providers (`UnknownReference`), failed/stopped providers (`ProviderUnavailable`), and
    /// reconfiguration mid-transaction or while the provider has active non-terminal jobs (`InvalidTransition`).
    pub fn configure_provider(&mut self, provider_id: &str, config: &Value) -> Result<ProviderLifecycle> {
        if self.active_tx.is_some() {
            return Err(NexusError::new(
                ErrorCode::InvalidTransition,
                format!("cannot configure provider {provider_id} while a provisional transaction is active"),
            ));
        }
        if self.jobs.values().any(|j| j.provider_id == provider_id && !j.status.is_terminal()) {
            return Err(NexusError::new(
                ErrorCode::InvalidTransition,
                format!("cannot configure provider {provider_id} while it has active non-terminal jobs"),
            ));
        }
        let reg = self
            .providers
            .get_mut(provider_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {provider_id}")))?;
        if matches!(reg.lifecycle, ProviderLifecycle::Failed | ProviderLifecycle::Stopped) {
            return Err(NexusError::new(
                ErrorCode::ProviderUnavailable,
                format!("provider {provider_id} is {}", reg.lifecycle.as_str()),
            ));
        }
        reg.provider.configure(config)?;
        reg.lifecycle = ProviderLifecycle::Ready;
        Ok(reg.lifecycle)
    }

    /// Drains all outbound canonical `nexus::Envelope` messages queued by registered external endpoint providers
    /// in deterministic provider-ID order (ORACLE §17, §18; OR-R03.T3).
    pub fn drain_external_outbox(&mut self) -> Vec<nexus::Envelope> {
        let mut out = Vec::new();
        for reg in self.providers.values_mut() {
            out.extend(reg.provider.drain_outbox());
        }
        out
    }

    /// Forwards an inbound envelope value to the provider owning `job_id` (if it accepts inbound messages).
    /// Returns `Ok(())` if the provider does not support `receive` (`Unsupported`), propagating real errors.
    pub(crate) fn deliver_result_to_endpoint(&mut self, job_id: &str, env_value: &Value) -> Result<()> {
        let Some(provider_id) = self.jobs.get(job_id).map(|j| j.provider_id.clone()) else {
            return Ok(());
        };
        let Some(reg) = self.providers.get_mut(&provider_id) else {
            return Ok(());
        };
        match reg.provider.receive(Some(job_id), env_value) {
            Ok(()) => Ok(()),
            Err(e) if e.code == ErrorCode::Unsupported => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Releases a provider's private job handle if `job_id` is already terminal (ORACLE §17 `dec_release_job`).
    pub(crate) fn release_provider_job_if_terminal(&mut self, job_id: &str) {
        let provider_id = self
            .jobs
            .get(job_id)
            .filter(|j| j.status.is_terminal())
            .map(|j| j.provider_id.clone());
        if let Some(pid) = provider_id {
            if let Some(reg) = self.providers.get_mut(&pid) {
                reg.provider.release_job_handle(job_id);
            }
        }
    }

    /// Revokes the active decision lease for `(subject_id, scope)` without granting a replacement, cancelling any
    /// non-terminal running or queued jobs in that scope with `REVOKED_EPOCH` (ORACLE §6.2; OR-R02.T3, OR-R02.T5).
    pub fn revoke_lease(&mut self, subject_id: &str, scope: &str) -> Result<DecisionLease> {
        let key = (subject_id.to_string(), scope.to_string());
        let lease = {
            let l = self
                .leases
                .get_mut(&key)
                .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("no lease for ({subject_id}, {scope})")))?;
            l.active = false;
            l.clone()
        };
        let to_cancel: Vec<String> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.context.subject_id == subject_id && j.context.stage.as_str() == scope && !j.status.is_terminal())
            .map(|(id, _)| id.clone())
            .collect();
        for jid in to_cancel {
            let _ = self.cancel_job_with_reason(&jid, "REVOKED_EPOCH");
        }
        let mut kept = Vec::with_capacity(self.queue.len());
        for q in self.queue.drain(..) {
            if q.context.subject_id == subject_id && q.context.stage.as_str() == scope {
                self.traces.push(DecisionTrace {
                    job_id: q.context.job_id.clone(),
                    subject_id: q.context.subject_id.clone(),
                    provider_id: q.provider_id.clone(),
                    context_hash: q.context.context_hash(),
                    result_id: String::new(),
                    status: JobStatus::Cancelled,
                    reason_code: "REVOKED_EPOCH".into(),
                    work_used: BTreeMap::new(),
                    tick: self.current_tick,
                    observer_scope: effective_observer_scope(&q.context),
                    correlation_id: q.correlation_id,
                    cause_event_ids: q.cause_event_ids,
                });
            } else {
                kept.push(q);
            }
        }
        self.queue = kept;
        Ok(lease)
    }

    // ---------------------------------------------------------------- authority & lease fencing (D-08, D-16, D-17)

    /// Grants a decision lease for `(subject_id, scope)`. Rejects overlapping active scopes (D-08).
    pub fn grant_lease(&mut self, subject_id: &str, scope: &str, provider_id: &str) -> Result<DecisionLease> {
        if !self.providers.contains_key(provider_id) {
            return Err(NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {provider_id}")));
        }
        let key = (subject_id.to_string(), scope.to_string());
        let next_epoch = match self.leases.get(&key) {
            Some(l) if l.active => {
                return Err(NexusError::new(
                    ErrorCode::DuplicateConflict,
                    format!("overlapping decision scope ({subject_id}, {scope}) owned by {}", l.provider_id),
                ));
            }
            Some(l) => l.epoch + 1,
            None => 1,
        };
        let lease = DecisionLease {
            subject_id: subject_id.into(),
            scope: scope.into(),
            provider_id: provider_id.into(),
            epoch: next_epoch,
            active: true,
        };
        self.leases.insert(key, lease.clone());
        Ok(lease)
    }

    /// Transfers decision authority at a safe boundary (spec 6.2, D-16):
    /// cancels obsolete jobs for `(subject_id, scope)`, revokes old lease, increments epoch, grants new lease.
    pub fn transfer_lease(&mut self, subject_id: &str, scope: &str, new_provider_id: &str) -> Result<DecisionLease> {
        if !self.providers.contains_key(new_provider_id) {
            return Err(NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {new_provider_id}")));
        }
        let key = (subject_id.to_string(), scope.to_string());
        if let Some(old) = self.leases.get_mut(&key) {
            old.active = false;
        }
        // Cancel the non-terminal jobs of this subject in this scope, and only those: a lease is "permission to supply
        // decisions for a subject and scope", and the epoch of no other scope changed (spec 6.2: "Suspend new jobs in
        // the affected scope"; spec 11.2: "Cancel obsolete jobs when the decision epoch changes"). Each cancellation is
        // journaled, as the queue's are below.
        let to_cancel: Vec<String> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.context.subject_id == subject_id && j.context.stage.as_str() == scope && !j.status.is_terminal())
            .map(|(id, _)| id.clone())
            .collect();
        for jid in to_cancel {
            let _ = self.cancel_job_with_reason(&jid, "REVOKED_EPOCH");
        }
        // Cancel any obsolete queued jobs for this subject/scope (spec 11.2).
        let mut kept = Vec::with_capacity(self.queue.len());
        for q in self.queue.drain(..) {
            if q.context.subject_id == subject_id && q.context.stage.as_str() == scope {
                self.traces.push(DecisionTrace {
                    job_id: q.context.job_id.clone(),
                    subject_id: q.context.subject_id.clone(),
                    provider_id: q.provider_id.clone(),
                    context_hash: q.context.context_hash(),
                    result_id: String::new(),
                    status: JobStatus::Cancelled,
                    reason_code: "REVOKED_EPOCH".into(),
                    work_used: BTreeMap::new(),
                    tick: self.current_tick,
                    observer_scope: effective_observer_scope(&q.context),
                    correlation_id: q.correlation_id,
                    cause_event_ids: q.cause_event_ids,
                });
            } else {
                kept.push(q);
            }
        }
        self.queue = kept;
        self.grant_lease(subject_id, scope, new_provider_id)
    }

    /// The lease fencing a job is held to (spec 6.2: "Reject a result with a revoked epoch"; D-17): where a lease exists
    /// for the job's subject and scope, it must be active, at the job's epoch, and held by the job's provider. A
    /// provider whose lease was revoked or transferred cannot decide for the subject, at the old epoch or the new one.
    pub fn validate_authority(&self, subject_id: &str, scope: &str, epoch: u64, provider_id: &str) -> Result<()> {
        self.validate_epoch(subject_id, scope, epoch)?;
        if let Some(l) = self.leases.get(&(subject_id.to_string(), scope.to_string())) {
            if l.provider_id != provider_id {
                return Err(NexusError::new(
                    ErrorCode::NotAuthorised,
                    format!("{provider_id} does not hold the decision lease for ({subject_id}, {scope}); {} does at epoch {}", l.provider_id, l.epoch),
                ));
            }
        }
        Ok(())
    }

    pub fn validate_epoch(&self, subject_id: &str, scope: &str, epoch: u64) -> Result<()> {
        let key = (subject_id.to_string(), scope.to_string());
        if let Some(l) = self.leases.get(&key) {
            if !l.active || l.epoch != epoch {
                return Err(NexusError::new(
                    ErrorCode::NotAuthorised,
                    format!("revoked or stale decision epoch {epoch} (active={}, current={})", l.active, l.epoch),
                ));
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- jobs & execution (D-11..D-15, D-17, D-24, D-33)

    fn latest_event_id_for_job(&self, job_id: &str) -> Option<String> {
        self.traces
            .iter()
            .enumerate()
            .rev()
            .find(|(_, t)| t.job_id == job_id)
            .map(|(idx, _)| format!("oracle:ev:{}", idx + 1))
    }

    pub fn begin_job(&mut self, provider_id: &str, ctx: DecisionContext) -> Result<()> {
        self.begin_job_traced(provider_id, ctx, None, Vec::new())
    }

    fn begin_job_traced(
        &mut self,
        provider_id: &str,
        ctx: DecisionContext,
        correlation_id: Option<String>,
        cause_event_ids: Vec<String>,
    ) -> Result<()> {
        let hash = ctx.context_hash();
        // Idempotent begin with same job_id and context_hash; conflict on different hash (spec 18).
        if let Some(existing) = self.jobs.get(&ctx.job_id) {
            if existing.context_hash == hash {
                return Ok(());
            }
            return Err(NexusError::new(
                ErrorCode::DuplicateConflict,
                format!("job {} already exists with different context hash", ctx.job_id),
            ));
        }
        // Validate the active lease, its epoch and its holder, if a lease exists for this subject/stage scope.
        self.validate_authority(&ctx.subject_id, ctx.stage.as_str(), ctx.decision_epoch, provider_id)?;
        // Reject contexts whose frontier revision is no longer live (spec 9).
        self.validate_context_frontier(&ctx)?;
        let reg = self
            .providers
            .get_mut(provider_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {provider_id}")))?;
        if reg.lifecycle != ProviderLifecycle::Ready {
            return Err(NexusError::new(
                ErrorCode::ProviderUnavailable,
                format!("provider {provider_id} is {}", reg.lifecycle.as_str()),
            ));
        }
        if let Err(e) = reg.provider.begin(&ctx) {
            // Failure isolation: a provider fault marks only this provider failed (D-33). A context the provider
            // refuses (an invalid schema, an unknown or duplicate reference) is a refusal of that job's input, not a
            // provider failure (spec 26 keeps "Invalid result schema" and "Provider crash" apart): the provider stays
            // ready for other jobs.
            if matches!(e.code, ErrorCode::Internal | ErrorCode::ProviderUnavailable) {
                reg.lifecycle = ProviderLifecycle::Failed;
            }
            return Err(e);
        }
        let job_id = ctx.job_id.clone();
        self.jobs.insert(
            job_id.clone(),
            JobRecord {
                provider_id: provider_id.into(),
                context: ctx,
                context_hash: hash,
                status: JobStatus::Running,
                work_used: BTreeMap::new(),
                result: None,
                cancelled: false,
                priority: 0,
                triggers: Vec::new(),
                failure: None,
                reason_code: None,
                correlation_id: correlation_id.or(Some(job_id)),
                cause_event_ids,
            },
        );
        Ok(())
    }

    pub fn advance_job(&mut self, job_id: &str, slice: &WorkBudget) -> Result<DecisionResult> {
        self.advance_job_traced(job_id, slice, None, &[])
    }

    fn advance_job_traced(
        &mut self,
        job_id: &str,
        slice: &WorkBudget,
        correlation_id: Option<String>,
        extra_causes: &[String],
    ) -> Result<DecisionResult> {
        let (provider_id, subject_id, stage_str, epoch, prev_work, ctx_hash, observer_scope, corr, causes) = {
            let j = self
                .jobs
                .get_mut(job_id)
                .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
            if j.cancelled || j.status == JobStatus::Cancelled {
                return Err(NexusError::new(ErrorCode::InvalidTransition, format!("job {job_id} was cancelled")));
            }
            if let Some(c) = correlation_id {
                j.correlation_id = Some(c);
            }
            merge_causes(&mut j.cause_event_ids, extra_causes);
            (
                j.provider_id.clone(),
                j.context.subject_id.clone(),
                j.context.stage.as_str().to_string(),
                j.context.decision_epoch,
                j.work_used.clone(),
                j.context_hash.clone(),
                effective_observer_scope(&j.context),
                j.correlation_id.clone(),
                j.cause_event_ids.clone(),
            )
        };
        self.validate_authority(&subject_id, &stage_str, epoch, &provider_id)?;
        let ctx_clone = self.jobs.get(job_id).unwrap().context.clone();
        if ctx_clone.logical_tick > self.current_tick {
            self.current_tick = ctx_clone.logical_tick;
        }
        let tick = self.current_tick;
        if let Err(e) = self.validate_context_frontier(&ctx_clone) {
            if let Some(j) = self.jobs.get_mut(job_id) {
                j.cancelled = true;
                j.status = JobStatus::Cancelled;
                j.reason_code = Some("STALE_CONTEXT".into());
            }
            self.traces.push(DecisionTrace {
                job_id: job_id.into(),
                subject_id,
                provider_id,
                context_hash: ctx_hash,
                result_id: String::new(),
                status: JobStatus::Cancelled,
                reason_code: "STALE_CONTEXT".into(),
                work_used: prev_work,
                tick,
                observer_scope,
                correlation_id: corr,
                cause_event_ids: causes,
            });
            return Err(e);
        }

        // Spec 12: "A work slice shall include the remaining job budget and a per-call limit." The budget left is the
        // job's budget less the work it has used, per unit, held to any the caller's slice already carries.
        let job_budget = ctx_clone.budget.clone();
        let mut slice = slice.clone();
        for (unit, total) in &job_budget.limits {
            let left = total.saturating_sub(prev_work.get(unit).copied().unwrap_or(0));
            let held = slice.remaining_for(unit).map_or(left, |given| given.min(left));
            slice.remaining.insert(unit.clone(), held);
        }
        let reg = self
            .providers
            .get_mut(&provider_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {provider_id}")))?;
        let res = match reg.provider.advance(job_id, &slice) {
            Ok(r) => r,
            Err(e) => {
                // Failure isolation: mark failed provider without stopping unrelated scopes (D-33).
                reg.lifecycle = ProviderLifecycle::Failed;
                let fail_reason = e.code.as_str().to_string();
                let used = if let Some(j) = self.jobs.get_mut(job_id) {
                    j.status = JobStatus::Failed;
                    j.failure = Some(e.code);
                    j.reason_code = Some(fail_reason.clone());
                    j.work_used.clone()
                } else {
                    prev_work
                };
                self.traces.push(DecisionTrace {
                    job_id: job_id.into(),
                    subject_id,
                    provider_id,
                    context_hash: ctx_hash,
                    result_id: String::new(),
                    status: JobStatus::Failed,
                    reason_code: fail_reason,
                    work_used: used,
                    tick,
                    observer_scope,
                    correlation_id: corr,
                    cause_event_ids: causes,
                });
                return Err(e);
            }
        };

        // Reject decreasing work counters (spec 12).
        WorkBudget::validate_monotonic(&prev_work, &res.work_used)?;
        // Reject epoch mismatch in result (D-17).
        if res.decision_epoch != epoch {
            return Err(NexusError::new(
                ErrorCode::NotAuthorised,
                format!("result epoch {} does not match job epoch {epoch}", res.decision_epoch),
            ));
        }
        // The job's budget is a hard limit whatever the provider (spec 12: "enforce ... limits outside the provider";
        // D-13): a result bought with more work than the budget is not accepted, and the job is budget exhausted.
        if job_budget.exceeds(&res.work_used) {
            let j = self.jobs.get_mut(job_id).unwrap();
            j.work_used = res.work_used.clone();
            j.status = JobStatus::BudgetExhausted;
            j.failure = Some(ErrorCode::WorkLimitReached);
            j.reason_code = Some("WORK_LIMIT_EXCEEDED".into());
            self.traces.push(DecisionTrace {
                job_id: job_id.into(),
                subject_id,
                provider_id,
                context_hash: ctx_hash,
                result_id: String::new(),
                status: JobStatus::BudgetExhausted,
                reason_code: "WORK_LIMIT_EXCEEDED".into(),
                work_used: res.work_used.clone(),
                tick,
                observer_scope,
                correlation_id: corr,
                cause_event_ids: causes,
            });
            return Err(NexusError::new(
                ErrorCode::WorkLimitReached,
                format!("job {job_id} reported work {:?} beyond its budget {:?}", res.work_used, job_budget.limits),
            ));
        }

        let j = self.jobs.get_mut(job_id).unwrap();
        j.work_used = res.work_used.clone();
        j.status = res.status;
        if !res.reason_code.is_empty() {
            j.reason_code = Some(res.reason_code.clone());
        }
        if matches!(
            res.status,
            JobStatus::Completed | JobStatus::Partial | JobStatus::BudgetExhausted | JobStatus::Failed | JobStatus::Unsupported
        ) {
            self.accepted_result_ids.insert(res.result_id.clone(), json::hash(&res.to_value()));
            j.result = Some(res.clone());
            if res.status == JobStatus::BudgetExhausted {
                j.failure = Some(ErrorCode::WorkLimitReached);
            } else if res.status == JobStatus::Unsupported {
                j.failure = Some(ErrorCode::Unsupported);
            } else if res.status == JobStatus::Failed && j.failure.is_none() {
                j.failure = Some(ErrorCode::Internal);
            }
            self.traces.push(DecisionTrace {
                job_id: job_id.into(),
                subject_id,
                provider_id,
                context_hash: ctx_hash,
                result_id: res.result_id.clone(),
                status: res.status,
                reason_code: res.reason_code.clone(),
                work_used: res.work_used.clone(),
                tick,
                observer_scope,
                correlation_id: corr,
                cause_event_ids: causes,
            });
        }
        Ok(res)
    }

    /// Accepts an asynchronous result from an external provider with fencing, cancellation, and deduplication checks (D-15, D-17, D-24).
    pub fn accept_external_result(&mut self, res: DecisionResult) -> Result<bool> {
        self.accept_external_result_traced(res, None, &[])
    }

    pub(crate) fn accept_external_result_traced(
        &mut self,
        res: DecisionResult,
        correlation_id: Option<String>,
        extra_causes: &[String],
    ) -> Result<bool> {
        let (subject, scope, epoch, provider, prev_work, job_budget, ctx_hash, observer_scope) = {
            let j = self
                .jobs
                .get(&res.job_id)
                .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {}", res.job_id)))?;
            // Cancelled job rejects late results (D-15).
            if j.cancelled || j.status == JobStatus::Cancelled {
                return Err(NexusError::new(ErrorCode::InvalidTransition, format!("job {} was cancelled; late result rejected", res.job_id)));
            }
            // Revoked / mismatched epoch rejected (D-17).
            if res.decision_epoch != j.context.decision_epoch {
                return Err(NexusError::new(ErrorCode::NotAuthorised, "external result has revoked/mismatched epoch"));
            }
            (
                j.context.subject_id.clone(),
                j.context.stage.as_str().to_string(),
                j.context.decision_epoch,
                j.provider_id.clone(),
                j.work_used.clone(),
                j.context.budget.clone(),
                j.context_hash.clone(),
                effective_observer_scope(&j.context),
            )
        };
        self.validate_authority(&subject, &scope, epoch, &provider)?;
        // Reject decreasing work counters (spec 12) and budget overruns (D-13).
        WorkBudget::validate_monotonic(&prev_work, &res.work_used)?;
        if job_budget.exceeds(&res.work_used) {
            return Err(NexusError::new(
                ErrorCode::WorkLimitReached,
                format!("external result for {} exceeded job budget", res.job_id),
            ));
        }
        // Duplicate result deduplication (D-24, NEXUS §9): identical payload returns Ok(false);
        // conflicting payload with the same result_id is rejected DuplicateConflict without mutation.
        let res_hash = json::hash(&res.to_value());
        if let Some(prev_hash) = self.accepted_result_ids.get(&res.result_id) {
            if prev_hash.is_empty() || prev_hash == &res_hash {
                return Ok(false);
            }
            return Err(NexusError::new(
                ErrorCode::DuplicateConflict,
                format!("result {} already accepted with a different payload", res.result_id),
            ));
        }
        self.accepted_result_ids.insert(res.result_id.clone(), res_hash);
        let tick = self.current_tick;
        let (corr, causes) = {
            let j = self.jobs.get_mut(&res.job_id).unwrap();
            if let Some(c) = correlation_id {
                j.correlation_id = Some(c);
            }
            merge_causes(&mut j.cause_event_ids, extra_causes);
            j.status = res.status;
            j.work_used = res.work_used.clone();
            if !res.reason_code.is_empty() {
                j.reason_code = Some(res.reason_code.clone());
            }
            j.result = Some(res.clone());
            (j.correlation_id.clone(), j.cause_event_ids.clone())
        };
        if matches!(
            res.status,
            JobStatus::Completed | JobStatus::Partial | JobStatus::BudgetExhausted | JobStatus::Failed | JobStatus::Unsupported
        ) {
            self.traces.push(DecisionTrace {
                job_id: res.job_id.clone(),
                subject_id: subject,
                provider_id: provider,
                context_hash: ctx_hash,
                result_id: res.result_id.clone(),
                status: res.status,
                reason_code: res.reason_code.clone(),
                work_used: res.work_used.clone(),
                tick,
                observer_scope,
                correlation_id: corr,
                cause_event_ids: causes,
            });
        }
        Ok(true)
    }

    /// `decision.begin` as data: `{provider_id, context}` begins the job at once. With any of `triggers` (a list in
    /// `JobTrigger::to_value`'s form), `priority` or `due_tick`, the job is scheduled instead, due at `due_tick` (the
    /// context's logical tick when omitted), and runs when `decision.advance` steps the scheduler. Returns the job id.
    fn begin_from_parameters(
        &mut self,
        parameters: &Value,
        execution_epoch: Option<u64>,
        correlation_id: Option<String>,
        cause_event_ids: Vec<String>,
    ) -> Result<String> {
        let provider_id = nexus::message::req_str(parameters, "provider_id")?;
        let ctx = DecisionContext::from_value(nexus::message::req(parameters, "context")?)?;
        if let Some(ep) = execution_epoch {
            if ep != ctx.decision_epoch {
                return Err(NexusError::new(
                    ErrorCode::NotAuthorised,
                    format!("intent execution_epoch {ep} does not match context decision_epoch {}", ctx.decision_epoch),
                ));
            }
        }
        let job_id = ctx.job_id.clone();
        let triggers = match parameters.get("triggers") {
            None | Some(Value::Null) => None,
            Some(Value::List(items)) => Some(items.iter().map(JobTrigger::from_value).collect::<Result<Vec<_>>>()?),
            Some(other) => return Err(bad(&format!("triggers must be a list of triggers, not {other:?}"))),
        };
        let int = |k: &str| -> Result<Option<i64>> {
            match parameters.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Int(n)) => Ok(Some(*n)),
                Some(other) => Err(bad(&format!("{k} must be an integer, not {other:?}"))),
            }
        };
        let (priority, due_tick) = (int("priority")?, int("due_tick")?);
        if triggers.is_none() && priority.is_none() && due_tick.is_none() {
            self.begin_job_traced(&provider_id, ctx, correlation_id, cause_event_ids)?;
        } else {
            let tick = ctx.logical_tick;
            let mut job = ScheduledJob::new(&provider_id, ctx, priority.unwrap_or(0), due_tick.unwrap_or(tick), tick)
                .with_triggers(triggers.unwrap_or_default());
            job.correlation_id = correlation_id.or_else(|| Some(job_id.clone()));
            job.cause_event_ids = cause_event_ids;
            self.schedule_job(job)?;
        }
        Ok(job_id)
    }

    /// `decision.advance` as data: `{job_id, budget}` advances that job by one slice; `{tick, max_jobs?, budget}`
    /// steps the scheduler at `tick`, running up to `max_jobs` (default 1) due jobs. Returns the results.
    fn advance_from_parameters(
        &mut self,
        parameters: &Value,
        correlation_id: Option<String>,
        cause_event_ids: &[String],
    ) -> Result<Vec<DecisionResult>> {
        let budget = WorkBudget::from_value(nexus::message::req(parameters, "budget")?)?;
        if let Some(job_id) = parameters.get("job_id") {
            let job_id = job_id.as_str().ok_or_else(|| bad("job_id must be a string"))?;
            return Ok(vec![self.advance_job_traced(job_id, &budget, correlation_id, cause_event_ids)?]);
        }
        let tick = req_int(parameters, "tick")?;
        let max_jobs = match parameters.get("max_jobs") {
            None | Some(Value::Null) => 1,
            Some(Value::Int(n)) if *n >= 0 => *n as usize,
            Some(other) => return Err(bad(&format!("max_jobs must be a non-negative integer, not {other:?}"))),
        };
        self.step_scheduler(tick, max_jobs, &budget)
    }

    /// `decision.describe` as data: `{provider_id?}` returns all registered provider descriptors (or one named
    /// provider), each with its current lifecycle state (ORACLE §7, §18; OR-R02.T5).
    fn describe_from_parameters(&self, parameters: &Value) -> Result<Vec<Value>> {
        let provider_id = match parameters.get("provider_id") {
            None | Some(Value::Null) => None,
            Some(Value::Str(s)) if !s.is_empty() => Some(s.as_str()),
            Some(other) => return Err(bad(&format!("provider_id must be a non-empty string, not {other:?}"))),
        };
        let to_entry = |reg: &RegisteredProvider| {
            let mut map = reg.provider.descriptor().to_value().as_map().cloned().unwrap_or_default();
            map.insert("lifecycle".into(), reg.lifecycle.as_str().into());
            Value::Map(map.into())
        };
        if let Some(pid) = provider_id {
            let reg = self
                .providers
                .get(pid)
                .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {pid}")))?;
            Ok(vec![to_entry(reg)])
        } else {
            Ok(self.providers.values().map(to_entry).collect())
        }
    }

    /// `decision.configure` as data: `{provider_id, config}` configures a registered provider (or `"oracle:runtime"`
    /// for runtime scheduling parameters such as `aging_rate`) at a safe boundary (ORACLE §7, §18; OR-R02.T5).
    pub(crate) fn configure_from_parameters(&mut self, parameters: &Value) -> Result<(String, ProviderLifecycle)> {
        let provider_id = req_str(parameters, "provider_id")?;
        let config = req(parameters, "config")?;
        if provider_id == "oracle:runtime" {
            let Some(m) = config.as_map() else {
                return Err(bad("runtime config must be a map"));
            };
            if let Some(ar) = m.get("aging_rate") {
                let n = ar.as_int().filter(|&n| n >= 0).ok_or_else(|| bad("aging_rate must be a non-negative integer"))?;
                self.set_aging_rate(n);
            }
            return Ok((provider_id, ProviderLifecycle::Ready));
        }
        let lc = self.configure_provider(&provider_id, config)?;
        Ok((provider_id, lc))
    }

    /// `decision.result` as data: `{result}` (or a `DecisionResult` map directly), delivered through
    /// `accept_external_result_traced` (ORACLE §18; OR-R02.T5).
    fn result_from_parameters(
        &mut self,
        parameters: &Value,
        execution_epoch: Option<u64>,
        correlation_id: Option<String>,
        cause_event_ids: &[String],
    ) -> Result<(bool, DecisionResult)> {
        let res_val = parameters.get("result").unwrap_or(parameters);
        let res = DecisionResult::from_value(res_val)?;
        if let Some(ep) = execution_epoch {
            if ep != res.decision_epoch {
                return Err(NexusError::new(
                    ErrorCode::NotAuthorised,
                    format!("intent execution_epoch {ep} does not match result decision_epoch {}", res.decision_epoch),
                ));
            }
        }
        let accepted = self.accept_external_result_traced(res.clone(), correlation_id, cause_event_ids)?;
        Ok((accepted, res))
    }

    /// `decision.event` as data: `{event_type, tick?, subject_id?, scope?, event_id?, payload?}`, delivered to the
    /// scheduler and active lease holders (ORACLE §11.2; OR-R02.T3).
    pub(crate) fn event_from_parameters(
        &mut self,
        parameters: &Value,
        effective_tick: Option<Tick>,
        execution_epoch: Option<u64>,
        correlation_id: Option<String>,
        cause_event_ids: &[String],
    ) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
        let event_type = req_str(parameters, "event_type")?;
        if event_type.is_empty() {
            return Err(bad("event_type must not be empty"));
        }
        let tick = match parameters.get("tick") {
            None | Some(Value::Null) => effective_tick.unwrap_or(self.current_tick),
            Some(Value::Int(t)) => *t,
            Some(other) => return Err(bad(&format!("tick must be an integer, not {other:?}"))),
        };
        let opt_nonempty = |k: &str| -> Result<Option<String>> {
            match parameters.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Str(s)) if !s.is_empty() => Ok(Some(s.to_string())),
                Some(other) => Err(bad(&format!("{k} must be a non-empty string, not {other:?}"))),
            }
        };
        let subject_id = opt_nonempty("subject_id")?;
        let scope = opt_nonempty("scope")?;
        let event_id = opt_nonempty("event_id")?;
        let event_payload = parameters.get("payload").cloned();
        if let Some(ep) = execution_epoch {
            if let Some(sid) = subject_id.as_deref() {
                if let Some(sc) = scope.as_deref() {
                    self.validate_epoch(sid, sc, ep)?;
                } else {
                    for ((ls, lsc), _) in self.leases.iter() {
                        if ls == sid {
                            self.validate_epoch(ls, lsc, ep)?;
                        }
                    }
                }
            }
        }
        let mut all_causes = cause_event_ids.to_vec();
        if let Some(eid) = &event_id {
            merge_causes(&mut all_causes, std::slice::from_ref(eid));
        }
        Ok(self.deliver_event_traced(
            &event_type,
            subject_id.as_deref(),
            scope.as_deref(),
            tick,
            event_id.as_deref(),
            event_payload.as_ref(),
            correlation_id,
            &all_causes,
        ))
    }

    /// `decision.lease` as data: `{op: "grant"|"transfer"|"revoke", subject_id, scope, provider_id?}` (ORACLE §6.2; OR-R02.T5).
    fn lease_from_parameters(&mut self, parameters: &Value, execution_epoch: Option<u64>) -> Result<DecisionLease> {
        let op = req_str(parameters, "op")?;
        let subject_id = req_str(parameters, "subject_id")?;
        let scope = req_str(parameters, "scope")?;
        if subject_id.is_empty() || scope.is_empty() {
            return Err(bad("subject_id and scope must not be empty"));
        }
        if let Some(ep) = execution_epoch {
            if op != "grant" {
                self.validate_epoch(&subject_id, &scope, ep)?;
            }
        }
        match op.as_str() {
            "grant" => {
                let provider_id = req_str(parameters, "provider_id")?;
                self.grant_lease(&subject_id, &scope, &provider_id)
            }
            "transfer" => {
                let provider_id = req_str(parameters, "provider_id")?;
                self.transfer_lease(&subject_id, &scope, &provider_id)
            }
            "revoke" => self.revoke_lease(&subject_id, &scope),
            other => Err(bad(&format!("unknown lease op {other:?} (expected grant, transfer, or revoke)"))),
        }
    }

    /// `decision.frontier` as data: `{scope, revision, tick?}` registers a live frontier revision (ORACLE §9; OR-R02.T5).
    fn frontier_from_parameters(&mut self, parameters: &Value) -> Result<(String, String)> {
        let scope = req_str(parameters, "scope")?;
        let revision = req_str(parameters, "revision")?;
        if scope.is_empty() || revision.is_empty() {
            return Err(bad("frontier scope and revision must not be empty"));
        }
        if let Some(tv) = parameters.get("tick") {
            let t = tv.as_int().ok_or_else(|| bad("frontier tick must be an integer"))?;
            if t < self.current_tick {
                return Err(NexusError::new(
                    ErrorCode::PreconditionFailed,
                    format!("frontier tick {t} precedes runtime current_tick {}", self.current_tick),
                ));
            }
            self.current_tick = t;
        }
        self.set_frontier(&scope, &revision);
        Ok((scope, revision))
    }

    /// `decision.transaction` as data: `{phase: "prepare"|"commit"|"abort", tx_id}` (ORACLE §20; OR-R02.T5).
    fn transaction_from_parameters(&mut self, parameters: &Value) -> Result<(String, String)> {
        let phase = req_str(parameters, "phase")?;
        let tx_id = req_str(parameters, "tx_id")?;
        if tx_id.is_empty() {
            return Err(bad("tx_id must not be empty"));
        }
        match phase.as_str() {
            "prepare" => self.prepare_tick(&tx_id)?,
            "commit" => self.commit_tick(&tx_id)?,
            "abort" => self.abort_tick(&tx_id)?,
            other => return Err(bad(&format!("unknown transaction phase {other:?} (expected prepare, commit, or abort)"))),
        }
        Ok((tx_id, phase))
    }

    /// `decision.outcome` as data: `{provider_id, outcome_id, job_id?, subject_id?, outcome}`, delivered through
    /// `deliver_outcome`. Returns whether it was applied (false: a repeated outcome id).
    pub(crate) fn outcome_from_parameters(
        &mut self,
        parameters: &Value,
        correlation_id: Option<String>,
        cause_event_ids: &[String],
    ) -> Result<bool> {
        let provider_id = req_str(parameters, "provider_id")?;
        let outcome_id = req_str(parameters, "outcome_id")?;
        let mut delivered = vec![("outcome", req(parameters, "outcome")?.clone())];
        for k in ["job_id", "subject_id"] {
            match parameters.get(k) {
                None | Some(Value::Null) => {}
                Some(Value::Str(v)) => delivered.push((k, v.as_str().into())),
                Some(other) => return Err(bad(&format!("{k} must be a string, not {other:?}"))),
            }
        }
        self.deliver_outcome_traced(&provider_id, &outcome_id, &Value::map(delivered), correlation_id, cause_event_ids)
    }

    pub fn cancel_job(&mut self, job_id: &str) -> Result<()> {
        self.cancel_job_with_reason(job_id, "CANCELLED")
    }

    /// Cancels a running, partial, waiting, or queued job with an explicit reason code, preserving cumulative
    /// `work_used` and recording a `decision.cancelled` trace (ORACLE §10, §11; OR-R01.T4). Refuses already-terminal
    /// jobs with `InvalidTransition`.
    pub fn cancel_job_with_reason(&mut self, job_id: &str, reason: &str) -> Result<()> {
        let reason_code = if reason.is_empty() { "CANCELLED" } else { reason };
        if let Some(j) = self.jobs.get(job_id) {
            if j.status.is_terminal() {
                return Err(NexusError::new(
                    ErrorCode::InvalidTransition,
                    format!("job {job_id} is already {}", j.status.as_str()),
                ));
            }
        }
        if let Some(j) = self.jobs.get_mut(job_id) {
            j.cancelled = true;
            j.status = JobStatus::Cancelled;
            j.reason_code = Some(reason_code.into());
            let provider_id = j.provider_id.clone();
            let subject_id = j.context.subject_id.clone();
            let ctx_hash = j.context_hash.clone();
            let work_used = j.work_used.clone();
            let observer_scope = effective_observer_scope(&j.context);
            let corr = j.correlation_id.clone();
            let causes = j.cause_event_ids.clone();
            if let Some(reg) = self.providers.get_mut(&provider_id) {
                let _ = reg.provider.cancel(job_id);
            }
            self.traces.push(DecisionTrace {
                job_id: job_id.into(),
                subject_id,
                provider_id,
                context_hash: ctx_hash,
                result_id: String::new(),
                status: JobStatus::Cancelled,
                reason_code: reason_code.into(),
                work_used,
                tick: self.current_tick,
                observer_scope,
                correlation_id: corr,
                cause_event_ids: causes,
            });
            return Ok(());
        }
        if let Some(pos) = self.queue.iter().position(|q| q.context.job_id == job_id) {
            let q = self.queue.remove(pos);
            self.traces.push(DecisionTrace {
                job_id: q.context.job_id.clone(),
                subject_id: q.context.subject_id.clone(),
                provider_id: q.provider_id.clone(),
                context_hash: q.context.context_hash(),
                result_id: String::new(),
                status: JobStatus::Cancelled,
                reason_code: reason_code.into(),
                work_used: BTreeMap::new(),
                tick: self.current_tick,
                observer_scope: effective_observer_scope(&q.context),
                correlation_id: q.correlation_id,
                cause_event_ids: q.cause_event_ids,
            });
            return Ok(());
        }
        Err(NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))
    }

    pub fn get_result(&self, job_id: &str) -> Option<&DecisionResult> {
        self.jobs.get(job_id).and_then(|j| j.result.as_ref())
    }

    pub fn deliver_outcome(&mut self, provider_id: &str, outcome_id: &str, outcome: &Value) -> Result<bool> {
        self.deliver_outcome_traced(provider_id, outcome_id, outcome, None, &[])
    }

    pub(crate) fn deliver_outcome_traced(
        &mut self,
        provider_id: &str,
        outcome_id: &str,
        outcome: &Value,
        correlation_id: Option<String>,
        extra_causes: &[String],
    ) -> Result<bool> {
        // Repeated outcome notification must not apply adaptation twice (spec 18, NEXUS §9): an identical payload
        // for an already-applied outcome_id is an idempotent no-op (Ok(false)), while a conflicting payload is
        // refused with DuplicateConflict without mutating state. The id is recorded only after the provider takes it,
        // so a failed delivery can be retried cleanly.
        let payload_hash = outcome_payload_hash(provider_id, outcome);
        if let Some(prev_hash) = self.applied_outcomes.get(outcome_id) {
            if prev_hash.is_empty() || prev_hash == &payload_hash {
                return Ok(false);
            }
            return Err(NexusError::new(
                ErrorCode::DuplicateConflict,
                format!("outcome {outcome_id} already applied with a different payload"),
            ));
        }
        let reg = self
            .providers
            .get_mut(provider_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {provider_id}")))?;
        reg.provider.on_outcome(outcome_id, outcome)?;
        self.applied_outcomes.insert(outcome_id.into(), payload_hash);

        // Record confirmed outcome separately from any proposed/predicted result (spec 10, OR-02.T3).
        let job_id_hint = outcome.get("job_id").and_then(Value::as_str).map(str::to_string);
        let subject_hint = outcome.get("subject_id").and_then(Value::as_str).map(str::to_string);
        let actual = outcome.get("outcome").unwrap_or(outcome).clone();
        self.confirmed_outcomes.push(ConfirmedOutcome {
            outcome_id: outcome_id.into(),
            provider_id: provider_id.into(),
            subject_id: subject_hint.clone(),
            job_id: job_id_hint.clone(),
            outcome: actual.clone(),
            tick: self.current_tick,
        });

        // Check if any job for this provider/subject/job declared an UnexpectedOutcome trigger (spec 11.2, OR-02.T3).
        let matching_jobs: Vec<(String, DecisionContext, i64, Vec<JobTrigger>, Option<String>)> = self
            .jobs
            .values()
            .filter(|j| j.provider_id == provider_id)
            .filter(|j| job_id_hint.as_ref().map_or(true, |jid| j.context.job_id == *jid))
            .filter(|j| subject_hint.as_ref().map_or(true, |sid| j.context.subject_id == *sid))
            .filter(|j| {
                j.triggers.iter().any(|t| match t {
                    JobTrigger::UnexpectedOutcome { predicted } => *predicted != actual,
                    _ => false,
                })
            })
            .map(|j| (j.provider_id.clone(), j.context.clone(), j.priority, j.triggers.clone(), j.correlation_id.clone()))
            .collect();

        for (prov_id, orig_ctx, priority, triggers, orig_corr) in matching_jobs {
            let mut reeval_causes = Vec::new();
            if let Some(prev_ev) = self.latest_event_id_for_job(&orig_ctx.job_id) {
                reeval_causes.push(prev_ev);
            }
            merge_causes(&mut reeval_causes, extra_causes);
            let reeval_corr = correlation_id.clone().or(orig_corr);

            // Who reevaluates (spec 6.2; D-17): where the subject's scope has a decision lease, its current holder at its
            // current epoch, which after a transfer is not the provider that made the original decision; where the
            // lease is revoked with no holder, nobody, and nothing is queued (spec 6.2: "Suspend new jobs in the
            // affected scope"). With no lease, the original provider at the original epoch.
            let (prov_id, epoch) = match self.leases.get(&(orig_ctx.subject_id.clone(), orig_ctx.stage.as_str().to_string())) {
                Some(lease) if lease.active => (lease.provider_id.clone(), lease.epoch),
                Some(_) => {
                    self.traces.push(DecisionTrace {
                        job_id: orig_ctx.job_id.clone(),
                        subject_id: orig_ctx.subject_id.clone(),
                        provider_id: prov_id.clone(),
                        context_hash: orig_ctx.context_hash(),
                        result_id: String::new(),
                        status: JobStatus::Cancelled,
                        reason_code: "REVOKED_EPOCH".into(),
                        work_used: BTreeMap::new(),
                        tick: self.current_tick,
                        observer_scope: effective_observer_scope(&orig_ctx),
                        correlation_id: reeval_corr,
                        cause_event_ids: reeval_causes,
                    });
                    continue;
                }
                None => (prov_id, orig_ctx.decision_epoch),
            };
            if !self.providers.contains_key(&prov_id) {
                continue;
            }
            // Cancel any obsolete queued jobs for the same (subject_id, stage).
            let mut kept = Vec::with_capacity(self.queue.len());
            for q in self.queue.drain(..) {
                if q.context.subject_id == orig_ctx.subject_id && q.context.stage == orig_ctx.stage {
                    self.traces.push(DecisionTrace {
                        job_id: q.context.job_id.clone(),
                        subject_id: q.context.subject_id.clone(),
                        provider_id: q.provider_id.clone(),
                        context_hash: q.context.context_hash(),
                        result_id: String::new(),
                        status: JobStatus::Cancelled,
                        reason_code: "OBSOLETE_SUPERSEDED".into(),
                        work_used: BTreeMap::new(),
                        tick: self.current_tick,
                        observer_scope: effective_observer_scope(&q.context),
                        correlation_id: q.correlation_id,
                        cause_event_ids: q.cause_event_ids,
                    });
                } else {
                    kept.push(q);
                }
            }
            self.queue = kept;

            let mut new_ctx = orig_ctx.clone();
            new_ctx.job_id = self.next_job_id(&orig_ctx.job_id, "reeval");
            new_ctx.logical_tick = self.current_tick;
            new_ctx.decision_epoch = epoch;
            // Refresh known live frontiers on the reevaluation context.
            for (scope, rev) in &mut new_ctx.frontier {
                if let Some(live) = self.live_frontiers.get(scope) {
                    *rev = live.clone();
                }
            }
            // Pass the confirmed outcome into the reevaluation payload so the provider can adapt its choice.
            let mut payload_map = match new_ctx.payload {
                Value::Map(m) => m,
                other => {
                    let mut m = BTreeMap::new();
                    m.insert("previous_payload".into(), other);
                    m.into()
                }
            };
            payload_map.insert("confirmed_outcome".into(), actual.clone());
            payload_map.insert("previous_job_id".into(), orig_ctx.job_id.as_str().into());
            payload_map.insert("previous_provider_id".into(), provider_id.into());
            payload_map.insert("outcome_id".into(), outcome_id.into());
            new_ctx.payload = Value::Map(payload_map);

            self.queue.push(ScheduledJob {
                provider_id: prov_id,
                context: new_ctx,
                priority,
                due_tick: self.current_tick,
                enqueued_tick: self.current_tick,
                triggers,
                correlation_id: reeval_corr,
                cause_event_ids: reeval_causes,
            });
        }
        Ok(true)
    }

    // ---------------------------------------------------------------- scheduler, triggers, frontiers & fairness (spec 9, 10, 11.2, 12)

    /// Records the live frontier revision for `scope` so stale job contexts are detected as `STALE_CONTEXT`.
    pub fn set_frontier(&mut self, scope: &str, revision: &str) {
        self.live_frontiers.insert(scope.into(), revision.into());
    }

    /// Reads the current frontier from a NEXUS `Provider` and records its revision for `scope`.
    pub fn sync_frontier(&mut self, scope: &str, provider: &dyn nexus::Provider) -> Result<nexus::Frontier> {
        let f = provider.get_frontier(scope)?;
        self.live_frontiers.insert(scope.into(), f.revision.0.clone());
        Ok(f)
    }

    /// Validates that every frontier entry in `ctx.frontier` matches the known live frontier (spec 9).
    pub fn validate_context_frontier(&self, ctx: &DecisionContext) -> Result<()> {
        for (scope, rev) in &ctx.frontier {
            if let Some(live) = self.live_frontiers.get(scope) {
                if live != rev {
                    return Err(NexusError::new(
                        ErrorCode::StaleCursor,
                        format!("STALE_CONTEXT: scope {scope} frontier {rev} is no longer live (current {live})"),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Configures the per-tick priority aging rate used by fair scheduling (default 1).
    pub fn set_aging_rate(&mut self, rate: i64) {
        self.aging_rate = rate.max(0);
    }

    /// Returns whether a confirmed outcome has been delivered for `job_id` via `deliver_outcome` (OR-02.T3).
    pub fn is_outcome_confirmed(&self, job_id: &str) -> bool {
        self.confirmed_outcomes.iter().any(|o| o.job_id.as_deref() == Some(job_id))
    }

    /// Returns all confirmed outcomes delivered to this runtime (separate from proposed results).
    pub fn confirmed_outcomes(&self) -> &[ConfirmedOutcome] {
        &self.confirmed_outcomes
    }

    /// Returns the number of jobs currently queued in the scheduler (spec 12).
    pub fn queue_depth(&self) -> usize {
        self.queue.len()
    }

    /// Returns the age in ticks of the oldest queued job relative to `current_tick` (spec 12).
    pub fn oldest_job_age(&self, current_tick: Tick) -> Tick {
        self.queue
            .iter()
            .map(|j| current_tick.saturating_sub(j.enqueued_tick).max(0))
            .max()
            .unwrap_or(0)
    }

    /// Queues a scheduled job with its priority, due tick, and triggers (spec 11.2).
    pub fn schedule_job(&mut self, job: ScheduledJob) -> Result<()> {
        if !self.providers.contains_key(&job.provider_id) {
            return Err(NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {}", job.provider_id)));
        }
        for t in &job.triggers {
            if let JobTrigger::Interval { every_ticks } = t {
                if *every_ticks <= 0 {
                    return Err(NexusError::new(ErrorCode::InvalidSchema, "interval trigger every_ticks must be >= 1"));
                }
            }
        }
        self.validate_authority(&job.context.subject_id, job.context.stage.as_str(), job.context.decision_epoch, &job.provider_id)?;
        self.validate_context_frontier(&job.context)?;
        self.queue.push(job);
        Ok(())
    }

    /// Notifies the scheduler of an event; queued jobs with a matching `JobTrigger::Event` become due immediately,
    /// and completed/interrupted jobs with matching `JobTrigger::Event` queue reevaluation under the scope's current
    /// active lease holder at its current epoch (ORACLE §6.2, §11.2; OR-R02.T3).
    pub fn notify_event(&mut self, event_type: &str, subject_id: Option<&str>, current_tick: Tick) -> Vec<String> {
        let (mut triggered, reevals, _) = self.deliver_event_traced(event_type, subject_id, None, current_tick, None, None, None, &[]);
        triggered.extend(reevals);
        triggered
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver_event_traced(
        &mut self,
        event_type: &str,
        subject_id: Option<&str>,
        scope_filter: Option<&str>,
        current_tick: Tick,
        event_id: Option<&str>,
        event_payload: Option<&Value>,
        correlation_id: Option<String>,
        extra_causes: &[String],
    ) -> (Vec<String>, Vec<String>, Vec<String>) {
        let mut triggered = Vec::new();
        let mut reevaluation_jobs = Vec::new();
        let mut skipped_revoked = Vec::new();
        let mut woken_scopes: BTreeSet<(String, String)> = BTreeSet::new();

        // 1. Wake matching queued jobs (cancelling any whose scope lease is revoked).
        let drained = std::mem::take(&mut self.queue);
        let mut kept = Vec::with_capacity(drained.len());
        for mut q in drained {
            let matches_event = subject_id.map_or(true, |s| q.context.subject_id == s)
                && scope_filter.map_or(true, |sc| q.context.stage.as_str() == sc)
                && q.triggers.iter().any(|t| matches!(t, JobTrigger::Event { event_type: et } if et == event_type));
            if !matches_event {
                kept.push(q);
                continue;
            }
            let scope_key = (q.context.subject_id.clone(), q.context.stage.as_str().to_string());
            if let Some(lease) = self.leases.get(&scope_key) {
                if !lease.active {
                    self.traces.push(DecisionTrace {
                        job_id: q.context.job_id.clone(),
                        subject_id: q.context.subject_id.clone(),
                        provider_id: q.provider_id.clone(),
                        context_hash: q.context.context_hash(),
                        result_id: String::new(),
                        status: JobStatus::Cancelled,
                        reason_code: "REVOKED_EPOCH".into(),
                        work_used: BTreeMap::new(),
                        tick: current_tick,
                        observer_scope: effective_observer_scope(&q.context),
                        correlation_id: correlation_id.clone().or(q.correlation_id),
                        cause_event_ids: {
                            let mut c = q.cause_event_ids;
                            merge_causes(&mut c, extra_causes);
                            c
                        },
                    });
                    skipped_revoked.push(q.context.job_id);
                    woken_scopes.insert(scope_key);
                    continue;
                }
            }
            if q.due_tick > current_tick {
                q.due_tick = current_tick;
            }
            let mut payload_map = match q.context.payload {
                Value::Map(m) => m,
                other => {
                    let mut m = BTreeMap::new();
                    m.insert("previous_payload".into(), other);
                    m.into()
                }
            };
            payload_map.insert("triggered_by_event".into(), event_type.into());
            if let Some(eid) = event_id {
                payload_map.insert("event_id".into(), eid.into());
            }
            if let Some(ep) = event_payload {
                payload_map.insert("event_payload".into(), ep.clone());
            }
            q.context.payload = Value::Map(payload_map);
            if let Some(c) = &correlation_id {
                q.correlation_id = Some(c.clone());
            }
            merge_causes(&mut q.cause_event_ids, extra_causes);
            triggered.push(q.context.job_id.clone());
            woken_scopes.insert(scope_key);
            kept.push(q);
        }
        self.queue = kept;

        // 2. For (subject_id, stage) scopes not already woken in the queue, check recorded jobs carrying a matching
        // JobTrigger::Event and queue reevaluation under the scope's current active lease holder at its current epoch
        // (skipping and journaling REVOKED_EPOCH if the lease is revoked with no holder).
        let mut latest_by_scope: BTreeMap<(String, String), (String, DecisionContext, i64, Vec<JobTrigger>, Option<String>)> = BTreeMap::new();
        for j in self.jobs.values() {
            // Skip jobs explicitly cancelled by the consumer (not lease-transfer revocations).
            if j.cancelled && j.reason_code.as_deref() != Some("REVOKED_EPOCH") {
                continue;
            }
            if !subject_id.map_or(true, |s| j.context.subject_id == s) {
                continue;
            }
            if !scope_filter.map_or(true, |sc| j.context.stage.as_str() == sc) {
                continue;
            }
            if !j.triggers.iter().any(|t| matches!(t, JobTrigger::Event { event_type: et } if et == event_type)) {
                continue;
            }
            let scope_key = (j.context.subject_id.clone(), j.context.stage.as_str().to_string());
            if woken_scopes.contains(&scope_key) {
                continue;
            }
            latest_by_scope.insert(
                scope_key,
                (j.provider_id.clone(), j.context.clone(), j.priority, j.triggers.clone(), j.correlation_id.clone()),
            );
        }

        for (scope_key, (orig_prov, orig_ctx, priority, triggers, orig_corr)) in latest_by_scope {
            let mut reeval_causes = Vec::new();
            if let Some(prev_ev) = self.latest_event_id_for_job(&orig_ctx.job_id) {
                reeval_causes.push(prev_ev);
            }
            merge_causes(&mut reeval_causes, extra_causes);
            let reeval_corr = correlation_id.clone().or(orig_corr);

            let (prov_id, epoch) = match self.leases.get(&scope_key) {
                Some(lease) if lease.active => (lease.provider_id.clone(), lease.epoch),
                Some(_) => {
                    self.traces.push(DecisionTrace {
                        job_id: orig_ctx.job_id.clone(),
                        subject_id: orig_ctx.subject_id.clone(),
                        provider_id: orig_prov,
                        context_hash: orig_ctx.context_hash(),
                        result_id: String::new(),
                        status: JobStatus::Cancelled,
                        reason_code: "REVOKED_EPOCH".into(),
                        work_used: BTreeMap::new(),
                        tick: current_tick,
                        observer_scope: effective_observer_scope(&orig_ctx),
                        correlation_id: reeval_corr,
                        cause_event_ids: reeval_causes,
                    });
                    skipped_revoked.push(orig_ctx.job_id);
                    continue;
                }
                None => (orig_prov, orig_ctx.decision_epoch),
            };
            if !self.providers.contains_key(&prov_id) {
                continue;
            }

            let mut new_ctx = orig_ctx.clone();
            new_ctx.job_id = self.next_job_id(&orig_ctx.job_id, "event");
            new_ctx.logical_tick = current_tick;
            new_ctx.decision_epoch = epoch;
            for (sc, rev) in &mut new_ctx.frontier {
                if let Some(live) = self.live_frontiers.get(sc) {
                    *rev = live.clone();
                }
            }
            let mut payload_map = match new_ctx.payload {
                Value::Map(m) => m,
                other => {
                    let mut m = BTreeMap::new();
                    m.insert("previous_payload".into(), other);
                    m.into()
                }
            };
            payload_map.insert("triggered_by_event".into(), event_type.into());
            payload_map.insert("previous_job_id".into(), orig_ctx.job_id.as_str().into());
            if let Some(eid) = event_id {
                payload_map.insert("event_id".into(), eid.into());
            }
            if let Some(ep) = event_payload {
                payload_map.insert("event_payload".into(), ep.clone());
            }
            new_ctx.payload = Value::Map(payload_map);

            let new_job_id = new_ctx.job_id.clone();
            self.queue.push(ScheduledJob {
                provider_id: prov_id,
                context: new_ctx,
                priority,
                due_tick: current_tick,
                enqueued_tick: current_tick,
                triggers,
                correlation_id: reeval_corr,
                cause_event_ids: reeval_causes,
            });
            reevaluation_jobs.push(new_job_id);
        }

        (triggered, reevaluation_jobs, skipped_revoked)
    }

    /// Cancels obsolete, stale-context, or deadline-expired jobs in the queue and runs up to `max_jobs`
    /// due jobs using fair round-robin scheduling across subjects with priority aging (spec 11.2, 12).
    pub fn step_scheduler(&mut self, current_tick: Tick, max_jobs: usize, slice: &WorkBudget) -> Result<Vec<DecisionResult>> {
        self.current_tick = current_tick;

        // 1. Prune expired, revoked-epoch, or stale-context queued jobs before dispatch.
        let drained = std::mem::take(&mut self.queue);
        let mut active_queue = Vec::with_capacity(drained.len());
        for q in drained {
            let expired = q.triggers.iter().any(|t| matches!(t, JobTrigger::Deadline { tick } if current_tick > *tick));
            if expired {
                self.traces.push(DecisionTrace {
                    job_id: q.context.job_id.clone(),
                    subject_id: q.context.subject_id.clone(),
                    provider_id: q.provider_id.clone(),
                    context_hash: q.context.context_hash(),
                    result_id: String::new(),
                    status: JobStatus::Expired,
                    reason_code: "DEADLINE_EXPIRED".into(),
                    work_used: BTreeMap::new(),
                    tick: current_tick,
                    observer_scope: effective_observer_scope(&q.context),
                    correlation_id: q.correlation_id,
                    cause_event_ids: q.cause_event_ids,
                });
                continue;
            }
            if self.validate_authority(&q.context.subject_id, q.context.stage.as_str(), q.context.decision_epoch, &q.provider_id).is_err() {
                self.traces.push(DecisionTrace {
                    job_id: q.context.job_id.clone(),
                    subject_id: q.context.subject_id.clone(),
                    provider_id: q.provider_id.clone(),
                    context_hash: q.context.context_hash(),
                    result_id: String::new(),
                    status: JobStatus::Cancelled,
                    reason_code: "REVOKED_EPOCH".into(),
                    work_used: BTreeMap::new(),
                    tick: current_tick,
                    observer_scope: effective_observer_scope(&q.context),
                    correlation_id: q.correlation_id,
                    cause_event_ids: q.cause_event_ids,
                });
                continue;
            }
            if self.validate_context_frontier(&q.context).is_err() {
                self.traces.push(DecisionTrace {
                    job_id: q.context.job_id.clone(),
                    subject_id: q.context.subject_id.clone(),
                    provider_id: q.provider_id.clone(),
                    context_hash: q.context.context_hash(),
                    result_id: String::new(),
                    status: JobStatus::Cancelled,
                    reason_code: "STALE_CONTEXT".into(),
                    work_used: BTreeMap::new(),
                    tick: current_tick,
                    observer_scope: effective_observer_scope(&q.context),
                    correlation_id: q.correlation_id,
                    cause_event_ids: q.cause_event_ids,
                });
                continue;
            }
            active_queue.push(q);
        }
        self.queue = active_queue;

        // 2. Dispatch up to max_jobs due jobs fairly across subjects with aging.
        let mut results = Vec::new();
        for _ in 0..max_jobs {
            let Some(chosen_idx) = self.select_next_due_index(current_tick) else {
                break;
            };
            let job = self.queue.remove(chosen_idx);
            self.last_scheduled_subject = Some(job.context.subject_id.clone());

            let job_id = job.context.job_id.clone();
            let interval = job.triggers.iter().find_map(|t| match t {
                JobTrigger::Interval { every_ticks } => Some(*every_ticks),
                _ => None,
            });
            let orig_provider = job.provider_id.clone();
            let orig_ctx = job.context.clone();
            let orig_priority = job.priority;
            let orig_triggers = job.triggers.clone();
            let orig_corr = job.correlation_id.clone();
            let orig_causes = job.cause_event_ids.clone();

            self.begin_job_traced(&job.provider_id, job.context, job.correlation_id, job.cause_event_ids)?;
            if let Some(rec) = self.jobs.get_mut(&job_id) {
                rec.priority = orig_priority;
                rec.triggers = orig_triggers.clone();
            }
            let res = self.advance_job(&job_id, slice)?;
            results.push(res);

            if let Some(every_ticks) = interval {
                let mut next_ctx = orig_ctx;
                next_ctx.job_id = self.next_job_id(&job_id, "interval");
                next_ctx.logical_tick = current_tick.saturating_add(every_ticks);
                self.queue.push(ScheduledJob {
                    provider_id: orig_provider,
                    context: next_ctx,
                    priority: orig_priority,
                    due_tick: current_tick.saturating_add(every_ticks),
                    enqueued_tick: current_tick,
                    triggers: orig_triggers,
                    correlation_id: orig_corr,
                    cause_event_ids: orig_causes,
                });
            }
        }
        Ok(results)
    }

    fn effective_priority(&self, job: &ScheduledJob, current_tick: Tick) -> i64 {
        let age = current_tick.saturating_sub(job.enqueued_tick).max(0);
        job.priority.saturating_add(age.saturating_mul(self.aging_rate))
    }

    fn select_next_due_index(&self, current_tick: Tick) -> Option<usize> {
        let due: Vec<(usize, i64)> = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, j)| j.due_tick <= current_tick)
            .map(|(i, j)| (i, self.effective_priority(j, current_tick)))
            .collect();
        let max_eff = due.iter().map(|(_, eff)| *eff).max()?;
        let top_subjects: BTreeSet<&str> = due
            .iter()
            .filter(|(_, eff)| *eff == max_eff)
            .map(|(i, _)| self.queue[*i].context.subject_id.as_str())
            .collect();
        let chosen_subject = match self.last_scheduled_subject.as_deref() {
            Some(last) => top_subjects
                .iter()
                .copied()
                .find(|s| *s > last)
                .or_else(|| top_subjects.iter().copied().next())?,
            None => *top_subjects.iter().next()?,
        };
        due.into_iter()
            .filter(|(i, eff)| *eff == max_eff && self.queue[*i].context.subject_id == chosen_subject)
            .map(|(i, _)| i)
            .min_by(|&a, &b| {
                let ja = &self.queue[a];
                let jb = &self.queue[b];
                ja.due_tick
                    .cmp(&jb.due_tick)
                    .then(jb.priority.cmp(&ja.priority))
                    .then(ja.context.stage.as_str().cmp(jb.context.stage.as_str()))
                    .then(ja.context.job_id.cmp(&jb.context.job_id))
            })
    }

    // ---------------------------------------------------------------- same-tick provisional transactions (spec 20, D-27, D-28)

    pub fn prepare_tick(&mut self, tx_id: &str) -> Result<()> {
        if let Some((cur, _, _, _)) = &self.active_tx {
            if cur == tx_id {
                return Ok(());
            }
            return Err(NexusError::new(
                ErrorCode::InvalidTransition,
                format!("transaction {cur} is already active; cannot prepare {tx_id}"),
            ));
        }
        for reg in self.providers.values_mut() {
            reg.provider.prepare(tx_id)?;
        }
        self.active_tx = Some((tx_id.into(), self.jobs.clone(), self.accepted_result_ids.clone(), self.queue.clone()));
        Ok(())
    }

    pub fn commit_tick(&mut self, tx_id: &str) -> Result<()> {
        if let Some((cur, _, _, _)) = &self.active_tx {
            if cur != tx_id {
                return Err(NexusError::new(
                    ErrorCode::InvalidTransition,
                    format!("active transaction is {cur}, not {tx_id}"),
                ));
            }
            for reg in self.providers.values_mut() {
                reg.provider.commit(tx_id)?;
            }
            self.active_tx = None;
        }
        Ok(())
    }

    pub fn abort_tick(&mut self, tx_id: &str) -> Result<()> {
        if let Some((cur, _, _, _)) = &self.active_tx {
            if cur != tx_id {
                return Err(NexusError::new(
                    ErrorCode::InvalidTransition,
                    format!("active transaction is {cur}, not {tx_id}"),
                ));
            }
        }
        if let Some((cur, saved_jobs, saved_ids, saved_queue)) = self.active_tx.take() {
            if cur == tx_id {
                for reg in self.providers.values_mut() {
                    reg.provider.abort(tx_id)?;
                }
                self.jobs = saved_jobs;
                self.accepted_result_ids = saved_ids;
                self.queue = saved_queue;
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- persistence & inspection (D-26, D-34)

    /// The runtime's checkpoint, version 2 (spec 19: "A checkpoint shall contain provider descriptors, job contexts ...,
    /// job status, continuation state, consumed budgets, private random state, decision epochs, accepted result IDs,
    /// outstanding requests, outcome cursor, and profile versions"; D-26). The body holds the seed, each provider's
    /// exported state, the leases, every job (provider, context, status, cancelled, result, priority, triggers, work
    /// used, failure code), the accepted result ids, the applied outcome ids and the confirmed outcomes, the scheduler
    /// queue, the live frontiers, the decision journal, the contract receipts (with the payload hash each answers), the
    /// current tick, the aging rate, the last subject scheduled and the next sequence number for jobs the runtime
    /// creates. `checksum` is the hash of the body.
    pub fn export_checkpoint(&self) -> Value {
        let prov_states: BTreeMap<nexus::Text, Value> = self
            .providers
            .iter()
            .map(|(id, p)| (id.into(), p.provider.export_state()))
            .collect();
        let leases_val: Vec<Value> = self
            .leases
            .values()
            .map(|l| {
                Value::map([
                    ("subject_id", l.subject_id.as_str().into()),
                    ("scope", l.scope.as_str().into()),
                    ("provider_id", l.provider_id.as_str().into()),
                    ("epoch", (l.epoch as i64).into()),
                    ("active", l.active.into()),
                ])
            })
            .collect();
        let jobs_val: Vec<Value> = self
            .jobs
            .values()
            .map(|j| {
                Value::map([
                    ("provider_id", j.provider_id.as_str().into()),
                    ("context", j.context.to_value()),
                    ("status", j.status.as_str().into()),
                    ("cancelled", j.cancelled.into()),
                    ("result", j.result.as_ref().map_or(Value::Null, DecisionResult::to_value)),
                    ("priority", Value::Int(j.priority)),
                    ("triggers", Value::List(j.triggers.iter().map(JobTrigger::to_value).collect())),
                    ("work_used", counts_to_value(&j.work_used)),
                    ("failure", j.failure.map_or(Value::Null, |c| c.as_str().into())),
                    ("reason_code", j.reason_code.as_deref().map_or(Value::Null, Value::from)),
                    ("correlation_id", j.correlation_id.as_deref().map_or(Value::Null, Value::from)),
                    ("cause_event_ids", Value::List(j.cause_event_ids.iter().map(|s| s.as_str().into()).collect())),
                ])
            })
            .collect();
        let body = Value::map([
            ("version", CHECKPOINT_VERSION.into()),
            ("seed", (self.seed as i64).into()),
            ("provider_states", Value::Map(prov_states.into())),
            ("leases", Value::List(leases_val)),
            ("jobs", Value::List(jobs_val)),
            ("accepted_result_ids", Value::Map(self.accepted_result_ids.iter().map(|(k, v)| (k.into(), v.as_str().into())).collect())),
            ("applied_outcomes", Value::Map(self.applied_outcomes.iter().map(|(k, v)| (k.into(), v.as_str().into())).collect())),
            ("confirmed_outcomes", Value::List(self.confirmed_outcomes.iter().map(ConfirmedOutcome::to_value).collect())),
            ("queue", Value::List(self.queue.iter().map(ScheduledJob::to_value).collect())),
            ("live_frontiers", Value::Map(self.live_frontiers.iter().map(|(k, v)| (k.into(), v.as_str().into())).collect())),
            ("traces", Value::List(self.traces.iter().map(DecisionTrace::to_value).collect())),
            (
                "receipts",
                Value::List(
                    self.nexus_receipts
                        .iter()
                        .map(|(op, (hash, r))| Value::map([("operation_id", op.as_str().into()), ("payload_hash", hash.as_str().into()), ("receipt", r.to_value())]))
                        .collect(),
                ),
            ),
            ("current_tick", Value::Int(self.current_tick)),
            ("aging_rate", Value::Int(self.aging_rate)),
            ("last_scheduled_subject", self.last_scheduled_subject.as_deref().map_or(Value::Null, Value::from)),
            ("next_auto_seq", Value::Int(self.next_auto_seq as i64)),
        ]);
        let checksum = json::hash(&body);
        Value::map([("body", body), ("checksum", checksum.as_str().into())])
    }

    /// Restores a checkpoint of version 2, or of version 1 by an explicit migration (spec 19: "A provider shall support
    /// explicit state migration or rejection of incompatible checkpoints"): a version 1 body has no queue, triggers,
    /// priorities, work used, confirmed outcomes, frontiers, journal or receipts, and they restore empty, the clock at
    /// 0 and the sequence for new jobs past every job id the body holds. Any other version is refused. The restore is
    /// all-or-nothing: the whole body is read before anything is written, and a provider that refuses its state has
    /// the providers restored before it given back the state they exported just before, so a malformed body, or a
    /// provider that refuses its state, leaves the runtime and every provider as they were.
    pub fn restore_checkpoint(&mut self, cp: &Value) -> Result<()> {
        let body = req(cp, "body")?;
        let checksum = req_str(cp, "checksum")?;
        if json::hash(body) != checksum {
            return Err(bad("oracle checkpoint checksum mismatch"));
        }
        let version = req_int(body, "version")?;
        if version != 1 && version != 2 && version != CHECKPOINT_VERSION {
            return Err(NexusError::new(
                ErrorCode::IncompatibleVersion,
                format!("oracle checkpoint version {version} is not supported (1, 2 or {CHECKPOINT_VERSION})"),
            ));
        }
        let list = |k: &str| -> &[Value] { body.get(k).and_then(Value::as_list).unwrap_or(&[]) };

        let seed = req_int(body, "seed")? as u64;
        let mut leases = BTreeMap::new();
        for lv in list("leases") {
            let l = DecisionLease {
                subject_id: req_str(lv, "subject_id")?,
                scope: req_str(lv, "scope")?,
                provider_id: req_str(lv, "provider_id")?,
                epoch: req_int(lv, "epoch")? as u64,
                active: lv.get("active").and_then(Value::as_bool).unwrap_or(false),
            };
            leases.insert((l.subject_id.clone(), l.scope.clone()), l);
        }
        let mut jobs = BTreeMap::new();
        for jv in list("jobs") {
            let ctx = DecisionContext::from_value(req(jv, "context")?)?;
            let hash = ctx.context_hash();
            let result = match jv.get("result") {
                None | Some(Value::Null) => None,
                Some(rv) => Some(DecisionResult::from_value(rv)?),
            };
            let triggers = jv.get("triggers").and_then(Value::as_list).unwrap_or(&[]).iter().map(JobTrigger::from_value).collect::<Result<Vec<_>>>()?;
            let failure = match jv.get("failure") {
                None | Some(Value::Null) => None,
                Some(Value::Str(code)) => Some(ErrorCode::parse(code).ok_or_else(|| bad(&format!("unknown error code {code}")))?),
                Some(other) => return Err(bad(&format!("a job's failure is an error code, not {other:?}"))),
            };
            let reason_code = jv.get("reason_code").and_then(Value::as_str).map(str::to_string);
            let correlation_id = jv.get("correlation_id").and_then(Value::as_str).map(str::to_string);
            let cause_event_ids = jv
                .get("cause_event_ids")
                .and_then(Value::as_list)
                .map(|l| l.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            jobs.insert(
                ctx.job_id.clone(),
                JobRecord {
                    provider_id: req_str(jv, "provider_id")?,
                    context: ctx,
                    context_hash: hash,
                    status: JobStatus::parse(&req_str(jv, "status")?)?,
                    work_used: counts_from_value(jv.get("work_used"))?,
                    result,
                    cancelled: jv.get("cancelled").and_then(Value::as_bool).unwrap_or(false),
                    priority: jv.get("priority").and_then(Value::as_int).unwrap_or(0),
                    triggers,
                    failure,
                    reason_code,
                    correlation_id,
                    cause_event_ids,
                },
            );
        }
        let confirmed_outcomes = list("confirmed_outcomes").iter().map(ConfirmedOutcome::from_value).collect::<Result<Vec<_>>>()?;
        let queue = list("queue").iter().map(ScheduledJob::from_value).collect::<Result<Vec<_>>>()?;
        let mut live_frontiers = BTreeMap::new();
        if let Some(m) = body.get("live_frontiers").and_then(Value::as_map) {
            for (scope, rev) in m {
                live_frontiers.insert(scope.to_string(), rev.as_str().ok_or_else(|| bad("a live frontier is a revision string"))?.to_string());
            }
        }
        let traces = list("traces").iter().map(DecisionTrace::from_value).collect::<Result<Vec<_>>>()?;
        let mut receipts = BTreeMap::new();
        for rv in list("receipts") {
            receipts.insert(req_str(rv, "operation_id")?, (req_str(rv, "payload_hash")?, nexus::Receipt::from_value(req(rv, "receipt")?)?));
        }
        let current_tick = body.get("current_tick").and_then(Value::as_int).unwrap_or(0);
        let aging_rate = body.get("aging_rate").and_then(Value::as_int).unwrap_or(1);
        let last_scheduled_subject = body.get("last_scheduled_subject").and_then(Value::as_str).map(str::to_string);
        let next_auto_seq = match body.get("next_auto_seq").and_then(Value::as_int) {
            Some(n) if n >= 1 => n as u64,
            // Version 1: past every sequence number a job id the body holds carries.
            _ => 1 + jobs
                .keys()
                .chain(queue.iter().map(|q| &q.context.job_id))
                .filter_map(|id| id.rsplit(':').next().and_then(|n| n.parse::<u64>().ok()))
                .max()
                .unwrap_or(0),
        };

        let applied_outcomes = match body.get("applied_outcomes") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(Value::Map(m)) => {
                let mut out = BTreeMap::new();
                for (k, v) in m {
                    let h = v.as_str().ok_or_else(|| bad("applied_outcomes map values must be hash strings"))?;
                    out.insert(k.to_string(), h.to_string());
                }
                out
            }
            Some(Value::List(l)) => {
                // Explicit migration from v1/v2 checkpoints where applied_outcomes was a list of IDs:
                // backfill canonical hashes from confirmed_outcomes where available.
                let mut out = BTreeMap::new();
                for item in l {
                    if let Some(id) = item.as_str() {
                        let hash = confirmed_outcomes
                            .iter()
                            .find(|c| c.outcome_id == id)
                            .map(|c| {
                                let mut fields = vec![("outcome", c.outcome.clone())];
                                if let Some(j) = &c.job_id {
                                    fields.push(("job_id", j.as_str().into()));
                                }
                                if let Some(s) = &c.subject_id {
                                    fields.push(("subject_id", s.as_str().into()));
                                }
                                outcome_payload_hash(&c.provider_id, &Value::map(fields))
                            })
                            .unwrap_or_default();
                        out.insert(id.to_string(), hash);
                    }
                }
                out
            }
            Some(_) => return Err(bad("applied_outcomes must be a map or legacy list")),
        };
        let accepted_result_ids = match body.get("accepted_result_ids") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(Value::Map(m)) => {
                let mut out = BTreeMap::new();
                for (k, v) in m {
                    let h = v.as_str().ok_or_else(|| bad("accepted_result_ids map values must be hash strings"))?;
                    out.insert(k.to_string(), h.to_string());
                }
                out
            }
            Some(Value::List(l)) => {
                // Explicit v1/v2 checkpoint migration from list of IDs.
                let mut out = BTreeMap::new();
                for item in l {
                    if let Some(id) = item.as_str() {
                        let hash = jobs
                            .values()
                            .filter_map(|j| j.result.as_ref())
                            .find(|r| r.result_id == id)
                            .map(|r| json::hash(&r.to_value()))
                            .unwrap_or_default();
                        out.insert(id.to_string(), hash);
                    }
                }
                out
            }
            Some(_) => return Err(bad("accepted_result_ids must be a map or legacy list")),
        };

        // Each provider's own state is exported first; if a provider refuses its checkpoint state, the providers
        // already restored are given back what they exported, so a provider that refuses its state leaves every
        // provider, and the runtime, as they were. The providers are restored in place (a provider may hold handles
        // that a copy would not carry, as the C callback provider does).
        if let Some(ps) = body.get("provider_states").and_then(Value::as_map) {
            let mut restored: Vec<(String, Value)> = Vec::new();
            for (id, st) in ps {
                let Some(reg) = self.providers.get_mut(id.as_str()) else { continue };
                let backup = reg.provider.export_state();
                if let Err(e) = reg.provider.restore_state(st) {
                    for (done, previous) in restored.into_iter().rev() {
                        if let Some(r) = self.providers.get_mut(&done) {
                            r.provider.restore_state(&previous)?;
                        }
                    }
                    return Err(e);
                }
                restored.push((id.to_string(), backup));
            }
        }
        self.seed = seed;
        self.leases = leases;
        self.jobs = jobs;
        self.accepted_result_ids = accepted_result_ids;
        self.applied_outcomes = applied_outcomes;
        self.confirmed_outcomes = confirmed_outcomes;
        self.queue = queue;
        self.live_frontiers = live_frontiers;
        self.traces = traces;
        self.nexus_receipts = receipts;
        self.current_tick = current_tick;
        self.aging_rate = aging_rate;
        self.last_scheduled_subject = last_scheduled_subject;
        self.next_auto_seq = next_auto_seq;
        self.active_tx = None;
        Ok(())
    }

    /// The next id for a job the runtime creates from `base` (`<base>:<kind>:<n>`), one that is in neither the job table
    /// nor the queue.
    fn next_job_id(&mut self, base: &str, kind: &str) -> String {
        loop {
            let id = format!("{base}:{kind}:{}", self.next_auto_seq);
            self.next_auto_seq += 1;
            if !self.jobs.contains_key(&id) && !self.queue.iter().any(|q| q.context.job_id == id) {
                return id;
            }
        }
    }

    /// Read-only inspection snapshot (spec 25, D-34). Never mutates runtime or provider state.
    pub fn inspect(&self) -> RuntimeInspector {
        RuntimeInspector {
            provider_count: self.providers.len(),
            active_leases: self.leases.values().filter(|l| l.active).count(),
            pending_jobs: self.jobs.values().filter(|j| !j.status.is_terminal()).count(),
            completed_jobs: self.jobs.values().filter(|j| j.status == JobStatus::Completed).count(),
            accepted_results: self.accepted_result_ids.len(),
            queue_depth: self.queue_depth(),
            oldest_job_age: self.oldest_job_age(self.current_tick),
            failed_providers: self
                .providers
                .iter()
                .filter(|(_, p)| p.lifecycle == ProviderLifecycle::Failed)
                .map(|(id, _)| id.clone())
                .collect(),
        }
    }

    pub fn traces(&self) -> &[DecisionTrace] {
        &self.traces
    }

    /// Deterministic scheduling order comparator (spec 11.2):
    /// `(due_tick, Reverse(priority_class), subject_id, stage_id, job_id)`.
    pub fn sort_schedule_keys(items: &mut [(Tick, i64, String, String, String)]) {
        items.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(b.1.cmp(&a.1))
                .then(a.2.cmp(&b.2))
                .then(a.3.cmp(&b.3))
                .then(a.4.cmp(&b.4))
        });
    }
}

/// The version of `DecisionRuntime::export_checkpoint`'s body (v1 and v2 restore via explicit migration).
pub const CHECKPOINT_VERSION: i64 = 3;

fn outcome_payload_hash(provider_id: &str, outcome: &Value) -> String {
    json::hash(&Value::map([("provider_id", provider_id.into()), ("outcome", outcome.clone())]))
}

fn observer_is_privileged(observer: &nexus::Observer) -> bool {
    observer.unrestricted || observer.may_read(nexus::provider::INSPECTION)
}

fn observer_may_see_subject(observer: &nexus::Observer, subject_id: &str) -> bool {
    observer_is_privileged(observer) || observer.id == subject_id || observer.subjects.contains(subject_id)
}

fn observer_may_see_job(observer: &nexus::Observer, subject_id: &str, observer_scope: &str) -> bool {
    if observer_is_privileged(observer) || observer_scope == nexus::provider::PUBLIC_POLICY {
        return true;
    }
    if observer_scope.is_empty() || observer_scope == subject_id {
        observer.id == subject_id || observer.subjects.contains(subject_id) || observer.may_read(nexus::provider::WITNESSED)
    } else {
        observer.may_read(observer_scope)
    }
}

fn counts_to_value(counts: &BTreeMap<String, u64>) -> Value {
    Value::Map(counts.iter().map(|(k, v)| (k.into(), Value::Int(*v as i64))).collect())
}

fn counts_from_value(v: Option<&Value>) -> Result<BTreeMap<String, u64>> {
    let mut out = BTreeMap::new();
    if let Some(m) = v.and_then(Value::as_map) {
        for (k, n) in m {
            match n {
                Value::Int(n) if *n >= 0 => {
                    out.insert(k.to_string(), *n as u64);
                }
                other => return Err(bad(&format!("work used of {k} is a count, not {other:?}"))),
            }
        }
    }
    Ok(out)
}

impl ScheduledJob {
    /// As data: `{provider_id, context, priority, due_tick, enqueued_tick, triggers, correlation_id?, cause_event_ids?}`.
    pub fn to_value(&self) -> Value {
        let mut fields = vec![
            ("provider_id", Value::from(self.provider_id.as_str())),
            ("context", self.context.to_value()),
            ("priority", Value::Int(self.priority)),
            ("due_tick", Value::Int(self.due_tick)),
            ("enqueued_tick", Value::Int(self.enqueued_tick)),
            ("triggers", Value::List(self.triggers.iter().map(JobTrigger::to_value).collect())),
        ];
        if let Some(c) = &self.correlation_id {
            fields.push(("correlation_id", c.as_str().into()));
        }
        if !self.cause_event_ids.is_empty() {
            fields.push(("cause_event_ids", Value::List(self.cause_event_ids.iter().map(|s| s.as_str().into()).collect())));
        }
        Value::map(fields)
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        Ok(ScheduledJob {
            provider_id: req_str(v, "provider_id")?,
            context: DecisionContext::from_value(req(v, "context")?)?,
            priority: req_int(v, "priority")?,
            due_tick: req_int(v, "due_tick")?,
            enqueued_tick: req_int(v, "enqueued_tick")?,
            triggers: v.get("triggers").and_then(Value::as_list).unwrap_or(&[]).iter().map(JobTrigger::from_value).collect::<Result<_>>()?,
            correlation_id: v.get("correlation_id").and_then(Value::as_str).map(str::to_string),
            cause_event_ids: v
                .get("cause_event_ids")
                .and_then(Value::as_list)
                .map(|l| l.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
        })
    }
}

impl ConfirmedOutcome {
    /// As data: `{outcome_id, provider_id, subject_id?, job_id?, outcome, tick}`.
    pub fn to_value(&self) -> Value {
        let mut m = vec![
            ("outcome_id", Value::from(self.outcome_id.as_str())),
            ("provider_id", self.provider_id.as_str().into()),
            ("outcome", self.outcome.clone()),
            ("tick", Value::Int(self.tick)),
        ];
        if let Some(s) = &self.subject_id {
            m.push(("subject_id", s.as_str().into()));
        }
        if let Some(j) = &self.job_id {
            m.push(("job_id", j.as_str().into()));
        }
        Value::map(m)
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        Ok(ConfirmedOutcome {
            outcome_id: req_str(v, "outcome_id")?,
            provider_id: req_str(v, "provider_id")?,
            subject_id: v.get("subject_id").and_then(Value::as_str).map(str::to_string),
            job_id: v.get("job_id").and_then(Value::as_str).map(str::to_string),
            outcome: req(v, "outcome")?.clone(),
            tick: req_int(v, "tick")?,
        })
    }
}

impl DecisionTrace {
    /// As data: `{job_id, subject_id, provider_id, context_hash, result_id, status, reason_code, work_used, tick, observer_scope, correlation_id?, cause_event_ids?}`.
    pub fn to_value(&self) -> Value {
        let mut fields = vec![
            ("job_id", Value::from(self.job_id.as_str())),
            ("subject_id", self.subject_id.as_str().into()),
            ("provider_id", self.provider_id.as_str().into()),
            ("context_hash", self.context_hash.as_str().into()),
            ("result_id", self.result_id.as_str().into()),
            ("status", self.status.as_str().into()),
            ("reason_code", self.reason_code.as_str().into()),
            ("work_used", counts_to_value(&self.work_used)),
            ("tick", Value::Int(self.tick)),
            ("observer_scope", self.observer_scope.as_str().into()),
        ];
        if let Some(c) = &self.correlation_id {
            fields.push(("correlation_id", c.as_str().into()));
        }
        if !self.cause_event_ids.is_empty() {
            fields.push(("cause_event_ids", Value::List(self.cause_event_ids.iter().map(|s| s.as_str().into()).collect())));
        }
        Value::map(fields)
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        let subject_id = req_str(v, "subject_id")?;
        let observer_scope = v
            .get("observer_scope")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| subject_id.clone());
        Ok(DecisionTrace {
            job_id: req_str(v, "job_id")?,
            subject_id,
            provider_id: req_str(v, "provider_id")?,
            context_hash: req_str(v, "context_hash")?,
            result_id: req_str(v, "result_id")?,
            status: JobStatus::parse(&req_str(v, "status")?)?,
            reason_code: req_str(v, "reason_code")?,
            work_used: counts_from_value(v.get("work_used"))?,
            tick: v.get("tick").and_then(Value::as_int).unwrap_or(0),
            observer_scope,
            correlation_id: v.get("correlation_id").and_then(Value::as_str).map(str::to_string),
            cause_event_ids: v
                .get("cause_event_ids")
                .and_then(Value::as_list)
                .map(|l| l.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
        })
    }
}

impl nexus::Provider for DecisionRuntime {
    fn describe(&self) -> nexus::ServiceDescriptor {
        use crate::protocol::messages;
        let mut d = nexus::ServiceDescriptor::new("oracle:runtime", "oracle", env!("CARGO_PKG_VERSION"));
        // Deciding for a subject is the shared family `agent.decisions`, partitioned per subject (NEXUS §7, AUTH-005).
        d.authority_scopes = vec![nexus::ownership::family::DECISIONS.into()];
        let mut schemas: BTreeSet<String> = [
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
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        for reg in self.providers.values() {
            let desc = reg.provider.descriptor();
            schemas.extend(desc.context_schemas);
            schemas.extend(desc.result_schemas);
        }
        d.schemas = schemas.into_iter().collect();
        d.capabilities = [
            nexus::cap::STATE_QUERY,
            nexus::cap::HISTORY_READ,
            nexus::cap::ACTION_SUBMIT,
            nexus::cap::ACTION_STATUS,
            nexus::cap::ACTION_CANCEL,
            nexus::cap::CHECKPOINT_EXPORT,
            nexus::cap::CHECKPOINT_RESTORE,
            nexus::cap::DECISION_COLLECT,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        d
    }

    fn get_frontier(&self, _scope: &str) -> Result<nexus::Frontier> {
        Ok(nexus::Frontier {
            revision: nexus::Revision(format!("r{}", self.traces.len())),
            cursor: self.traces.len() as u64,
            tick: self.current_tick,
        })
    }

    fn query_at(&self, frontier: Option<&nexus::Frontier>, query: &Value, observer: &nexus::Observer) -> Result<nexus::provider::ProjectionPage> {
        let f = self.get_frontier(nexus::journal::DECISION)?;
        if let Some(req_f) = frontier {
            if *req_f != f {
                return Err(NexusError::new(ErrorCode::StaleCursor, "historical frontier unavailable"));
            }
        }
        let privileged = observer_is_privileged(observer);
        let summary = || -> Result<Vec<Value>> {
            if !privileged {
                return Err(NexusError::new(
                    ErrorCode::NotAuthorised,
                    format!("observer {} is not authorised for privileged runtime inspection", observer.id),
                ));
            }
            let insp = self.inspect();
            Ok(vec![Value::map([
                ("providers", (insp.provider_count as i64).into()),
                ("active_leases", (insp.active_leases as i64).into()),
                ("pending_jobs", (insp.pending_jobs as i64).into()),
                ("completed_jobs", (insp.completed_jobs as i64).into()),
                ("queue_depth", (insp.queue_depth as i64).into()),
                ("oldest_job_age", insp.oldest_job_age.into()),
                ("failed_providers", Value::List(insp.failed_providers.iter().map(|s| s.as_str().into()).collect())),
            ])])
        };
        let items = match query {
            Value::Null => summary()?,
            Value::Map(m) if m.is_empty() => summary()?,
            Value::Map(m) => {
                let kind = m
                    .get("kind")
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad("query_at map must include a string \"kind\" field"))?;
                let opt_str = |k: &str| -> Result<Option<&str>> {
                    match m.get(k) {
                        None | Some(Value::Null) => Ok(None),
                        Some(Value::Str(s)) => Ok(Some(s.as_str())),
                        Some(other) => Err(bad(&format!("query_at field {k:?} must be a string, not {other:?}"))),
                    }
                };
                match kind {
                    "summary" | "runtime" => summary()?,
                    "describe" => {
                        let pid = opt_str("provider_id")?;
                        let mut out = Vec::new();
                        if let Some(id) = pid {
                            let reg = self
                                .providers
                                .get(id)
                                .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {id}")))?;
                            let mut desc_map = reg.provider.descriptor().to_value().as_map().cloned().unwrap_or_default();
                            if privileged {
                                desc_map.insert("lifecycle".into(), reg.lifecycle.as_str().into());
                            }
                            out.push(Value::Map(desc_map.into()));
                        } else {
                            for reg in self.providers.values() {
                                let mut desc_map = reg.provider.descriptor().to_value().as_map().cloned().unwrap_or_default();
                                if privileged {
                                    desc_map.insert("lifecycle".into(), reg.lifecycle.as_str().into());
                                }
                                out.push(Value::Map(desc_map.into()));
                            }
                        }
                        out
                    }
                    "jobs" => {
                        let subject_filter = opt_str("subject_id")?;
                        let job_filter = opt_str("job_id")?;
                        if let Some(sid) = subject_filter {
                            if !observer_may_see_subject(observer, sid) {
                                return Err(NexusError::new(
                                    ErrorCode::NotAuthorised,
                                    format!("observer {} is not authorised to inspect jobs for {sid}", observer.id),
                                ));
                            }
                        }
                        let mut out = Vec::new();
                        for (jid, j) in &self.jobs {
                            if subject_filter.map_or(false, |s| j.context.subject_id != s) {
                                continue;
                            }
                            if job_filter.map_or(false, |id| jid != id) {
                                continue;
                            }
                            let scope = effective_observer_scope(&j.context);
                            if !observer_may_see_job(observer, &j.context.subject_id, &scope) {
                                continue;
                            }
                            let mut fields = vec![
                                ("job_id", Value::from(jid.as_str())),
                                ("subject_id", j.context.subject_id.as_str().into()),
                                ("provider_id", j.provider_id.as_str().into()),
                                ("stage", j.context.stage.as_str().into()),
                                ("status", j.status.as_str().into()),
                                ("work_used", counts_to_value(&j.work_used)),
                                ("outcome_confirmed", Value::Bool(self.is_outcome_confirmed(jid))),
                            ];
                            if let Some(rc) = j.reason_code.as_deref().or_else(|| j.result.as_ref().map(|r| r.reason_code.as_str())) {
                                if !rc.is_empty() {
                                    fields.push(("reason_code", rc.into()));
                                }
                            }
                            out.push(Value::map(fields));
                        }
                        for q in &self.queue {
                            if subject_filter.map_or(false, |s| q.context.subject_id != s) {
                                continue;
                            }
                            if job_filter.map_or(false, |id| q.context.job_id != id) {
                                continue;
                            }
                            let scope = effective_observer_scope(&q.context);
                            if !observer_may_see_job(observer, &q.context.subject_id, &scope) {
                                continue;
                            }
                            out.push(Value::map([
                                ("job_id", Value::from(q.context.job_id.as_str())),
                                ("subject_id", q.context.subject_id.as_str().into()),
                                ("provider_id", q.provider_id.as_str().into()),
                                ("stage", q.context.stage.as_str().into()),
                                ("status", JobStatus::Queued.as_str().into()),
                                ("due_tick", Value::Int(q.due_tick)),
                                ("work_used", Value::map([])),
                                ("outcome_confirmed", Value::Bool(false)),
                            ]));
                        }
                        out
                    }
                    "leases" => {
                        let subject_filter = opt_str("subject_id")?;
                        if let Some(sid) = subject_filter {
                            if !observer_may_see_subject(observer, sid) {
                                return Err(NexusError::new(
                                    ErrorCode::NotAuthorised,
                                    format!("observer {} is not authorised to inspect leases for {sid}", observer.id),
                                ));
                            }
                        }
                        self.leases
                            .values()
                            .filter(|l| subject_filter.map_or(true, |s| l.subject_id == s))
                            .filter(|l| observer_may_see_subject(observer, &l.subject_id))
                            .map(|l| {
                                Value::map([
                                    ("subject_id", l.subject_id.as_str().into()),
                                    ("scope", l.scope.as_str().into()),
                                    ("provider_id", l.provider_id.as_str().into()),
                                    ("epoch", Value::Int(l.epoch as i64)),
                                    ("active", Value::Bool(l.active)),
                                ])
                            })
                            .collect()
                    }
                    "frontiers" => {
                        if !privileged {
                            return Err(NexusError::new(
                                ErrorCode::NotAuthorised,
                                format!("observer {} is not authorised for frontier inspection", observer.id),
                            ));
                        }
                        vec![Value::Map(self.live_frontiers.iter().map(|(k, v)| (k.into(), v.as_str().into())).collect())]
                    }
                    "query" => {
                        return Err(NexusError::new(
                            ErrorCode::Unsupported,
                            "provider-to-consumer bound query tokens (decision.query) are not supported",
                        ));
                    }
                    other => return Err(bad(&format!("unknown query_at kind {other:?}"))),
                }
            }
            other => return Err(bad(&format!("query_at expects null or a query object, not {other:?}"))),
        };
        Ok(nexus::provider::ProjectionPage { frontier: f, items })
    }

    /// The decision journal (NEXUS §10): one event per completed decision job, read through the contract (NEXUS §8).
    fn read_events(&self, scope: &str, after: nexus::Cursor, through: Option<nexus::Cursor>, filter: &nexus::EventFilter, observer: &nexus::Observer, limit: usize) -> Result<nexus::provider::EventPage> {
        if scope != nexus::journal::DECISION {
            return Err(NexusError::new(ErrorCode::UnknownReference, format!("the runtime keeps the {} journal, not {scope}", nexus::journal::DECISION)));
        }
        let head = self.traces.len() as u64;
        let through = through.unwrap_or(head);
        if after > head || through > head {
            return Err(NexusError::new(ErrorCode::StaleCursor, format!("cursor beyond the journal head {head}")));
        }
        let end = through.min(after.saturating_add(limit as u64));
        let slice = &self.traces[after as usize..end as usize];
        let next_cursor = end;
        let events = slice
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let (visibility, witnesses) = if t.observer_scope == nexus::provider::PUBLIC_POLICY {
                    (nexus::provider::PUBLIC_POLICY.to_string(), None)
                } else if t.observer_scope.is_empty() || t.observer_scope == t.subject_id {
                    (nexus::provider::WITNESSED.to_string(), Some(vec![Value::from(t.subject_id.as_str())]))
                } else {
                    (t.observer_scope.clone(), None)
                };
                let mut payload_fields = vec![
                    ("job_id", Value::from(t.job_id.as_str())),
                    ("result_id", t.result_id.as_str().into()),
                    ("status", t.status.as_str().into()),
                    ("reason_code", t.reason_code.as_str().into()),
                    ("work_used", counts_to_value(&t.work_used)),
                ];
                if let Some(w) = witnesses {
                    payload_fields.push(("witnesses", Value::List(w)));
                }
                nexus::Event {
                    event_id: format!("oracle:ev:{}", after + i as u64 + 1),
                    source: "oracle:runtime".into(),
                    sequence: after + i as u64 + 1,
                    tick: t.tick,
                    event_type: crate::protocol::messages::journal_event_type(t.status),
                    actor_id: Some(t.subject_id.clone()),
                    subject_ids: vec![t.subject_id.clone()],
                    payload: Value::map(payload_fields),
                    cause_event_ids: t.cause_event_ids.clone(),
                    correlation_id: t.correlation_id.clone().or_else(|| Some(t.job_id.clone())),
                    visibility,
                    schema_version: 1,
                }
            })
            .filter(|e| nexus::provider::event_readable(e, observer) && filter.matches(e))
            .map(Into::into).collect();
        Ok(nexus::provider::EventPage { events, next_cursor, frontier: self.get_frontier("oracle")? })
    }

    /// A submitted intent is one of ORACLE's consumer-to-provider messages (spec 18), its `action_type` one of
    /// `messages::BEGIN`, `messages::ADVANCE` or `messages::OUTCOME` and its parameters that message as data
    /// (`begin_from_parameters`, `advance_from_parameters`, `outcome_from_parameters`). Begin is `accepted` with the
    /// job id as `external_task_id`; advance is `completed` with the results under `details.oracle.results`; outcome
    /// is `completed` with `details.oracle.applied`. A refusal is `rejected` with its code. Anything else is refused
    /// `UNSUPPORTED` with a receipt, not accepted and dropped.
    fn submit(&mut self, intent: &nexus::Intent) -> Result<nexus::Receipt> {
        use crate::protocol::messages;
        let hash = intent.payload_hash();
        if let Some((prev_hash, prev_rec)) = self.nexus_receipts.get(&intent.operation_id) {
            if prev_hash == &hash {
                return Ok(prev_rec.clone());
            }
            return Err(NexusError::new(ErrorCode::DuplicateConflict, format!("{} reused with different payload", intent.operation_id)));
        }
        let mut r = nexus::Receipt::new(&intent.operation_id, nexus::Status::Rejected);
        let traces_before = self.traces.len();
        let outcome: Result<()> = (|| -> Result<()> {
            if intent.schema_version != crate::protocol::PROTOCOL_SCHEMA_VERSION {
                return Err(NexusError::new(
                    ErrorCode::IncompatibleVersion,
                    format!(
                        "unsupported intent schema_version {} (supported: {})",
                        intent.schema_version,
                        crate::protocol::PROTOCOL_SCHEMA_VERSION
                    ),
                ));
            }
            let cur_rev = format!("r{}", self.traces.len());
            for (scope_key, expected) in &intent.expected_revisions {
                if scope_key == "oracle:runtime" || scope_key == "oracle" {
                    if expected != &cur_rev {
                        return Err(NexusError::new(
                            ErrorCode::RevisionConflict,
                            format!("expected oracle revision {expected}, runtime is at {cur_rev}"),
                        ));
                    }
                } else if let Some(live) = self.live_frontiers.get(scope_key) {
                    if expected != live {
                        return Err(NexusError::new(
                            ErrorCode::RevisionConflict,
                            format!("expected frontier {scope_key}={expected}, live frontier is {live}"),
                        ));
                    }
                }
            }
            let corr = intent.correlation_id()?.map(str::to_string);
            let causes = intent.causation_refs()?;
            let params = intent.domain_parameters();
            match intent.action_type.as_str() {
                messages::DESCRIBE => self.describe_from_parameters(&params).map(|providers| {
                    r.status = nexus::Status::Completed;
                    r.message = format!("{} provider(s)", providers.len());
                    r.details = Value::map([("oracle", Value::map([("providers", Value::List(providers))]))]);
                }),
                messages::CONFIGURE => self.configure_from_parameters(&params).map(|(provider_id, lc)| {
                    r.status = nexus::Status::Completed;
                    r.message = format!("provider {provider_id} configured");
                    r.details = Value::map([(
                        "oracle",
                        Value::map([
                            ("provider_id", provider_id.as_str().into()),
                            ("configured", Value::Bool(true)),
                            ("lifecycle", lc.as_str().into()),
                        ]),
                    )]);
                }),
                messages::BEGIN => self.begin_from_parameters(&params, intent.execution_epoch, corr, causes).map(|job_id| {
                    r.status = nexus::Status::Accepted;
                    r.message = format!("job {job_id} began");
                    r.external_task_id = Some(job_id);
                }),
                messages::ADVANCE => self.advance_from_parameters(&params, corr, &causes).map(|results| {
                    r.status = nexus::Status::Completed;
                    r.message = format!("{} result(s)", results.len());
                    r.details = Value::map([("oracle", Value::map([("results", Value::List(results.iter().map(DecisionResult::to_value).collect()))]))]);
                }),
                messages::RESULT => self.result_from_parameters(&params, intent.execution_epoch, corr, &causes).map(|(accepted, res)| {
                    r.status = nexus::Status::Completed;
                    r.message = if accepted { format!("result {} accepted", res.result_id) } else { format!("result {} already accepted", res.result_id) };
                    r.details = Value::map([(
                        "oracle",
                        Value::map([
                            ("accepted", Value::Bool(accepted)),
                            ("job_id", res.job_id.as_str().into()),
                            ("result_id", res.result_id.as_str().into()),
                            ("job_status", res.status.as_str().into()),
                        ]),
                    )]);
                }),
                messages::OUTCOME => self.outcome_from_parameters(&params, corr, &causes).map(|applied| {
                    r.status = nexus::Status::Completed;
                    r.message = if applied { "outcome applied".into() } else { "outcome already applied".into() };
                    r.details = Value::map([("oracle", Value::map([("applied", Value::Bool(applied))]))]);
                }),
                messages::EVENT => self.event_from_parameters(&params, intent.effective_tick, intent.execution_epoch, corr, &causes).map(|(triggered, reevals, skipped)| {
                    r.status = nexus::Status::Completed;
                    r.message = format!("{} triggered, {} reevaluation(s)", triggered.len(), reevals.len());
                    r.details = Value::map([(
                        "oracle",
                        Value::map([
                            ("triggered_jobs", Value::List(triggered.into_iter().map(Value::from).collect())),
                            ("reevaluation_jobs", Value::List(reevals.into_iter().map(Value::from).collect())),
                            ("skipped_revoked", Value::List(skipped.into_iter().map(Value::from).collect())),
                        ]),
                    )]);
                }),
                messages::LEASE => self.lease_from_parameters(&params, intent.execution_epoch).map(|lease| {
                    r.status = nexus::Status::Completed;
                    r.message = format!("lease ({}, {}) epoch {}", lease.subject_id, lease.scope, lease.epoch);
                    r.details = Value::map([(
                        "oracle",
                        Value::map([(
                            "lease",
                            Value::map([
                                ("subject_id", lease.subject_id.as_str().into()),
                                ("scope", lease.scope.as_str().into()),
                                ("provider_id", lease.provider_id.as_str().into()),
                                ("epoch", Value::Int(lease.epoch as i64)),
                                ("active", Value::Bool(lease.active)),
                            ]),
                        )]),
                    )]);
                }),
                messages::FRONTIER => self.frontier_from_parameters(&params).map(|(scope, revision)| {
                    r.status = nexus::Status::Completed;
                    r.message = format!("frontier {scope}={revision}");
                    r.details = Value::map([(
                        "oracle",
                        Value::map([("scope", scope.as_str().into()), ("revision", revision.as_str().into())]),
                    )]);
                }),
                messages::TRANSACTION => self.transaction_from_parameters(&params).map(|(tx_id, phase)| {
                    r.status = nexus::Status::Completed;
                    r.message = format!("transaction {tx_id} {phase}");
                    r.details = Value::map([(
                        "oracle",
                        Value::map([("tx_id", tx_id.as_str().into()), ("phase", phase.as_str().into())]),
                    )]);
                }),
                messages::CANCEL => Err(NexusError::new(
                    ErrorCode::Unsupported,
                    "use nexus::Provider::cancel(operation_id, reason) for decision.cancel",
                )),
                messages::STATUS => Err(NexusError::new(
                    ErrorCode::Unsupported,
                    "use nexus::Provider::status(operation_id) for decision.status",
                )),
                messages::CHECKPOINT => Err(NexusError::new(
                    ErrorCode::Unsupported,
                    "use nexus::contract::Checkpoint for decision.checkpoint",
                )),
                messages::QUERY | messages::QUERY_RESULT => Err(NexusError::new(
                    ErrorCode::Unsupported,
                    "bound query tokens (decision.query / decision.query_result) are not supported",
                )),
                other => Err(NexusError::new(
                    ErrorCode::Unsupported,
                    format!("oracle runtime does not support submit action {other:?}"),
                )),
            }
        })();
        if let Err(e) = outcome {
            r.status = nexus::Status::Rejected;
            r.code = Some(e.code);
            r.message = e.message;
        }
        r.event_refs = (traces_before..self.traces.len()).map(|i| format!("oracle:ev:{}", i + 1)).collect();
        r.authority_revision = Some(format!("r{}", self.traces.len()));
        self.nexus_receipts.insert(intent.operation_id.clone(), (hash, r.clone()));
        Ok(r)
    }

    fn status(&self, operation_id: &str) -> Result<nexus::Receipt> {
        let (_, r) = self
            .nexus_receipts
            .get(operation_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown operation {operation_id}")))?;
        let mut out = r.clone();
        if let Some(job_id) = &r.external_task_id {
            if let Some(job) = self.jobs.get(job_id) {
                // Spec 11: "`partial` is a nonterminal state unless the consumer explicitly closes the job and
                // accepts the partial result", so a partial job is running. An exhausted budget is a failure with
                // the stable code WORK_LIMIT_REACHED (NEXUS 20), distinct from a proven infeasibility, which is a
                // completed job with a `no_decision` result (spec 16.1: "Budget exhaustion shall not establish
                // impossibility"). A failed job keeps the code of the error that failed it.
                let (status, code) = match job.status {
                    JobStatus::Running | JobStatus::WaitingInput | JobStatus::Partial => (nexus::Status::Running, None),
                    JobStatus::Completed => (nexus::Status::Completed, None),
                    JobStatus::BudgetExhausted => (nexus::Status::Failed, Some(ErrorCode::WorkLimitReached)),
                    JobStatus::Unsupported => (nexus::Status::Failed, Some(ErrorCode::Unsupported)),
                    JobStatus::Failed => (nexus::Status::Failed, Some(job.failure.unwrap_or(ErrorCode::Internal))),
                    JobStatus::Expired => (nexus::Status::Expired, None),
                    JobStatus::Cancelled => (nexus::Status::Cancelled, None),
                    JobStatus::Queued => (nexus::Status::Queued, None),
                };
                out.status = status;
                out.code = code;
                out.message = format!("job {job_id} {}", job.status.as_str());
                // The job's own disposition as stable codes, in a namespaced field (NEXUS 20: "Preserve native
                // error details in a namespaced field"), so a caller reads it without parsing the message.
                let mut native = vec![("job_status", Value::from(job.status.as_str()))];
                if let Some(res) = &job.result {
                    if res.status == job.status {
                        native.push(("result_id", res.result_id.as_str().into()));
                        native.push(("result_kind", res.kind.as_str().into()));
                    }
                }
                if let Some(rc) = job.reason_code.as_deref().or_else(|| job.result.as_ref().map(|res| res.reason_code.as_str())) {
                    if !rc.is_empty() {
                        native.push(("reason_code", rc.into()));
                    }
                }
                native.push(("work_used", counts_to_value(&job.work_used)));
                native.push(("outcome_confirmed", Value::Bool(self.is_outcome_confirmed(job_id))));
                out.details = Value::map([("oracle", Value::map(native))]);
            } else if let Some(q) = self.queue.iter().find(|q| q.context.job_id == *job_id) {
                // Scheduled and not yet begun (spec 11: `queued`).
                out.status = nexus::Status::Queued;
                out.message = format!("job {job_id} queued, due at tick {}", q.due_tick);
                out.details = Value::map([(
                    "oracle",
                    Value::map([
                        ("job_status", Value::from(JobStatus::Queued.as_str())),
                        ("work_used", Value::map([])),
                        ("outcome_confirmed", Value::Bool(false)),
                    ]),
                )]);
            } else if let Some(t) = self.traces.iter().rev().find(|t| t.job_id == *job_id) {
                // Left the queue without beginning: expired at its deadline, or cancelled as obsolete or stale.
                out.status = match t.status {
                    JobStatus::Expired => nexus::Status::Expired,
                    JobStatus::Failed | JobStatus::BudgetExhausted | JobStatus::Unsupported => nexus::Status::Failed,
                    _ => nexus::Status::Cancelled,
                };
                out.message = format!("job {job_id} {}", t.status.as_str());
                out.details = Value::map([(
                    "oracle",
                    Value::map([
                        ("job_status", Value::from(t.status.as_str())),
                        ("reason_code", t.reason_code.as_str().into()),
                        ("work_used", counts_to_value(&t.work_used)),
                        ("outcome_confirmed", Value::Bool(self.is_outcome_confirmed(job_id))),
                    ]),
                )]);
            }
        }
        Ok(out)
    }

    fn cancel(&mut self, operation_id: &str, reason: &str) -> Result<nexus::Receipt> {
        let current = self.status(operation_id)?;
        if current.status.is_terminal() {
            return Err(NexusError::new(
                ErrorCode::InvalidTransition,
                format!("operation {operation_id} is already {}", current.status.as_str()),
            ));
        }
        if reason == nexus::contract::WITHDRAW_REASON {
            if let Some(job_id) = current.external_task_id.clone() {
                if let Some(j) = self.jobs.remove(&job_id) {
                    if let Some(reg) = self.providers.get_mut(&j.provider_id) {
                        let _ = reg.provider.cancel(&job_id);
                    }
                } else if let Some(pos) = self.queue.iter().position(|q| q.context.job_id == job_id) {
                    self.queue.remove(pos);
                }
            }
            self.nexus_receipts.remove(operation_id);
            let mut withdrawn = current;
            withdrawn.status = nexus::Status::Cancelled;
            withdrawn.message = nexus::contract::WITHDRAW_REASON.into();
            return Ok(withdrawn);
        }
        let reason_code = if reason.is_empty() { "CANCELLED" } else { reason };
        let traces_before = self.traces.len();
        if let Some(job_id) = current.external_task_id.clone() {
            self.cancel_job_with_reason(&job_id, reason_code)?;
        }
        let new_events: Vec<String> = (traces_before..self.traces.len()).map(|i| format!("oracle:ev:{}", i + 1)).collect();
        let auth_rev = format!("r{}", self.traces.len());
        let (_, r) = self
            .nexus_receipts
            .get_mut(operation_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown operation {operation_id}")))?;
        r.status = nexus::Status::Cancelled;
        r.message = reason_code.into();
        r.authority_revision = Some(auth_rev);
        r.event_refs.extend(new_events);
        self.status(operation_id)
    }
}

/// The runtime's checkpoint through the contract (NEXUS §6: `checkpoint.export`, `checkpoint.restore`, which the
/// runtime advertises), so that a host or a composition saves and restores it as it does any other part.
impl nexus::contract::Checkpoint for DecisionRuntime {
    fn state_hash(&self) -> String {
        let cp = DecisionRuntime::export_checkpoint(self);
        cp.get("checksum").and_then(Value::as_str).unwrap_or_default().to_string()
    }

    fn export_checkpoint(&self) -> Result<Value> {
        Ok(DecisionRuntime::export_checkpoint(self))
    }

    fn restore_checkpoint(&mut self, checkpoint: &Value) -> Result<()> {
        DecisionRuntime::restore_checkpoint(self, checkpoint)
    }
}
