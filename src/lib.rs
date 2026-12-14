//! ORACLE: engine-independent decision provider SDK, runtime, hypothetical models,
//! generic decision algorithms, and native C ABI.
//!
//! Depends only on `blackaxiom-nexus` — never links to EDICT, ANIMUS, OMEN, or any game engine (DEC-001).

pub mod abi;
#[cfg(feature = "algorithms")]
pub mod algorithms;
pub mod arbiter;
pub mod model;
pub mod profile;
pub mod protocol;
pub mod provider;
pub mod runtime;

pub use arbiter::{Arbiter, ArbitrationOutcome, ArbitrationPolicy, InterruptionPolicy, ProposalClaim};
pub use model::{Assumptions, CardGameModel, FactChange, HypotheticalModel, ModelCapabilities, ModelDescriptor, ProviderAction, ProviderModel};
pub use profile::{DecisionProfile, StageSpec};
pub use protocol::{
    decode_decision_envelope, decision_envelope, validate_decision_envelope, DecisionContext, DecisionResult,
    DecisionStage, Determinism, JobStatus, ProviderDescriptor, ProviderLifecycle, ResultKind, Score, WorkBudget,
    PROTOCOL_SCHEMA_VERSION,
};
pub use provider::{DecisionProvider, ExternalEndpointProvider, HostCallbackProvider, RecordedProvider};
pub use runtime::{ConfirmedOutcome, DecisionLease, DecisionRuntime, DecisionTrace, JobTrigger, RuntimeInspector, ScheduledJob};
