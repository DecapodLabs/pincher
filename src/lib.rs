//! Pincher is the Rust-first intrinsically governed agent runtime powered by
//! Decapod.
//!
//! Amnion owns the soft terminal/desktop UI/UX. Decapod owns authoritative
//! repository custody, governed context, approvals, validation, proof, and
//! promotion state — compiled directly into Pincher via `decapod_kernel` with
//! an optional process CLI/RPC adapter.

pub mod adapter_envelopes;
pub mod decapod;
pub mod delivery_remediation;
pub mod formal_benchmark;
pub mod governed_run;
pub mod host_contract;
pub mod kernel_adapter;
pub mod maintenance_fleet;
pub mod orchestration;
pub mod plugin_admission;
pub mod provider;
pub mod runtime;
pub mod server;
pub mod session_observation;
pub mod tools;

pub use adapter_envelopes::{
    ADAPTER_ENVELOPE_SCHEMA_VERSION, EffectiveGrantEnvelope, EnvelopeAuditRecord,
    EnvelopeCompatibilityMatrix, GovernPlanEnvelope, GovernPlanStatusEnvelope,
    MIN_SUPPORTED_ENVELOPE_VERSION, PINNED_DECAPOD_ENVELOPE_VERSION, PortMethodMapping,
    TodoGetCliEnvelope, TodoItemEnvelope, ValidateCliEnvelope, ValidateReportEnvelope,
    VersionedEnvelopeFixture, VersionedEnvelopeSuite, hydrate_inquisition_context_capsule,
    is_unsupported_rpc_error, parse_json_document, parse_rpc_envelope,
    translate_admitted_extension_rpc_envelope, translate_approval_envelopes,
    translate_context_envelope, translate_cross_repo_precondition_envelope,
    translate_custody_envelopes, translate_extension_rpc_envelope, translate_formal_proof_envelope,
    translate_handoff_emission_envelope, translate_inquisition_handoff_envelope,
    translate_inquisition_impact_envelope, translate_inquisition_root_cause_envelope,
    translate_inquisition_simulate_envelope, translate_interlock_envelope,
    translate_native_assurance_result, translate_native_effective_grant, translate_proof_readback,
    translate_sdlc_observations_envelope, translate_unsupported_or_error,
    translate_validate_envelope,
};

pub use delivery_remediation::{
    ConfinedFeatureFlagKillSwitchExecutor, ConfinedRollbackExecutor,
    ConfinedSecretRotationTriggerExecutor, CounterexampleReproduction,
    DEFAULT_DELIVERY_VALIDATION_MAX_AGE_SECS, DELIVERY_ACTION_RECEIPT_SCHEMA_VERSION,
    DELIVERY_POLICY_SCHEMA_VERSION, DeliveryActionClass, DeliveryActionCoordinator,
    DeliveryActionError, DeliveryActionExecutor, DeliveryActionOutcome, DeliveryActionReceipt,
    DeliveryActionRequest, DeliveryApprovalReceipt, DeliveryExecutionMode, DeliveryPolicy,
    DeliveryReadbackObservation, DeliveryValidationProof, INSTITUTIONAL_LESSON_SCHEMA_VERSION,
    IncidentSeverity, InquisitionRootCauseReport, InstitutionalLessonProposal,
    REMEDIATION_RUN_SCHEMA_VERSION, RegressionTaskProposal, RemediationOutcomeStatus,
    RemediationPostmortemReceipt, RemediationReproducer, RemediationRunProfile,
    RemediationRunRequest, ReproductionStatus, RollbackMitigationPlan, RollbackMitigationStep,
    RootCauseAttributionKind, RuntimeSignalRef,
};

