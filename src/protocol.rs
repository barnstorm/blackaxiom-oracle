//! Decision protocol schemas: descriptors, immutable contexts, typed results, work budgets,
//! job statuses, and external service messages (spec 5, 7, 9, 10, 11, 12, 18).

use nexus::message::{req, req_int, req_str};
use nexus::{json, Envelope, ErrorCode, NexusError, ProtocolVersion, QualifiedId, Result, Tick, Value, PROTOCOL};
use std::collections::{BTreeMap, BTreeSet};

/// Typed decision pipeline stage (spec 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DecisionStage {
    ObservationProcessing,
    Inference,
    Motivation,
    GoalSelection,
    CandidateGeneration,
    Planning,
    Evaluation,
    ActionSelection,
    Assignment,
    Arbitration,
    Adaptation,
}

impl DecisionStage {
    pub fn as_str(self) -> &'static str {
        match self {
            DecisionStage::ObservationProcessing => "observation_processing",
            DecisionStage::Inference => "inference",
            DecisionStage::Motivation => "motivation",
            DecisionStage::GoalSelection => "goal_selection",
            DecisionStage::CandidateGeneration => "candidate_generation",
            DecisionStage::Planning => "planning",
            DecisionStage::Evaluation => "evaluation",
            DecisionStage::ActionSelection => "action_selection",
            DecisionStage::Assignment => "assignment",
            DecisionStage::Arbitration => "arbitration",
            DecisionStage::Adaptation => "adaptation",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        use DecisionStage::*;
        [
            ObservationProcessing,
            Inference,
            Motivation,
            GoalSelection,
            CandidateGeneration,
            Planning,
            Evaluation,
            ActionSelection,
            Assignment,
            Arbitration,
            Adaptation,
        ]
        .into_iter()
        .find(|x| x.as_str() == s)
        .ok_or_else(|| NexusError::new(ErrorCode::InvalidSchema, format!("unknown decision stage {s:?}")))
    }
}

/// Provider lifecycle state (spec 7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderLifecycle {
    Created,
    Configured,
    Ready,
    Draining,
    Stopped,
    Failed,
}

impl ProviderLifecycle {
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderLifecycle::Created => "created",
            ProviderLifecycle::Configured => "configured",
            ProviderLifecycle::Ready => "ready",
            ProviderLifecycle::Draining => "draining",
            ProviderLifecycle::Stopped => "stopped",
            ProviderLifecycle::Failed => "failed",
        }
    }
}

/// Provider determinism classification (spec 19).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Determinism {
    Deterministic,
    SeededDeterministic,
    ExternallyNondeterministic,
}

impl Determinism {
    pub fn as_str(self) -> &'static str {
        match self {
            Determinism::Deterministic => "deterministic",
            Determinism::SeededDeterministic => "seeded_deterministic",
            Determinism::ExternallyNondeterministic => "externally_nondeterministic",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "deterministic" => Ok(Determinism::Deterministic),
            "seeded_deterministic" => Ok(Determinism::SeededDeterministic),
            "externally_nondeterministic" => Ok(Determinism::ExternallyNondeterministic),
            other => Err(NexusError::new(ErrorCode::InvalidSchema, format!("unknown determinism {other:?}"))),
        }
    }
}

/// Provider descriptor (spec 7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderDescriptor {
    pub id: String,
    pub implementation_version: String,
    pub protocol_min: ProtocolVersion,
    pub protocol_max: ProtocolVersion,
    pub stages: BTreeSet<DecisionStage>,
    pub context_schemas: Vec<String>,
    pub result_schemas: Vec<String>,
    pub required_capabilities: BTreeSet<String>,
    pub optional_capabilities: BTreeSet<String>,
    pub determinism: Determinism,
    pub resumable: bool,
    pub checkpoint_supported: bool,
    pub work_units: Vec<String>,
    pub state_schema: Option<String>,
}

