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

#[derive(Clone, Debug)]
struct JobRecord {
    provider_id: String,
    context: DecisionContext,
    context_hash: String,
    status: JobStatus,
    work_used: BTreeMap<String, u64>,
    result: Option<DecisionResult>,
    cancelled: bool,
}

/// Read-only runtime snapshot for diagnostics and inspection (spec 25, D-34).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeInspector {
    pub provider_count: usize,
    pub active_leases: usize,
    pub pending_jobs: usize,
    pub completed_jobs: usize,
    pub accepted_results: usize,
    pub failed_providers: Vec<String>,
}

/// Coordinates providers, leases, jobs, provisional transactions, and checkpoints.
#[derive(Clone)]
pub struct DecisionRuntime {
    pub seed: u64,
    providers: BTreeMap<String, RegisteredProvider>,
    leases: BTreeMap<(String, String), DecisionLease>,
    jobs: BTreeMap<String, JobRecord>,
    /// Deduplication set of accepted result IDs (D-24).
    accepted_result_ids: BTreeSet<String>,
    /// Deduplication set of applied outcome IDs (spec 18).
    applied_outcomes: BTreeSet<String>,
    traces: Vec<DecisionTrace>,
    active_tx: Option<(String, BTreeMap<String, JobRecord>, BTreeSet<String>)>,
    nexus_receipts: BTreeMap<String, (String, nexus::Receipt)>,
}