pub use formal_benchmark::{
    BenchmarkTaskSpec, CEGIS_LOOP_SCHEMA_VERSION, CegisCandidateRevision, CegisIterationRecord,
    CegisLoopPolicy, CegisLoopReceipt, CegisLoopRunner, CegisRepairProposal,
    ComparativeBenchmarkReport, ComparativeBenchmarkRunner, ComparativeHarnessBackend,
    CounterexampleTraceStep, ExactRatio, FORMAL_PROOF_SCHEMA_VERSION, FormalCounterexample,
    FormalProofArtifact, FormalProverKind, FormalVerificationOracle, FormalVerificationOutcome,
    HarnessCohortScorecard, HarnessIdentity, HarnessTaskEvaluation, HarnessTaskExecution,
    HarnessTaskOutcome, MULTI_HARNESS_BENCHMARK_SCHEMA_VERSION, ProofScopeKind,
    SynthesisRepairStrategy, VERIFY_LANE_CLASS_FORMAL_PROOF, classify_harness_task_execution,
};

pub use maintenance_fleet::{
    CircuitBreakerState, MAINTENANCE_PROGRAM_SCHEMA_VERSION, MAINTENANCE_RUNNER_SCHEMA_VERSION,
    MAX_MAINTENANCE_CONCURRENT_WORKTREES, MaintenanceAttemptResult, MaintenanceCandidateItem,
    MaintenanceCausalLineage, MaintenanceContractError, MaintenanceFleetRunReceipt,
    MaintenanceFleetRunner, MaintenanceItemExecutor, MaintenanceItemOutcome, MaintenanceItemStatus,
    MaintenanceLoopClass, MaintenanceProgramContract, MaintenanceTriggerPredicate,
    PreMergeSimulationReport, SIMULATION_REPORT_SCHEMA_VERSION,
};

pub use orchestration::{
    ActiveWorkstreamRef, AgentRoutingConfig, AuthorizedRepoEntry, AvailableHarness,
    BudgetSteeringAction, CANONICAL_HARNESS_IDS, CONCISE_LIFECYCLE_SCHEMA_V1, CanonicalHarness,
    ConciseLifecycleResponse, ConciseLifecycleState, ESTATE_ROUTING_SCHEMA_V1,
    EstateAdmissionRecheck, EstateDispatchIdempotencyCache, EstateDispatchRecord,
    EstateRoutingDecision, EstateRoutingDisposition, EstateRoutingRequest, HarnessRoute,
    IntentScopeKind, MAX_ESTATE_IDEMPOTENCY_ENTRIES, ORCHESTRATION_ENVELOPE_SCHEMA_V1,
    OrchestrationEnvelope, OrchestratorPolicy, PromptSource, QuotaPressure, RecentIntentRef,
    ResolvedRoute, RouteFailoverAttempt, RouteSource, RoutingConfigError, THREAD_ZERO_ID,
    UsageBudgetPosture, canonical_available_harnesses, derive_stable_correlation_id,
    derive_stable_idempotency_key, is_canonical_harness, load_repo_agent_routing,
    parse_agent_routing_toml, recheck_estate_admission, resolve_estate_routing,
    resolve_route_with_failover,
};

