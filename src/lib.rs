//! Pincher is the Rust-first intrinsically governed agent runtime powered by
//! Decapod.
//!
//! Amnion owns the soft terminal/desktop UI/UX. Decapod owns authoritative
//! repository custody, governed context, approvals, validation, proof, and
//! promotion state — compiled directly into Pincher via `decapod_kernel` with
//! an optional process CLI/RPC adapter.

pub mod decapod;
pub mod governed_run;
pub mod host_contract;
pub mod kernel_adapter;
pub mod provider;
pub mod runtime;
pub mod server;
pub mod tools;

pub use governed_run::{
    AdvisoryEvidence, ApprovalEvidence, ApprovalInterlockRef, ApprovalStatus, BlockedReason,
    ContextEvidence, ContextEvidenceRef, ContractError, ContractIdentity, CorrelationId,
    CustodyBinding, CustodyEvidence, CustodyFailure, CustodyField, CustodyReceiptRef,
    DecapodControlPlane, DecapodPortError, EventCustody, EventId, EventKind, EventSink,
    EventSinkError, FailureCode, GOVERNED_RUN_CONTRACT_ID, GOVERNED_RUN_CONTRACT_VERSION,
    GovernedInferenceRequest, GovernedRunEngine, IdempotencyKey, InMemoryEventSink, IntentId,
    InterlockDecision, InvalidRequestReason, ProofEvidence, ProofEvidenceRef, ProofFailure,
    ProviderError, ProviderProposal, ProviderProposalRef, ProviderTurn, Remediation, RepositoryRef,
    RunError, RunEvent, RunFailure, RunId, RunOutcome, RunRequest, RunSnapshot, RunState,
    SessionRef, StateTransition, TaskRef, UnsupportedDecapodControlPlane, ValidationEvidence,
    ValidationEvidenceRef, ValidationFailure, WorkUnitRef, WorkspaceRef,
};

pub use host_contract::{
    CommandCheckResult, ConversationMessage, DecisionOption, DecisionReceipt, DeniedActionRecord,
    HOST_CONTRACT_SCHEMA_VERSION, HostContractFixture, HostEvent, HostFreshness, HostRunState,
    HostSourceType, PendingDecision, ProofRecord, RunDetail, RunEventStore, RunSummary,
    ValidationRecord, canonical_v1_fixtures, event_types, redact_secrets,
};

pub use kernel_adapter::{
    ActionAdmissionOutcome, AuthorityReconciliation, BoundedContextBundle,
    CheckpointValidationOutcome, GovernanceKernel, GovernanceTransport, NativeDecapodAdapter,
    ProcessDecapodAdapter, PromptAdmission, ProposedAction, TaskHandle, WorktreeHandle,
    build_governance_kernel,
};

pub use provider::{
    ChatMessage, ModelCompletion, ModelProvider, ModelToolCall, OpenAiCompatibleProvider,
    ProviderConfig, ProviderStatus, ProviderUpdateRequest, ScriptedProvider, ScriptedTurn,
    SecretString, ToolDefinition,
};

pub use runtime::{PincherRuntime, StartIntentOptions};

pub use decapod::{
    AdapterProvenance, ControlPlaneProbeReport, Decapod, DecapodError, DecapodTransport,
    NativeDecapodControlPlane, ProcessDecapodControlPlane, ProviderEvidenceKind,
    TaskCreationOutcome, WorkspaceEnsureOutcome,
    broker::{Event, EventEmitter, EventSource, EventType},
    capabilities::{Capabilities, CapabilitiesManager, SchemaInfo},
    cli::{Advisory, Attestation, ContextCapsule, DecapodCli, Interlock, Receipt},
    commitment::{
        CommitmentEntry, ProofSurface, ProofVerification, StateCommitment, StateCommitmentManager,
    },
    control_plane::{default_host_contract, default_required_ops},
    coordination::{
        Agent, AgentMessage, AgentStatus, AgentType, CoordinationManager, CoordinationPlan,
        Dependency, DependencyType, MessageType, SubAgentPlan,
    },
    docs::{DocsManager, IngestResult},
    governance::{
        AdvisoryPriority, ApprovalRequirement, GovernanceDecision, GovernanceEngine,
        GovernanceResponse,
    },
    rpc::{RpcClient, RpcResponse},
    session::{Session, SessionConfig, get_session_password},
    todo::{Task, TaskStatus, TodoManager},
    validate::{ValidationDetail, ValidationError, ValidationResult, Validator},
    workspace::{Workspace, WorkspaceManager, WorkspaceStatus, WorkspaceStatusResponse},
    workunit::{Approval, Patch, Proof, WorkUnit, WorkUnitManager, WorkUnitState, WorkUnitStatus},
};

pub use anyhow::Result;