impl ProviderDescriptor {
    pub fn new(id: &str, version: &str, stages: &[DecisionStage]) -> Result<Self> {
        QualifiedId::parse(id)?;
        Ok(ProviderDescriptor {
            id: id.into(),
            implementation_version: version.into(),
            protocol_min: PROTOCOL,
            protocol_max: PROTOCOL,
            stages: stages.iter().copied().collect(),
            context_schemas: vec!["decision:action_context@1".into()],
            result_schemas: vec!["decision:action_proposal@1".into()],
            required_capabilities: BTreeSet::new(),
            optional_capabilities: BTreeSet::new(),
            determinism: Determinism::Deterministic,
            resumable: false,
            checkpoint_supported: true,
            work_units: vec!["candidate_evaluation".into()],
            state_schema: None,
        })
    }

    pub fn to_value(&self) -> Value {
        let mut m = BTreeMap::new();
        m.insert("id".into(), self.id.as_str().into());
        m.insert("implementation_version".into(), self.implementation_version.as_str().into());
        m.insert("protocol_min".into(), Value::map([("major", (self.protocol_min.major as i64).into()), ("minor", (self.protocol_min.minor as i64).into())]));
        m.insert("protocol_max".into(), Value::map([("major", (self.protocol_max.major as i64).into()), ("minor", (self.protocol_max.minor as i64).into())]));
        m.insert("stages".into(), Value::List(self.stages.iter().map(|s| s.as_str().into()).collect()));
        m.insert("context_schemas".into(), Value::List(self.context_schemas.iter().map(|s| s.as_str().into()).collect()));
        m.insert("result_schemas".into(), Value::List(self.result_schemas.iter().map(|s| s.as_str().into()).collect()));
        m.insert("required_capabilities".into(), Value::List(self.required_capabilities.iter().map(|s| s.as_str().into()).collect()));
        m.insert("optional_capabilities".into(), Value::List(self.optional_capabilities.iter().map(|s| s.as_str().into()).collect()));
        m.insert("determinism".into(), self.determinism.as_str().into());
        m.insert("resumable".into(), self.resumable.into());
        m.insert("checkpoint_supported".into(), self.checkpoint_supported.into());
        m.insert("work_units".into(), Value::List(self.work_units.iter().map(|s| s.as_str().into()).collect()));
        if let Some(ss) = &self.state_schema {
            m.insert("state_schema".into(), ss.as_str().into());
        }
        Value::Map(m.into())
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        let id = req_str(v, "id")?;
        QualifiedId::parse(&id)?;
        let version = req_str(v, "implementation_version")?;
        let pver = |k: &str| -> Result<ProtocolVersion> {
            match v.get(k) {
                None => Ok(PROTOCOL),
                Some(o) => Ok(ProtocolVersion {
                    major: u32::try_from(req_int(o, "major")?).map_err(|_| bad("bad major"))?,
                    minor: u32::try_from(req_int(o, "minor")?).map_err(|_| bad("bad minor"))?,
                }),
            }
        };
        let list = |k: &str| -> Result<Vec<String>> {
            match v.get(k) {
                None => Ok(Vec::new()),
                Some(Value::List(l)) => l.iter().map(|x| x.as_str().map(str::to_string).ok_or_else(|| bad("expected string list"))).collect(),
                _ => Err(bad("expected list")),
            }
        };
        let stages = list("stages")?.iter().map(|s| DecisionStage::parse(s)).collect::<Result<BTreeSet<_>>>()?;
        let determinism = match v.get("determinism").and_then(Value::as_str) {
            None => Determinism::Deterministic,
            Some(s) => Determinism::parse(s)?,
        };
        Ok(ProviderDescriptor {
            id,
            implementation_version: version,
            protocol_min: pver("protocol_min")?,
            protocol_max: pver("protocol_max")?,
            stages,
            context_schemas: list("context_schemas")?,
            result_schemas: list("result_schemas")?,
            required_capabilities: list("required_capabilities")?.into_iter().collect(),
            optional_capabilities: list("optional_capabilities")?.into_iter().collect(),
            determinism,
            resumable: v.get("resumable").and_then(Value::as_bool).unwrap_or(false),
            checkpoint_supported: v.get("checkpoint_supported").and_then(Value::as_bool).unwrap_or(true),
            work_units: list("work_units")?,
            state_schema: v.get("state_schema").and_then(Value::as_str).map(str::to_string),
        })
    }
}

