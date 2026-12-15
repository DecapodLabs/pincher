//! Pincher is the Rust-first intrinsically governed agent runtime powered by
//! Decapod.
//!
//! Amnion owns the soft terminal/desktop UI/UX. Decapod owns authoritative
//! repository custody, governed context, approvals, validation, proof, and
//! promotion state — compiled directly into Pincher via `decapod_kernel` with
//! an optional process CLI/RPC adapter.

pub mod adapter_envelopes;
pub mod decapod;
pub mod governed_run;
pub mod host_contract;
pub mod kernel_adapter;
pub mod provider;
pub mod runtime;
pub mod server;
pub mod tools;

pub use adapter_envelopes::{
    ADAPTER_ENVELOPE_SCHEMA_VERSION, EffectiveGrantEnvelope, EnvelopeAuditRecord,
    EnvelopeCompatibilityMatrix, GovernPlanEnvelope, GovernPlanStatusEnvelope,
    MIN_SUPPORTED_ENVELOPE_VERSION, PINNED_DECAPOD_ENVELOPE_VERSION, PortMethodMapping,
    TodoGetCliEnvelope, TodoItemEnvelope, ValidateCliEnvelope, ValidateReportEnvelope,
    VersionedEnvelopeFixture, VersionedEnvelopeSuite, hydrate_inquisition_context_capsule,
    is_unsupported_rpc_error, parse_json_document, parse_rpc_envelope,
    translate_approval_envelopes, translate_context_envelope,
    translate_cross_repo_precondition_envelope, translate_custody_envelopes,
    translate_handoff_emission_envelope, translate_inquisition_handoff_envelope,
    translate_inquisition_impact_envelope, translate_interlock_envelope,
    translate_native_assurance_result, translate_native_effective_grant, translate_proof_readback,
    translate_sdlc_observations_envelope, translate_unsupported_or_error,
    translate_validate_envelope,
};

pub use governed_run::{
    AdvisoryEvidence, ApprovalEvidence, ApprovalInterlockRef, ApprovalStatus, BlockedReason,
    BudgetCapAction, BudgetCapEscalation, CancellationRaceOutcome, CancellationRecord,
    CancellationStage, CancellationToken, ContextEvidence, ContextEvidenceRef, ContractError,
    ContractIdentity, CorrelationId, CrossRepoPrecondition, CrossRepoPreconditionEvaluation,
    CrossRepoPreconditionOutcome, CustodyBinding, CustodyEvidence, CustodyFailure, CustodyField,
    CustodyReceiptRef, DecapodControlPlane, DecapodPortError, EffectReconciler, ErrorDisposition,
    EscalationDisposition, EscalationOutcome, EventCustody, EventId, EventKind, EventSink,
    EventSinkError, ExactMeterInt, ExactMicroCost, FailClosedReconciler, FailureCode,
    FailureRecord, GOVERNED_RUN_CONTRACT_ID, GOVERNED_RUN_CONTRACT_VERSION,
    GovernedInferenceRequest, GovernedRunEngine, HandoffEmissionReceipt, IdempotencyDisposition,
    IdempotencyKey, IdempotencyLedger, IdempotentRunResult, InMemoryEventSink, IntentId,
    InterlockDecision, InvalidRequestReason, MAX_BOUNDED_RETRY_ATTEMPTS,
    MAX_IDEMPOTENCY_LEDGER_ENTRIES, MeterCompleteness, MeteredValue, PoisonPolicy, PoisonRecord,
    ProofEvidence, ProofEvidenceRef, ProofFailure, ProviderError, ProviderProposal,
    ProviderProposalRef, ProviderTurn, RESOURCE_METER_RECEIPT_SCHEMA_VERSION, ReconciliationStatus,
    Remediation, RepositoryRef, ResourceBudgetCap, ResourceMeterAccumulator, ResourceMeterReceipt,
    ResumeRequest, RetryAttemptRecord, RetryPolicy, RunError, RunEvent, RunFailure, RunId,
    RunOutcome, RunRequest, RunSnapshot, RunState, SessionRef, StateTransition, TaskRef,
    UnsupportedDecapodControlPlane, ValidationEvidence, ValidationEvidenceRef, ValidationFailure,
    WorkClass, WorkClassRetryBudget, WorkUnitRef, WorkspaceRef, evaluate_cross_repo_preconditions,
};