impl DecisionRuntime {
    pub fn new(seed: u64) -> Self {
        DecisionRuntime {
            seed,
            providers: BTreeMap::new(),
            leases: BTreeMap::new(),
            jobs: BTreeMap::new(),
            accepted_result_ids: BTreeSet::new(),
            applied_outcomes: BTreeSet::new(),
            traces: Vec::new(),
            active_tx: None,
            nexus_receipts: BTreeMap::new(),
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
        // Cancel any non-terminal jobs for this subject
        let to_cancel: Vec<String> = self
            .jobs
            .iter()
            .filter(|(_, j)| j.context.subject_id == subject_id && !j.status.is_terminal())
            .map(|(id, _)| id.clone())
            .collect();
        for jid in to_cancel {
            let _ = self.cancel_job(&jid);
        }
        self.grant_lease(subject_id, scope, new_provider_id)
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

    pub fn begin_job(&mut self, provider_id: &str, ctx: DecisionContext) -> Result<()> {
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
        // Validate active lease epoch if a lease exists for this subject/stage scope.
        self.validate_epoch(&ctx.subject_id, ctx.stage.as_str(), ctx.decision_epoch)?;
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
            // Failure isolation: mark only this provider failed (D-33).
            reg.lifecycle = ProviderLifecycle::Failed;
            return Err(e);
        }
        self.jobs.insert(
            ctx.job_id.clone(),
            JobRecord {
                provider_id: provider_id.into(),
                context: ctx,
                context_hash: hash,
                status: JobStatus::Running,
                work_used: BTreeMap::new(),
                result: None,
                cancelled: false,
            },
        );
        Ok(())
    }

    pub fn advance_job(&mut self, job_id: &str, slice: &WorkBudget) -> Result<DecisionResult> {
        let (provider_id, subject_id, stage_str, epoch, prev_work, ctx_hash) = {
            let j = self
                .jobs
                .get(job_id)
                .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
            if j.cancelled || j.status == JobStatus::Cancelled {
                return Err(NexusError::new(ErrorCode::InvalidTransition, format!("job {job_id} was cancelled")));
            }
            (
                j.provider_id.clone(),
                j.context.subject_id.clone(),
                j.context.stage.as_str().to_string(),
                j.context.decision_epoch,
                j.work_used.clone(),
                j.context_hash.clone(),
            )
        };
        self.validate_epoch(&subject_id, &stage_str, epoch)?;

        let reg = self
            .providers
            .get_mut(&provider_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {provider_id}")))?;
        let res = match reg.provider.advance(job_id, slice) {
            Ok(r) => r,
            Err(e) => {
                // Failure isolation: mark failed provider without stopping unrelated scopes (D-33).
                reg.lifecycle = ProviderLifecycle::Failed;
                if let Some(j) = self.jobs.get_mut(job_id) {
                    j.status = JobStatus::Failed;
                }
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

        let j = self.jobs.get_mut(job_id).unwrap();
        j.work_used = res.work_used.clone();
        j.status = res.status;
        if res.status == JobStatus::Completed || res.status == JobStatus::Partial || res.status == JobStatus::BudgetExhausted {
            self.accepted_result_ids.insert(res.result_id.clone());
            j.result = Some(res.clone());
            self.traces.push(DecisionTrace {
                job_id: job_id.into(),
                subject_id,
                provider_id,
                context_hash: ctx_hash,
                result_id: res.result_id.clone(),
                status: res.status,
                reason_code: res.reason_code.clone(),
            });
        }
        Ok(res)
    }

    /// Accepts an asynchronous result from an external provider with fencing, cancellation, and deduplication checks (D-15, D-17, D-24).
    pub fn accept_external_result(&mut self, res: DecisionResult) -> Result<bool> {
        let j = self
            .jobs
            .get_mut(&res.job_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {}", res.job_id)))?;
        // Cancelled job rejects late results (D-15).
        if j.cancelled || j.status == JobStatus::Cancelled {
            return Err(NexusError::new(ErrorCode::InvalidTransition, format!("job {} was cancelled; late result rejected", res.job_id)));
        }
        // Revoked / mismatched epoch rejected (D-17).
        if res.decision_epoch != j.context.decision_epoch {
            return Err(NexusError::new(ErrorCode::NotAuthorised, "external result has revoked/mismatched epoch"));
        }
        // Duplicate result deduplication (D-24): return Ok(false) without re-dispatching.
        if !self.accepted_result_ids.insert(res.result_id.clone()) {
            return Ok(false);
        }
        j.status = res.status;
        j.result = Some(res.clone());
        Ok(true)
    }

    /// Begins a job from `{provider_id, context}` as data (the NEXUS intent parameters) and returns its job id.
    fn begin_from_parameters(&mut self, parameters: &Value) -> Result<String> {
        let provider_id = nexus::message::req_str(parameters, "provider_id")?;
        let ctx = DecisionContext::from_value(nexus::message::req(parameters, "context")?)?;
        let job_id = ctx.job_id.clone();
        self.begin_job(&provider_id, ctx)?;
        Ok(job_id)
    }

    pub fn cancel_job(&mut self, job_id: &str) -> Result<()> {
        let provider_id = {
            let j = self
                .jobs
                .get_mut(job_id)
                .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown job {job_id}")))?;
            j.cancelled = true;
            j.status = JobStatus::Cancelled;
            j.provider_id.clone()
        };
        if let Some(reg) = self.providers.get_mut(&provider_id) {
            let _ = reg.provider.cancel(job_id);
        }
        Ok(())
    }

    pub fn get_result(&self, job_id: &str) -> Option<&DecisionResult> {
        self.jobs.get(job_id).and_then(|j| j.result.as_ref())
    }

    pub fn deliver_outcome(&mut self, provider_id: &str, outcome_id: &str, outcome: &Value) -> Result<bool> {
        // Repeated outcome notification must not apply adaptation twice (spec 18).
        if !self.applied_outcomes.insert(outcome_id.into()) {
            return Ok(false);
        }
        let reg = self
            .providers
            .get_mut(provider_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown provider {provider_id}")))?;
        reg.provider.on_outcome(outcome_id, outcome)?;
        Ok(true)
    }

    // ---------------------------------------------------------------- same-tick provisional transactions (spec 20, D-27, D-28)

    pub fn prepare_tick(&mut self, tx_id: &str) -> Result<()> {
        for reg in self.providers.values_mut() {
            reg.provider.prepare(tx_id)?;
        }
        self.active_tx = Some((tx_id.into(), self.jobs.clone(), self.accepted_result_ids.clone()));
        Ok(())
    }

    pub fn commit_tick(&mut self, tx_id: &str) -> Result<()> {
        if let Some((cur, _, _)) = &self.active_tx {
            if cur == tx_id {
                for reg in self.providers.values_mut() {
                    reg.provider.commit(tx_id)?;
                }
                self.active_tx = None;
            }
        }
        Ok(())
    }

    pub fn abort_tick(&mut self, tx_id: &str) -> Result<()> {
        if let Some((cur, saved_jobs, saved_ids)) = self.active_tx.take() {
            if cur == tx_id {
                for reg in self.providers.values_mut() {
                    reg.provider.abort(tx_id)?;
                }
                self.jobs = saved_jobs;
                self.accepted_result_ids = saved_ids;
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- persistence & inspection (D-26, D-34)

    pub fn export_checkpoint(&self) -> Value {
        let prov_states: BTreeMap<String, Value> = self
            .providers
            .iter()
            .map(|(id, p)| (id.clone(), p.provider.export_state()))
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
                ])
            })
            .collect();
        let body = Value::map([
            ("version", 1.into()),
            ("seed", (self.seed as i64).into()),
            ("provider_states", Value::Map(prov_states)),
            ("leases", Value::List(leases_val)),
            ("jobs", Value::List(jobs_val)),
            ("accepted_result_ids", Value::List(self.accepted_result_ids.iter().map(|s| s.as_str().into()).collect())),
            ("applied_outcomes", Value::List(self.applied_outcomes.iter().map(|s| s.as_str().into()).collect())),
        ]);
        let checksum = json::hash(&body);
        Value::map([("body", body), ("checksum", checksum.as_str().into())])
    }

    pub fn restore_checkpoint(&mut self, cp: &Value) -> Result<()> {
        let body = req(cp, "body")?;
        let checksum = req_str(cp, "checksum")?;
        if json::hash(body) != checksum {
            return Err(bad("oracle checkpoint checksum mismatch"));
        }
        self.seed = req_int(body, "seed")? as u64;
        if let Some(ps) = body.get("provider_states").and_then(Value::as_map) {
            for (id, st) in ps {
                if let Some(reg) = self.providers.get_mut(id) {
                    reg.provider.restore_state(st)?;
                }
            }
        }
        self.leases.clear();
        if let Some(ls) = body.get("leases").and_then(Value::as_list) {
            for lv in ls {
                let l = DecisionLease {
                    subject_id: req_str(lv, "subject_id")?,
                    scope: req_str(lv, "scope")?,
                    provider_id: req_str(lv, "provider_id")?,
                    epoch: req_int(lv, "epoch")? as u64,
                    active: lv.get("active").and_then(Value::as_bool).unwrap_or(false),
                };
                self.leases.insert((l.subject_id.clone(), l.scope.clone()), l);
            }
        }
        self.jobs.clear();
        if let Some(js) = body.get("jobs").and_then(Value::as_list) {
            for jv in js {
                let ctx = DecisionContext::from_value(req(jv, "context")?)?;
                let hash = ctx.context_hash();
                let res = match jv.get("result") {
                    None | Some(Value::Null) => None,
                    Some(rv) => Some(DecisionResult::from_value(rv)?),
                };
                self.jobs.insert(
                    ctx.job_id.clone(),
                    JobRecord {
                        provider_id: req_str(jv, "provider_id")?,
                        context: ctx,
                        context_hash: hash,
                        status: JobStatus::parse(&req_str(jv, "status")?)?,
                        work_used: BTreeMap::new(),
                        result: res,
                        cancelled: jv.get("cancelled").and_then(Value::as_bool).unwrap_or(false),
                    },
                );
            }
        }
        self.accepted_result_ids = body
            .get("accepted_result_ids")
            .and_then(Value::as_list)
            .map(|l| l.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        self.applied_outcomes = body
            .get("applied_outcomes")
            .and_then(Value::as_list)
            .map(|l| l.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        Ok(())
    }

    /// Read-only inspection snapshot (spec 25, D-34). Never mutates runtime or provider state.
    pub fn inspect(&self) -> RuntimeInspector {
        RuntimeInspector {
            provider_count: self.providers.len(),
            active_leases: self.leases.values().filter(|l| l.active).count(),
            pending_jobs: self.jobs.values().filter(|j| !j.status.is_terminal()).count(),
            completed_jobs: self.jobs.values().filter(|j| j.status == JobStatus::Completed).count(),
            accepted_results: self.accepted_result_ids.len(),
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

impl nexus::Provider for DecisionRuntime {
    fn describe(&self) -> nexus::ServiceDescriptor {
        let mut d = nexus::ServiceDescriptor::new("oracle:runtime", "oracle", env!("CARGO_PKG_VERSION"));
        // Deciding for a subject is the shared family `agent.decisions`, partitioned per subject (NEXUS §7, AUTH-005).
        d.authority_scopes = vec![nexus::ownership::family::DECISIONS.into()];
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
            tick: 0,
        })
    }

    fn query_at(&self, frontier: Option<&nexus::Frontier>, _query: &Value, _observer: &nexus::Observer) -> Result<nexus::provider::ProjectionPage> {
        let f = self.get_frontier("oracle")?;
        if let Some(req_f) = frontier {
            if *req_f != f {
                return Err(NexusError::new(ErrorCode::StaleCursor, "historical frontier unavailable"));
            }
        }
        let insp = self.inspect();
        Ok(nexus::provider::ProjectionPage {
            frontier: f,
            items: vec![Value::map([
                ("providers", (insp.provider_count as i64).into()),
                ("pending_jobs", (insp.pending_jobs as i64).into()),
                ("completed_jobs", (insp.completed_jobs as i64).into()),
            ])],
        })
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
            .filter(|_| observer.may_read("public"))
            .map(|(i, t)| nexus::Event {
                event_id: format!("oracle:ev:{}", after + i as u64 + 1),
                source: "oracle:runtime".into(),
                sequence: after + i as u64 + 1,
                tick: 0,
                event_type: "decision.completed".into(),
                actor_id: Some(t.subject_id.clone()),
                subject_ids: vec![t.subject_id.clone()],
                payload: Value::map([("job_id", t.job_id.as_str().into()), ("result_id", t.result_id.as_str().into())]),
                cause_event_ids: vec![],
                correlation_id: Some(t.job_id.clone()),
                visibility: "public".into(),
                schema_version: 1,
            })
            .filter(|e| filter.matches(e))
            .collect();
        Ok(nexus::provider::EventPage { events, next_cursor, frontier: self.get_frontier("oracle")? })
    }

    /// A submitted intent begins a decision job: `action_type` `decision.begin` with `provider_id` and a
    /// `context` (a `DecisionContext` as data). Anything else is refused with a receipt, not accepted and dropped.
    fn submit(&mut self, intent: &nexus::Intent) -> Result<nexus::Receipt> {
        let hash = intent.payload_hash();
        if let Some((prev_hash, prev_rec)) = self.nexus_receipts.get(&intent.operation_id) {
            if prev_hash == &hash {
                return Ok(prev_rec.clone());
            }
            return Err(NexusError::new(ErrorCode::DuplicateConflict, format!("{} reused with different payload", intent.operation_id)));
        }
        let mut r = nexus::Receipt::new(&intent.operation_id, nexus::Status::Rejected);
        r.authority_revision = Some(format!("r{}", self.traces.len()));
        if intent.action_type != "decision.begin" {
            r.code = Some(ErrorCode::Unsupported);
            r.message = format!("oracle begins decision jobs (decision.begin); not {}", intent.action_type);
        } else {
            match self.begin_from_parameters(&intent.parameters) {
                Ok(job_id) => {
                    r.status = nexus::Status::Accepted;
                    r.external_task_id = Some(job_id.clone());
                    r.message = format!("job {job_id} began");
                }
                Err(e) => {
                    r.code = Some(e.code);
                    r.message = e.message;
                }
            }
        }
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
                out.status = match job.status {
                    JobStatus::Running | JobStatus::WaitingInput => nexus::Status::Running,
                    JobStatus::Completed | JobStatus::Partial => nexus::Status::Completed,
                    JobStatus::Failed | JobStatus::Unsupported | JobStatus::BudgetExhausted | JobStatus::Expired => nexus::Status::Failed,
                    JobStatus::Cancelled => nexus::Status::Cancelled,
                    JobStatus::Queued => nexus::Status::Queued,
                };
                out.message = format!("job {job_id} {}", job.status.as_str());
            }
        }
        Ok(out)
    }

    fn cancel(&mut self, operation_id: &str, reason: &str) -> Result<nexus::Receipt> {
        if let Some((_, r)) = self.nexus_receipts.get(operation_id) {
            if let Some(job_id) = r.external_task_id.clone() {
                self.cancel_job(&job_id)?;
            }
        }
        let (_, r) = self
            .nexus_receipts
            .get_mut(operation_id)
            .ok_or_else(|| NexusError::new(ErrorCode::UnknownReference, format!("unknown operation {operation_id}")))?;
        r.status = nexus::Status::Cancelled;
        r.message = reason.into();
        Ok(r.clone())
    }
}