/// Separate work limits per declared unit (spec 12). As a job's budget (`DecisionContext::budget`), `limits` is the
/// job's total, a hard limit. As a work slice (spec 12: "A work slice shall include the remaining job budget and a
/// per-call limit"), `limits` is the per-call limit and `remaining` the job budget left, per unit, which
/// `DecisionRuntime::advance_job` fills from the job's budget and the work it has used. A provider spends at most
/// `allowed_for(unit)` in the call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkBudget {
    pub limits: BTreeMap<String, u64>,
    /// The job budget left, per unit; a unit absent here has no job budget declared.
    pub remaining: BTreeMap<String, u64>,
}

impl WorkBudget {
    pub fn single(unit: &str, limit: u64) -> Self {
        let mut limits = BTreeMap::new();
        limits.insert(unit.into(), limit);
        WorkBudget { limits, remaining: BTreeMap::new() }
    }

    pub fn limit_for(&self, unit: &str) -> u64 {
        self.limits.get(unit).copied().unwrap_or(0)
    }

    /// The job budget left for `unit`, when the slice carries one.
    pub fn remaining_for(&self, unit: &str) -> Option<u64> {
        self.remaining.get(unit).copied()
    }

    /// What a provider may spend of `unit` in this call: the per-call limit, held to the job budget left.
    pub fn allowed_for(&self, unit: &str) -> u64 {
        let per_call = self.limit_for(unit);
        self.remaining_for(unit).map_or(per_call, |left| per_call.min(left))
    }

    /// Validates that `next` usage is monotonically non-decreasing relative to `prev` (spec 12).
    pub fn validate_monotonic(prev: &BTreeMap<String, u64>, next: &BTreeMap<String, u64>) -> Result<()> {
        for (unit, prev_val) in prev {
            let cur = next.get(unit).copied().unwrap_or(0);
            if cur < *prev_val {
                return Err(NexusError::new(
                    ErrorCode::InvalidSchema,
                    format!("work unit {unit} counter decreased from {prev_val} to {cur}"),
                ));
            }
        }
        Ok(())
    }

    pub fn exceeds(&self, used: &BTreeMap<String, u64>) -> bool {
        for (unit, limit) in &self.limits {
            if used.get(unit).copied().unwrap_or(0) > *limit {
                return true;
            }
        }
        false
    }

    /// As data: `{unit: limit, ...}`, and with a job budget left, `remaining: {unit: left, ...}` beside the limits.
    pub fn to_value(&self) -> Value {
        let mut m: BTreeMap<nexus::Text, Value> = self.limits.iter().map(|(k, v)| (k.into(), Value::Int(*v as i64))).collect();
        if !self.remaining.is_empty() {
            m.insert("remaining".into(), Value::Map(self.remaining.iter().map(|(k, v)| (k.into(), Value::Int(*v as i64))).collect()));
        }
        Value::Map(m.into())
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        let counts = |m: &BTreeMap<nexus::Text, Value>| -> Result<BTreeMap<String, u64>> {
            let mut out = BTreeMap::new();
            for (k, val) in m {
                let n = val.as_int().ok_or_else(|| bad("budget limit must be int"))?;
                if n < 0 {
                    return Err(bad("budget limit must be non-negative"));
                }
                out.insert(k.to_string(), n as u64);
            }
            Ok(out)
        };
        let mut b = WorkBudget::default();
        if let Some(m) = v.as_map() {
            let mut limits = m.clone();
            if let Some(rem) = limits.remove("remaining") {
                let rem = rem.as_map().ok_or_else(|| bad("remaining must be a map of units to counts"))?;
                b.remaining = counts(rem)?;
            }
            b.limits = counts(&limits)?;
        }
        Ok(b)
    }
}