pub use host_contract::{
    AdmittedBoundaryVerification, AuthorityStatus, AutonomousOutcomeState,
    COMPARISON_CONTEXT_SCHEMA_VERSION, CommandCheckResult, ComparisonCitation, ComparisonContext,
    ComparisonCoverage, ComparisonRole, ComparisonSubjectRef, ComparisonTurnRecord,
    ComparisonVerdictCompleteness, ContextRenewalSnapshot, ConversationMessage, DecisionOption,
    DecisionReceipt, DeniedActionRecord, EgressScope, ExternalAgentHandoff,
    HANDOFF_ENVELOPE_V2_SCHEMA_VERSION, HOST_CONTRACT_SCHEMA_VERSION, HandoffEnvelope,
    HandoffEnvelopeV2, HandoffVerificationError, HostContractFixture, HostEvent, HostFreshness,
    HostRunState, HostSourceType, INIT_REPO_RECEIPT_SCHEMA_VERSION,
    INQUISITION_CAPSULE_SCHEMA_VERSION, InboxCategory, InboxItem, InboxResponse,
    IndependentAssessment, InitRepoReceipt, InquisitionContextCapsule, InquisitionHandoffSummary,
    InquisitionImpactSummary, InquisitionSurfaceStatus, IntentBoundarySpec,
    MAX_COMPARISON_ORIENTATION_CHARS, MAX_COMPARISON_SOURCE_REFS_SUMMARY,
    MAX_HANDOFF_ENVELOPE_BYTES, MAX_INQUISITION_OBSERVATIONS, MAX_INQUISITION_ORIENTATION_CHARS,
    MODEL_CATALOG_SCHEMA_VERSION, ModelAvailability, ModelCatalogSnapshot, ModelDescriptor,
    ObservationCoverageStatus, ObservationPublicationDisposition, ObservationPublicationReceipt,
    ObservationPublicationTransition, PendingDecision, ProgressDeltaKind, ProgressObservation,
    ProgressObservationKind, ProofApplicability, ProofRecord, ProviderErrorDetail,
    ProviderErrorKind, ReasoningMode, RejectedHypothesisRecord, RepoBackendClassification,
    RepoDirectoryState, RequestMode, RunDetail, RunEventStore, RunInferenceBinding, RunSummary,
    SELECTION_CONTEXT_SCHEMA_VERSION, STALE_ORIENTATION_TAG, SdlcFreshnessExpectation,
    SdlcFreshnessStatus, SdlcFreshnessVerdict, SdlcObservationEntry, SdlcRevisionAnchor,
    SelectionContext, ValidationRecord, canonical_v1_fixtures, event_types, qualify_progress_delta,
    reconcile_context_renewal, reconcile_context_renewal_with_sdlc,
    reconcile_observation_publication_receipt, redact_secrets, tag_stale_sdlc_observations,
    verify_sdlc_freshness,
};

