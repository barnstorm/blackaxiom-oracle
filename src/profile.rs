//! Versioned decision profiles, stage pipelines, validation, and semantic diff (spec 8, 25, D-06, D-07, D-35).

use crate::arbiter::ArbitrationPolicy;
use crate::protocol::{bad, DecisionStage, ProviderDescriptor, WorkBudget};
use nexus::{json, ErrorCode, NexusError, QualifiedId, Result, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageSpec {
    pub id: String,
    pub stage_type: DecisionStage,
    pub provider_id: String,
    pub inputs: Vec<String>,
    pub fallback_stage: Option<String>,
    pub interval_ticks: Option<i64>,
    pub budget: WorkBudget,
    /// Optional explicit iteration bound for feedback loops (spec 8, D-35).
    pub max_feedback_iterations: Option<u32>,
}

impl StageSpec {
    pub fn new(id: &str, stage_type: DecisionStage, provider_id: &str) -> Self {
        StageSpec {
            id: id.into(),
            stage_type,
            provider_id: provider_id.into(),
            inputs: Vec::new(),
            fallback_stage: None,
            interval_ticks: None,
            budget: WorkBudget::default(),
            max_feedback_iterations: None,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut m = BTreeMap::new();
        m.insert("id".into(), self.id.as_str().into());
        m.insert("type".into(), self.stage_type.as_str().into());
        m.insert("provider".into(), self.provider_id.as_str().into());
        m.insert("inputs".into(), Value::List(self.inputs.iter().map(|s| s.as_str().into()).collect()));
        if let Some(fb) = &self.fallback_stage {
            m.insert("fallback".into(), fb.as_str().into());
        }
        if let Some(iv) = self.interval_ticks {
            m.insert("interval_ticks".into(), iv.into());
        }
        m.insert("budget".into(), self.budget.to_value());
        if let Some(mfi) = self.max_feedback_iterations {
            m.insert("max_feedback_iterations".into(), (mfi as i64).into());
        }
        Value::Map(m.into())
    }
}

/// Versioned decision profile combining providers, stages, and arbitration policy (spec 8.1, 25).
#[derive(Clone, Debug)]
pub struct DecisionProfile {
    pub id: String,
    pub version: u32,
    pub stages: Vec<StageSpec>,
    pub required_capabilities: BTreeSet<String>,
    pub arbitration_policy: ArbitrationPolicy,
}

impl DecisionProfile {
    pub fn new(id: &str, version: u32) -> Result<Self> {
        QualifiedId::parse(id)?;
        Ok(DecisionProfile {
            id: id.into(),
            version,
            stages: Vec::new(),
            required_capabilities: BTreeSet::new(),
            arbitration_policy: ArbitrationPolicy::PriorityWithCommitment,
        })
    }

    pub fn add_stage(mut self, stage: StageSpec) -> Self {
        self.stages.push(stage);
        self
    }

    pub fn to_value(&self) -> Value {
        Value::map([
            ("id", self.id.as_str().into()),
            ("version", (self.version as i64).into()),
            ("stages", Value::List(self.stages.iter().map(StageSpec::to_value).collect())),
            ("required_capabilities", Value::List(self.required_capabilities.iter().map(|s| s.as_str().into()).collect())),
        ])
    }

    pub fn content_hash(&self) -> String {
        json::hash(&self.to_value())
    }

    /// Validates stage IDs, provider bindings, supported stages, capabilities (D-07), and acyclic dataflow (D-35).
    /// Returns stages in topological execution order.
    pub fn validate(&self, providers: &BTreeMap<String, ProviderDescriptor>, available_capabilities: &BTreeSet<String>) -> Result<Vec<String>> {
        for cap in &self.required_capabilities {
            if !available_capabilities.contains(cap) {
                return Err(NexusError::new(ErrorCode::MissingCapability, format!("profile {} requires missing capability {cap}", self.id)));
            }
        }
        let mut by_id: BTreeMap<&str, &StageSpec> = BTreeMap::new();
        for st in &self.stages {
            if by_id.insert(st.id.as_str(), st).is_some() {
                return Err(NexusError::new(ErrorCode::DuplicateConflict, format!("duplicate stage {}", st.id)));
            }
            let desc = providers.get(&st.provider_id).ok_or_else(|| {
                NexusError::new(ErrorCode::UnknownReference, format!("stage {} references unknown provider {}", st.id, st.provider_id))
            })?;
            if !desc.stages.contains(&st.stage_type) {
                return Err(bad(&format!(
                    "provider {} does not support stage {}",
                    st.provider_id,
                    st.stage_type.as_str()
                )));
            }
            for req_cap in &desc.required_capabilities {
                if !available_capabilities.contains(req_cap) {
                    return Err(NexusError::new(
                        ErrorCode::MissingCapability,
                        format!("provider {} requires missing capability {req_cap}", st.provider_id),
                    ));
                }
            }
        }
        for st in &self.stages {
            for inp in &st.inputs {
                if !by_id.contains_key(inp.as_str()) {
                    return Err(NexusError::new(ErrorCode::UnknownReference, format!("stage {} depends on unknown stage {inp}", st.id)));
                }
            }
            if let Some(fb) = &st.fallback_stage {
                if !by_id.contains_key(fb.as_str()) {
                    return Err(NexusError::new(ErrorCode::UnknownReference, format!("stage {} fallback {fb} does not exist", st.id)));
                }
            }
        }
        // Topological sort: rejects unbounded dependency cycles (D-35).
        let mut done: BTreeSet<String> = BTreeSet::new();
        let mut order: Vec<String> = Vec::new();
        while done.len() < self.stages.len() {
            let mut ready: Vec<&StageSpec> = self
                .stages
                .iter()
                .filter(|s| {
                    !done.contains(&s.id)
                        && s.inputs.iter().all(|i| done.contains(i) || s.max_feedback_iterations.is_some())
                })
                .collect();
            if ready.is_empty() {
                let stuck: Vec<&str> = self.stages.iter().filter(|s| !done.contains(&s.id)).map(|s| s.id.as_str()).collect();
                return Err(bad(&format!("unbounded stage dependency cycle among {}", stuck.join(", "))));
            }
            ready.sort_by(|a, b| a.id.cmp(&b.id));
            let next = ready[0].id.clone();
            done.insert(next.clone());
            order.push(next);
        }
        Ok(order)
    }

    /// Semantic diff between two profiles (spec 25).
    pub fn semantic_diff(&self, other: &DecisionProfile) -> Vec<String> {
        let mut diffs = Vec::new();
        if self.version != other.version {
            diffs.push(format!("version: {} -> {}", self.version, other.version));
        }
        let a: BTreeMap<&str, &StageSpec> = self.stages.iter().map(|s| (s.id.as_str(), s)).collect();
        let b: BTreeMap<&str, &StageSpec> = other.stages.iter().map(|s| (s.id.as_str(), s)).collect();
        for k in a.keys() {
            if !b.contains_key(k) {
                diffs.push(format!("removed stage {k}"));
            } else if a[k] != b[k] {
                diffs.push(format!("modified stage {k}"));
            }
        }
        for k in b.keys() {
            if !a.contains_key(k) {
                diffs.push(format!("added stage {k}"));
            }
        }
        diffs
    }
}