/// Immutable, observer-scoped decision context for one job (spec 9).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionContext {
    pub job_id: String,
    pub subject_id: String,
    pub stage: DecisionStage,
    pub profile_id: String,
    pub decision_epoch: u64,
    pub logical_tick: Tick,
    pub frontier: BTreeMap<String, String>,
    pub observer_scope: String,
    pub goals: Vec<String>,
    pub belief_view: Value,
    pub action_schema_refs: Vec<String>,
    pub commitment_refs: Vec<String>,
    pub model_capabilities: BTreeSet<String>,
    pub budget: WorkBudget,
    pub random_seed: u64,
    pub random_counter: u64,
    /// Domain-specific payload (e.g. candidate actions, GOAP problem, CSP problem).
    pub payload: Value,
}

impl DecisionContext {
    pub fn new(job_id: &str, subject_id: &str, stage: DecisionStage, tick: Tick, epoch: u64) -> Self {
        DecisionContext {
            job_id: job_id.into(),
            subject_id: subject_id.into(),
            stage,
            profile_id: "default:profile@1".into(),
            decision_epoch: epoch,
            logical_tick: tick,
            frontier: BTreeMap::new(),
            observer_scope: subject_id.into(),
            goals: Vec::new(),
            belief_view: Value::Map(BTreeMap::new().into()),
            action_schema_refs: Vec::new(),
            commitment_refs: Vec::new(),
            model_capabilities: BTreeSet::new(),
            budget: WorkBudget::single("candidate_evaluation", 1024),
            random_seed: 0,
            random_counter: 0,
            payload: Value::Map(BTreeMap::new().into()),
        }
    }

    pub fn to_value(&self) -> Value {
        Value::map([
            ("job_id", self.job_id.as_str().into()),
            ("subject_id", self.subject_id.as_str().into()),
            ("stage", self.stage.as_str().into()),
            ("profile_id", self.profile_id.as_str().into()),
            ("decision_epoch", (self.decision_epoch as i64).into()),
            ("logical_tick", self.logical_tick.into()),
            ("frontier", Value::Map(self.frontier.iter().map(|(k, v)| (k.into(), v.as_str().into())).collect())),
            ("observer_scope", self.observer_scope.as_str().into()),
            ("goals", Value::List(self.goals.iter().map(|s| s.as_str().into()).collect())),
            ("belief_view", self.belief_view.clone()),
            ("action_schema_refs", Value::List(self.action_schema_refs.iter().map(|s| s.as_str().into()).collect())),
            ("commitment_refs", Value::List(self.commitment_refs.iter().map(|s| s.as_str().into()).collect())),
            ("model_capabilities", Value::List(self.model_capabilities.iter().map(|s| s.as_str().into()).collect())),
            ("budget", self.budget.to_value()),
            ("random_seed", (self.random_seed as i64).into()),
            ("random_counter", (self.random_counter as i64).into()),
            ("payload", self.payload.clone()),
        ])
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        let list = |k: &str| -> Vec<String> {
            v.get(k)
                .and_then(Value::as_list)
                .map(|l| l.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        let frontier = v
            .get("frontier")
            .and_then(Value::as_map)
            .map(|m| m.iter().filter_map(|(k, val)| val.as_str().map(|s| (k.into(), s.to_string()))).collect())
            .unwrap_or_default();
        Ok(DecisionContext {
            job_id: req_str(v, "job_id")?,
            subject_id: req_str(v, "subject_id")?,
            stage: DecisionStage::parse(&req_str(v, "stage")?)?,
            profile_id: v.get("profile_id").and_then(Value::as_str).unwrap_or("default:profile@1").into(),
            decision_epoch: u64::try_from(req_int(v, "decision_epoch")?).map_err(|_| bad("bad decision_epoch"))?,
            logical_tick: req_int(v, "logical_tick")?,
            frontier,
            observer_scope: v.get("observer_scope").and_then(Value::as_str).unwrap_or("").into(),
            goals: list("goals"),
            belief_view: v.get("belief_view").cloned().unwrap_or(Value::Map(BTreeMap::new().into())),
            action_schema_refs: list("action_schema_refs"),
            commitment_refs: list("commitment_refs"),
            model_capabilities: list("model_capabilities").into_iter().collect(),
            budget: v.get("budget").map(WorkBudget::from_value).transpose()?.unwrap_or_default(),
            random_seed: v.get("random_seed").and_then(Value::as_int).unwrap_or(0) as u64,
            random_counter: v.get("random_counter").and_then(Value::as_int).unwrap_or(0) as u64,
            payload: v.get("payload").cloned().unwrap_or(Value::Map(BTreeMap::new().into())),
        })
    }

    pub fn context_hash(&self) -> String {
        json::hash(&self.to_value())
    }
}

/// Explicit job lifecycle status (spec 10, 11).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    Running,
    WaitingInput,
    Completed,
    Partial,
    BudgetExhausted,
    Cancelled,
    Expired,
    Failed,
    Unsupported,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JobStatus::Queued => "queued",
            JobStatus::Running => "running",
            JobStatus::WaitingInput => "waiting_input",
            JobStatus::Completed => "completed",
            JobStatus::Partial => "partial",
            JobStatus::BudgetExhausted => "budget_exhausted",
            JobStatus::Cancelled => "cancelled",
            JobStatus::Expired => "expired",
            JobStatus::Failed => "failed",
            JobStatus::Unsupported => "unsupported",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        use JobStatus::*;
        [Queued, Running, WaitingInput, Completed, Partial, BudgetExhausted, Cancelled, Expired, Failed, Unsupported]
            .into_iter()
            .find(|x| x.as_str() == s)
            .ok_or_else(|| bad(&format!("unknown job status {s:?}")))
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JobStatus::Completed | JobStatus::BudgetExhausted | JobStatus::Cancelled | JobStatus::Expired | JobStatus::Failed | JobStatus::Unsupported
        )
    }
}