pub use kernel_adapter::{
    ALLOWED_SUBPROCESS_ENV_VARS, ActionAdmissionOutcome, AuthorityReconciliation,
    BoundedContextBundle, CheckpointValidationOutcome, CloudDecisionEvidence,
    CloudDecisionVerifier, CloudVerificationOutcome, DecisionExecutionOutcome,
    EffectiveBackendCheck, GovernanceKernel, GovernanceTransport, MediatedWriteOutcome,
    NativeDecapodAdapter, PolicyConsumeCarrier, PolicyConsumeOutcome, ProcessDecapodAdapter,
    PromptAdmission, ProposedAction, RecoveryOutcome, TaskHandle, TodoBindingError, WorktreeHandle,
    build_governance_kernel, build_policy_consume_args, classify_autonomous_outcome,
    classify_repo_config_toml, git_exact_tag, init_local_repository, inspect_repo_directory_state,
    is_external_permission_blocker, is_irreducible_human_blocker, path_within_scope,
    reject_operator_impersonation, validate_and_canonicalize_path_scope, validate_decapod_todo_id,
    verify_cloud_decision_strict, verify_effective_backend_parity,
    verify_validation_outcome_freshness,
};

pub use provider::{
    ChatMessage, CompletionOptions, ModelCompletion, ModelProvider, ModelToolCall,
    OpenAiCompatibleProvider, ProviderCallError, ProviderConfig, ProviderFamily, ProviderStatus,
    ProviderTokenUsage, ProviderUpdateRequest, ScriptedProvider, ScriptedTurn, SecretString,
    ToolDefinition, apply_reasoning_to_payload, classify_http_error, derive_egress_scope,
    is_loopback_url, provider_family,
};

pub use tools::{
    CidrRange, CommandExecOutput, DataGovernancePolicy, DataGovernancePolicyError,
    DataGuardFinding, EgressPolicyMode, EgressTarget, PiiPolicyMode, SensitiveScanResult,
    SensitivityClass, TOOL_GUARD_AUDIT_SCHEMA_VERSION, ToolExecutionGuard, ToolGuardAuditReceipt,
    ToolGuardDecision, ToolGuardKind, ToolInputGuardOutcome, ToolOutputGuardOutcome,
    execute_guarded_read_file, execute_guarded_run_command, host_matches_allowlist,
    passes_luhn_check, scan_and_redact_sensitive_data,
};

pub use runtime::{
    ApplyDecisionOptions, ApplyHandoffOptions, PincherRuntime, RuntimeActionError,
    RuntimeActionErrorKind, StartIntentOptions, build_cloud_portal_consent_url,
    detect_natural_language_init_repo, detect_recoverable_blocker, extract_irreducible_gate,
};

pub use decapod::{
    Decapod, DecapodError,
    broker::{Event, EventEmitter, EventSource, EventType},
    capabilities::{Capabilities, CapabilitiesManager, SchemaInfo},
    cli::{Advisory, Attestation, ContextCapsule, DecapodCli, Interlock, Receipt},
    commitment::{
        CommitmentEntry, ProofSurface, ProofVerification, StateCommitment, StateCommitmentManager,
    },
    control_plane::{
        AdapterProvenance, ControlPlaneProbeReport, DecapodTransport, KernelBoundaryScope,
        KernelOperationSpec, ProviderEvidenceKind, TaskCreationOutcome, WorkspaceEnsureOutcome,
        default_host_contract, default_required_ops, governed_run_operation_sequence,
    },
    coordination::{
        Agent, AgentMessage, AgentStatus, AgentType, CoordinationManager, CoordinationPlan,
        Dependency, DependencyType, MessageType, SubAgentPlan,
    },
    docs::{DocsManager, IngestResult},
    governance::{
        AdvisoryPriority, ApprovalRequirement, GovernanceDecision, GovernanceEngine,
        GovernanceResponse,
    },
    native::NativeDecapodControlPlane,
    process::ProcessDecapodControlPlane,
    rpc::{RpcClient, RpcResponse},
    session::{Session, SessionConfig, get_session_password},
    todo::{Task, TaskStatus, TodoManager},
    validate::{ValidationDetail, ValidationError, ValidationResult, Validator},
    workspace::{Workspace, WorkspaceManager, WorkspaceStatus, WorkspaceStatusResponse},
    workunit::{Approval, Patch, Proof, WorkUnit, WorkUnitManager, WorkUnitState, WorkUnitStatus},
};

pub use anyhow::Result;