pub use governed_run::{
    AccountSwitchRecord, AdvisoryEvidence, ApprovalEvidence, ApprovalInterlockRef, ApprovalStatus,
    BillingBasis, BlockedReason, BudgetCapAction, BudgetCapEscalation, CancellationRaceOutcome,
    CancellationRecord, CancellationStage, CancellationToken, ContextEvidence, ContextEvidenceRef,
    ContractError, ContractIdentity, CorrelationId, CrossRepoPrecondition,
    CrossRepoPreconditionEvaluation, CrossRepoPreconditionOutcome, CustodyBinding, CustodyEvidence,
    CustodyFailure, CustodyField, CustodyReceiptRef, DecapodControlPlane, DecapodPortError,
    EffectReconciler, ErrorDisposition, EscalationDisposition, EscalationOutcome, EventCustody,
    EventId, EventKind, EventSink, EventSinkError, ExactMeterInt, ExactMicroCost,
    FailClosedReconciler, FailureCode, FailureRecord, GOVERNED_RUN_CONTRACT_ID,
    GOVERNED_RUN_CONTRACT_VERSION, GovernedInferenceRequest, GovernedRunEngine,
    HandoffEmissionReceipt, IdempotencyDisposition, IdempotencyKey, IdempotencyLedger,
    IdempotentRunResult, IllustrativeRateReference, InMemoryEventSink, IntentId, InterlockDecision,
    InvalidRequestReason, MAX_BOUNDED_RETRY_ATTEMPTS, MAX_IDEMPOTENCY_LEDGER_ENTRIES,
    MeterCompleteness, MeteredValue, PoisonPolicy, PoisonRecord, ProofEvidence, ProofEvidenceRef,
    ProofFailure, ProviderError, ProviderProposal, ProviderProposalRef, ProviderTurn,
    RESOURCE_METER_RECEIPT_SCHEMA_VERSION, ReconciliationStatus, Remediation, RepositoryRef,
    ResourceAccountAttribution, ResourceBudgetCap, ResourceMeterAccumulator, ResourceMeterReceipt,
    ResumeRequest, RetryAttemptRecord, RetryPolicy, RunError, RunEvent, RunFailure, RunId,
    RunOutcome, RunRequest, RunSnapshot, RunState, SessionRef, StateTransition, TaskRef,
    UnsupportedDecapodControlPlane, ValidationEvidence, ValidationEvidenceRef, ValidationFailure,
    WorkClass, WorkClassRetryBudget, WorkUnitRef, WorkspaceRef, evaluate_cross_repo_preconditions,
};

pub use session_observation::{
    BackpressureAccounting, BoundedObservationLimits, ConsentDenial,
    DECAPOD_OBSERVATION_INGEST_SCHEMA_VERSION, DEFAULT_MAX_DEDUP_KEYS,
    DEFAULT_MAX_DIAGNOSTICS_ENTRIES, DEFAULT_MAX_EVENTS_PER_SESSION,
    DEFAULT_MAX_OBSERVATION_EVENTS, DEFAULT_MAX_OBSERVATION_SESSIONS,
    DecapodObservationIngestEnvelope, GovernanceLinkage, HarnessLaunchOrigin, IngestionDisposition,
    MAX_OBSERVATION_DIAGNOSTIC_CHARS, MAX_OBSERVATION_EVENT_BYTES,
    MAX_OBSERVATION_INGEST_ENVELOPE_BYTES, MAX_OTLP_PAYLOAD_BYTES,
    OBSERVATION_CONSENT_SCHEMA_VERSION, OBSERVATION_CONSENT_WITHDRAWAL_SCHEMA_VERSION,
    OTEL_GENAI_ADAPTER_SCHEMA_VERSION, OTEL_GENAI_SEMCONV_VERSION, ObservationConsentGrant,
    ObservationConsentScope, ObservationConsentState, ObservationConsentWithdrawalReceipt,
    ObservationDiagnostic, ObservationScope, ObservedHarnessIdentity, ObservedTokenUsage,
    OtelAdapterError, OtelExportDestinationPolicy, OtlpAnyValue, OtlpExportReceipt,
    OtlpImportReceipt, OtlpInstrumentationScope, OtlpKeyValue, OtlpResource, OtlpResourceSpans,
    OtlpScopeSpans, OtlpSpan, OtlpSpanStatus, OtlpTraceExportPayload,
    SESSION_OBSERVATION_PROJECTION_SCHEMA_VERSION, SESSION_OBSERVATION_SCHEMA_VERSION, SequenceGap,
    SessionObservationEvent, SessionObservationEventKind, SessionObservationProjection,
    SessionObservationReconciler, SessionObservationSummary, SessionRollup, ToolResultClass,
    default_observation_data_policy, is_forbidden_sensitive_attribute, sanitize_observation_text,
};