/// Typed decision result kind (spec 10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultKind {
    ActionProposal,
    PlanProposal,
    GoalProposal,
    AssignmentProposal,
    BeliefUpdate,
    CandidateSet,
    Evaluation,
    InformationRequest,
    Wait,
    NoDecision,
}

impl ResultKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ResultKind::ActionProposal => "action_proposal",
            ResultKind::PlanProposal => "plan_proposal",
            ResultKind::GoalProposal => "goal_proposal",
            ResultKind::AssignmentProposal => "assignment_proposal",
            ResultKind::BeliefUpdate => "belief_update",
            ResultKind::CandidateSet => "candidate_set",
            ResultKind::Evaluation => "evaluation",
            ResultKind::InformationRequest => "information_request",
            ResultKind::Wait => "wait",
            ResultKind::NoDecision => "no_decision",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        use ResultKind::*;
        [
            ActionProposal,
            PlanProposal,
            GoalProposal,
            AssignmentProposal,
            BeliefUpdate,
            CandidateSet,
            Evaluation,
            InformationRequest,
            Wait,
            NoDecision,
        ]
        .into_iter()
        .find(|x| x.as_str() == s)
        .ok_or_else(|| bad(&format!("unknown result kind {s:?}")))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Score {
    pub scale: String,
    pub value: i64,
}

/// Typed decision result returned by any provider (spec 10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionResult {
    pub job_id: String,
    pub result_id: String,
    pub decision_epoch: u64,
    pub status: JobStatus,
    pub kind: ResultKind,
    pub frontier: BTreeMap<String, String>,
    pub proposal: Value,
    pub dependencies: Vec<String>,
    pub score: Option<Score>,
    pub work_used: BTreeMap<String, u64>,
    pub reason_code: String,
    pub valid_until_tick: Option<Tick>,
}

impl DecisionResult {
    pub fn completed(ctx: &DecisionContext, result_id: &str, kind: ResultKind, proposal: Value) -> Self {
        DecisionResult {
            job_id: ctx.job_id.clone(),
            result_id: result_id.into(),
            decision_epoch: ctx.decision_epoch,
            status: JobStatus::Completed,
            kind,
            frontier: ctx.frontier.clone(),
            proposal,
            dependencies: Vec::new(),
            score: None,
            work_used: BTreeMap::new(),
            reason_code: "OK".into(),
            valid_until_tick: None,
        }
    }

    pub fn no_decision(ctx: &DecisionContext, result_id: &str, reason: &str) -> Self {
        let mut r = Self::completed(ctx, result_id, ResultKind::NoDecision, Value::Null);
        r.reason_code = reason.into();
        r
    }

    pub fn to_value(&self) -> Value {
        let mut m = BTreeMap::new();
        m.insert("job_id".into(), self.job_id.as_str().into());
        m.insert("result_id".into(), self.result_id.as_str().into());
        m.insert("decision_epoch".into(), (self.decision_epoch as i64).into());
        m.insert("status".into(), self.status.as_str().into());
        m.insert("kind".into(), self.kind.as_str().into());
        m.insert("frontier".into(), Value::Map(self.frontier.iter().map(|(k, v)| (k.into(), v.as_str().into())).collect()));
        m.insert("proposal".into(), self.proposal.clone());
        m.insert("dependencies".into(), Value::List(self.dependencies.iter().map(|s| s.as_str().into()).collect()));
        if let Some(sc) = &self.score {
            m.insert("score".into(), Value::map([("scale", sc.scale.as_str().into()), ("value", sc.value.into())]));
        }
        m.insert("work_used".into(), Value::Map(self.work_used.iter().map(|(k, v)| (k.into(), Value::Int(*v as i64))).collect()));
        m.insert("reason_code".into(), self.reason_code.as_str().into());
        if let Some(v) = self.valid_until_tick {
            m.insert("valid_until_tick".into(), v.into());
        }
        Value::Map(m.into())
    }

    pub fn from_value(v: &Value) -> Result<Self> {
        let frontier = v
            .get("frontier")
            .and_then(Value::as_map)
            .map(|m| m.iter().filter_map(|(k, val)| val.as_str().map(|s| (k.into(), s.to_string()))).collect())
            .unwrap_or_default();
        let dependencies = v
            .get("dependencies")
            .and_then(Value::as_list)
            .map(|l| l.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let score = match v.get("score") {
            None | Some(Value::Null) => None,
            Some(s) => Some(Score { scale: req_str(s, "scale")?, value: req_int(s, "value")? }),
        };
        let mut work_used = BTreeMap::new();
        if let Some(wm) = v.get("work_used").and_then(Value::as_map) {
            for (k, val) in wm {
                let n = val.as_int().ok_or_else(|| bad("work_used must be int"))?;
                if n < 0 {
                    return Err(bad("work_used must be non-negative"));
                }
                work_used.insert(k.to_string(), n as u64);
            }
        }
        Ok(DecisionResult {
            job_id: req_str(v, "job_id")?,
            result_id: req_str(v, "result_id")?,
            decision_epoch: u64::try_from(req_int(v, "decision_epoch")?).map_err(|_| bad("bad decision_epoch"))?,
            status: JobStatus::parse(&req_str(v, "status")?)?,
            kind: ResultKind::parse(&req_str(v, "kind")?)?,
            frontier,
            proposal: v.get("proposal").cloned().unwrap_or(Value::Null),
            dependencies,
            score,
            work_used,
            reason_code: v.get("reason_code").and_then(Value::as_str).unwrap_or("").into(),
            valid_until_tick: v.get("valid_until_tick").and_then(Value::as_int),
        })
    }
}

/// Supported schema version for ORACLE's NEXUS `Intent::schema_version` and `Envelope::schema_version` payloads
/// (ORACLE §18, NEXUS §5; OR-R02.T4).
pub const PROTOCOL_SCHEMA_VERSION: u32 = 1;

/// ORACLE's own protocol message names, defined once (spec 18's message table; rule 2: an engine's own message
/// names live in that engine). Over wire / external endpoints these travel in canonical `nexus::Envelope` with
/// `schema.id = "oracle:<message>"` and `schema.version = PROTOCOL_SCHEMA_VERSION` (`envelope_schema`).
/// The decision journal's event types are the job statuses of spec 10 under `decision.` (`journal_event_type`).
pub mod messages {
    use super::{bad, JobStatus};
    use nexus::{ErrorCode, NexusError, Result};