pub use host_contract::{
    AdmittedBoundaryVerification, AuthorityStatus, AutonomousOutcomeState,
    COMPARISON_CONTEXT_SCHEMA_VERSION, CheckApplicabilityStatus, CheckApplicabilityVerdict,
    CheckEvidenceRecord, CommandCheckResult, ComparisonCitation, ComparisonContext,
    ComparisonCoverage, ComparisonRole, ComparisonSubjectRef, ComparisonTurnRecord,
    ComparisonVerdictCompleteness, CompositionDraft, CompositionSessionState,
    CompositionTargetBinding, ContextRenewalSnapshot, ContinuationDisposition, ConversationMessage,
    DISPATCH_RECEIPT_SCHEMA_VERSION, DISPATCH_TARGET_SCHEMA_VERSION, DecisionOption,
    DecisionReceipt, DeniedActionRecord, DispatchReceipt, DispatchTargetIdentity,
    DispatchTargetState, EgressScope, EvidenceContinuationDecision, EvidenceContinuationInput,
    ExternalAgentHandoff, HANDOFF_ENVELOPE_V2_SCHEMA_VERSION, HOST_CONTRACT_SCHEMA_VERSION,
    HandoffEnvelope, HandoffEnvelopeV2, HandoffVerificationError, HostContractFixture, HostEvent,
    HostFreshness, HostRunState, HostSourceType, INIT_REPO_RECEIPT_SCHEMA_VERSION,
    INQUISITION_CAPSULE_SCHEMA_VERSION, InboxCategory, InboxItem, InboxResponse,
    IndependentAssessment, InitRepoReceipt, InquisitionContextCapsule, InquisitionHandoffSummary,
    InquisitionImpactSummary, InquisitionSurfaceStatus, IntentBoundarySpec,
    MAX_COMPARISON_ORIENTATION_CHARS, MAX_COMPARISON_SOURCE_REFS_SUMMARY,
    MAX_HANDOFF_ENVELOPE_BYTES, MAX_INQUISITION_OBSERVATIONS, MAX_INQUISITION_ORIENTATION_CHARS,
    MAX_TOOL_LEDGER_RECEIPTS, MODEL_CATALOG_SCHEMA_VERSION, ModelAvailability,
    ModelCatalogSnapshot, ModelDescriptor, ObservationCoverageStatus,
    ObservationPublicationDisposition, ObservationPublicationReceipt,
    ObservationPublicationTransition, PendingDecision, ProgressDeltaKind, ProgressObservation,
    ProgressObservationKind, ProofApplicability, ProofRecord, ProviderErrorDetail,
    ProviderErrorKind, ReasoningMode, RejectedHypothesisRecord, RejectedToolDelivery,
    RepoBackendClassification, RepoDirectoryState, RequestMode, RunDetail, RunEventStore,
    RunInferenceBinding, RunSummary, SELECTION_CONTEXT_SCHEMA_VERSION, STALE_ORIENTATION_TAG,
    SdlcFreshnessExpectation, SdlcFreshnessStatus, SdlcFreshnessVerdict, SdlcObservationEntry,
    SdlcRevisionAnchor, SelectionContext, TOOL_EFFECT_RECEIPT_SCHEMA_VERSION,
    TargetBindingMismatch, ToolActionIdentity, ToolActualEffectState, ToolDeliveryEvent,
    ToolEffectReceipt, ToolExecutionLedger, ToolExecutionLedgerSnapshot, ToolOutcomeStatus,
    ToolPermissionState, ToolRetryDecision, ToolWorkScope, ValidationRecord, WorkingStateSnapshot,
    canonical_v1_fixtures, compute_working_state_snapshot, evaluate_check_applicability,
    evaluate_evidence_continuation, event_types, normalize_tool_scope_path, qualify_progress_delta,
    reconcile_context_renewal, reconcile_context_renewal_with_sdlc,
    reconcile_observation_publication_receipt, reconstruct_tool_ledger_from_events, redact_secrets,
    tag_stale_sdlc_observations, tool_scope_paths_overlap, verify_sdlc_freshness,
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

pub use plugin_admission::{
    AUTHORIZED_PLUGIN_INSTALL_SCHEMA_VERSION, AuthorizedPluginStore, DEFAULT_PLUGIN_HOST_API,
    InstalledPluginRecord, MARKETPLACE_ACCOUNT_GRANT_DOMAIN, MARKETPLACE_LISTED_RELEASE_DOMAIN,
    MAX_AUTHORIZED_PLUGIN_ARTIFACT_BYTES, MarketplaceAdmissionAuthority,
    MarketplaceAdmissionPolicy, MarketplaceAdmissionProof, MarketplaceAdmissionRequest,
    MarketplaceOperation, MarketplacePlatformPins, ORDINARY_COMMAND_EXECUTION_ORIGIN,
    PLUGIN_ADMISSION_DECISION_SCHEMA_VERSION, PLUGIN_ADMISSION_PROVENANCE_SCHEMA_VERSION,
    PluginAdmissionOutcome, PluginAdmissionProvenance, PluginSelection, ResolvedInstalledArtifact,
    WASM_COMPONENT_TARGET_TRIPLE, current_native_target_triple, decode_hex, encode_hex_lower,
    is_valid_sha256_hex_lower, sha256_hex_lower, verify_compiled_artifact_format,
    verify_decapod_sdk_manifest_admission, verify_decapod_sdk_manifest_admission_pinned,
    verify_ordinary_command_non_plugin_identity, verify_verified_plugin_receipt,
};

pub use tools::{
    AdmittedPluginInvocation, CidrRange, CommandExecOutput, DataGovernancePolicy,
    DataGovernancePolicyError, DataGuardFinding, DiscoveredToolDescriptor,
    EXTENSION_EXECUTION_RECEIPT_SCHEMA_VERSION, EXTENSION_MANIFEST_SCHEMA_VERSION,
    EgressPolicyMode, EgressTarget, ExtensionCapability, ExtensionCarrier, ExtensionExecutionMode,
    ExtensionExecutionReceipt, ExtensionManifest, ExtensionObservationCoverage,
    ExtensionResourceLimits, ExtensionRpcError, ExtensionRpcRequest, ExtensionRpcResponse,
    ExtensionSidecarError, LiveToolGrantStatus, LocalExtensionSidecarRunner,
    MAX_CONCURRENT_TOOL_CALLS, MAX_EXTENSION_MEMORY_BYTES, MAX_EXTENSION_OUTPUT_BYTES,
    MAX_EXTENSION_WALL_CLOCK_MS, MAX_EXTENSION_WASM_FUEL, PLUGIN_RPC_SCHEMA_VERSION, PiiPolicyMode,
    REQUIRED_GOVERNANCE_TOOLS, SECRET_REF_SCHEMA_VERSION, SecretRefLocator, SensitiveScanResult,
    SensitivityClass, THIRD_PARTY_AUTH_PATHS, TOOL_GUARD_AUDIT_SCHEMA_VERSION, ToolCategory,
    ToolDiscoveryPolicy, ToolDiscoveryResult, ToolExecutionGuard, ToolExecutionWave,
    ToolGuardAuditReceipt, ToolGuardDecision, ToolGuardKind, ToolInputGuardOutcome,
    ToolOutputGuardOutcome, WasmComponentHost, classify_tool_category, classify_tool_work_scope,
    discover_tools_for_context, execute_guarded_read_file, execute_guarded_run_command,
    host_matches_allowlist, is_forbidden_ssrf_or_imds_host, is_third_party_auth_path,
    partition_tool_call_waves, passes_luhn_check, scan_and_redact_sensitive_data,
    scrub_inherited_environment, verify_live_tool_grant,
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