    /// Qualified `nexus::Envelope::schema_id` namespace prefix for ORACLE messages.
    pub const ENVELOPE_NAMESPACE: &str = "oracle:";

    pub const DESCRIBE: &str = "decision.describe";
    pub const CONFIGURE: &str = "decision.configure";
    pub const BEGIN: &str = "decision.begin";
    pub const ADVANCE: &str = "decision.advance";
    pub const QUERY: &str = "decision.query";
    pub const QUERY_RESULT: &str = "decision.query_result";
    pub const RESULT: &str = "decision.result";
    pub const CANCEL: &str = "decision.cancel";
    pub const STATUS: &str = "decision.status";
    pub const OUTCOME: &str = "decision.outcome";
    pub const CHECKPOINT: &str = "decision.checkpoint";

    // Runtime contract operations beyond the 11 §18 external-service messages, defined once here (Rule 2;
    // schemas/protocol_conformance.md):
    /// Deliver an event trigger to the scheduler / active lease holder (ORACLE §11.2; OR-R02.T3).
    pub const EVENT: &str = "decision.event";
    /// Grant, transfer, or revoke a decision lease for `(subject_id, scope)` (ORACLE §6.2; OR-R02.T5).
    pub const LEASE: &str = "decision.lease";
    /// Register a live context frontier revision for `STALE_CONTEXT` validation (ORACLE §9; OR-R02.T5).
    pub const FRONTIER: &str = "decision.frontier";
    /// Drive same-tick provisional transactions: `prepare`, `commit`, or `abort` (ORACLE §20; OR-R02.T5).
    pub const TRANSACTION: &str = "decision.transaction";

    /// The canonical `nexus::Envelope::schema_id` for an ORACLE message name (e.g. `"oracle:decision.begin"`).
    pub fn envelope_schema(msg_type: &str) -> String {
        format!("{ENVELOPE_NAMESPACE}{msg_type}")
    }

    /// Extracts the ORACLE message name from a canonical `nexus::Envelope::schema_id` (`"oracle:decision.<op>"`).
    /// Refuses foreign namespaces with `Unsupported` and malformed schemas with `InvalidSchema`.
    pub fn from_envelope_schema(schema_id: &str) -> Result<&str> {
        let Some(rest) = schema_id.strip_prefix(ENVELOPE_NAMESPACE) else {
            return Err(NexusError::new(
                ErrorCode::Unsupported,
                format!("envelope schema {schema_id:?} is not in the oracle namespace"),
            ));
        };
        if !rest.starts_with("decision.") || rest.len() <= "decision.".len() {
            return Err(bad(&format!("invalid oracle decision schema {schema_id:?}")));
        }
        Ok(rest)
    }

    /// The decision journal's event type for a job that reached `status`: `decision.completed`, `decision.partial`,
    /// `decision.budget_exhausted`, `decision.cancelled`, `decision.expired`, `decision.failed` and so on, one per
    /// status value of spec 10.
    pub fn journal_event_type(status: JobStatus) -> String {
        format!("decision.{}", status.as_str())
    }
}

/// Constructs a validated canonical `nexus::Envelope` carrying an ORACLE protocol message (ORACLE §18:
/// "Use the shared Integration SDK envelope when available"; Rule 2: one envelope for one message).
#[allow(clippy::too_many_arguments)]
pub fn decision_envelope(
    msg_type: &str,
    message_id: &str,
    session_id: &str,
    source: &str,
    destination: &str,
    sequence: u64,
    logical_tick: Tick,
    correlation_id: &str,
    causation_refs: Vec<String>,
    payload: Value,
) -> Result<Envelope> {
    let env = Envelope {
        protocol: PROTOCOL,
        schema_id: messages::envelope_schema(msg_type),
        schema_version: PROTOCOL_SCHEMA_VERSION,
        message_id: message_id.into(),
        session_id: session_id.into(),
        source: source.into(),
        destination: destination.into(),
        sequence,
        logical_tick,
        correlation_id: correlation_id.into(),
        causation_refs,
        payload,
    };
    validate_decision_envelope(&env)?;
    Ok(env)
}

/// Validates a canonical `nexus::Envelope` carrying an ORACLE message: protocol negotiation (1.0),
/// `oracle:decision.*` schema ID, `schema_version == PROTOCOL_SCHEMA_VERSION`, and non-empty routing/correlation
/// identifiers (ORACLE §18, NEXUS §5; OR-R02.T4, ARC-02).
pub fn validate_decision_envelope(env: &Envelope) -> Result<()> {
    nexus::message::negotiate((PROTOCOL, PROTOCOL), (env.protocol, env.protocol))?;
    QualifiedId::parse(&env.schema_id)?;
    let _ = messages::from_envelope_schema(&env.schema_id)?;
    if env.schema_version != PROTOCOL_SCHEMA_VERSION {
        return Err(NexusError::new(
            ErrorCode::IncompatibleVersion,
            format!("unsupported oracle envelope schema version {} (supported: {})", env.schema_version, PROTOCOL_SCHEMA_VERSION),
        ));
    }
    for (field, val) in [
        ("message_id", env.message_id.as_str()),
        ("session_id", env.session_id.as_str()),
        ("source", env.source.as_str()),
        ("destination", env.destination.as_str()),
        ("correlation_id", env.correlation_id.as_str()),
    ] {
        if val.is_empty() {
            return Err(bad(&format!("envelope field {field:?} must not be empty")));
        }
    }
    Ok(())
}

/// Decodes a canonical `nexus::Envelope` (`migrated == false`) or explicitly migrates a pre-canonical legacy v0
/// `DecisionMessage` JSON object (`{"type": "decision.*", "message_id", "session_id", "sender", "recipient",
/// "job_id"?, "decision_epoch", "sequence", "payload"}`) into a canonical `nexus::Envelope` (`migrated == true`).
/// Unsupported protocol versions, schema versions, and versioned legacy objects fail with `IncompatibleVersion`;
/// malformed values fail with `InvalidSchema` (ORACLE §18, DOC-02; OR-R02.T4).
pub fn decode_decision_envelope(v: &Value) -> Result<(Envelope, bool)> {
    let Some(m) = v.as_map() else {
        return Err(bad("decision envelope must be a JSON object"));
    };
    if m.contains_key("protocol") || m.contains_key("schema") {
        let env = Envelope::from_value(v)?;
        validate_decision_envelope(&env)?;
        return Ok((env, false));
    }
    if m.contains_key("type") {
        if m.contains_key("version") {
            return Err(NexusError::new(
                ErrorCode::IncompatibleVersion,
                "legacy decision message carries an unsupported version field",
            ));
        }
        let msg_type = req_str(v, "type")?;
        if !msg_type.starts_with("decision.") || msg_type.len() <= "decision.".len() {
            return Err(bad(&format!("legacy decision message type must be decision.*, not {msg_type:?}")));
        }
        let message_id = req_str(v, "message_id")?;
        let session_id = req_str(v, "session_id")?;
        let sender = req_str(v, "sender")?;
        let recipient = req_str(v, "recipient")?;
        let _epoch = u64::try_from(req_int(v, "decision_epoch")?).map_err(|_| bad("bad decision_epoch"))?;
        let sequence = u64::try_from(req_int(v, "sequence")?).map_err(|_| bad("bad sequence"))?;
        let payload = req(v, "payload")?.clone();
        let job_id = match v.get("job_id") {
            None | Some(Value::Null) => None,
            Some(Value::Str(s)) if !s.is_empty() => Some(s.to_string()),
            Some(_) => return Err(bad("legacy job_id must be a non-empty string")),
        };
        let correlation_id = job_id.unwrap_or_else(|| message_id.clone());
        let env = decision_envelope(
            &msg_type,
            &message_id,
            &session_id,
            &sender,
            &recipient,
            sequence,
            0,
            &correlation_id,
            Vec::new(),
            payload,
        )?;
        return Ok((env, true));
    }
    Err(bad("unrecognized decision envelope: expected canonical nexus::Envelope or legacy v0 decision message"))
}

pub(crate) fn bad(m: &str) -> NexusError {
    NexusError::new(ErrorCode::InvalidSchema, m)
}
