//! Autonomous governed multi-turn agent execution loop (`PincherRuntime`).
//!
//! Coordinates prompt admission, Decapod task creation/claim, isolated worktree
//! creation, bounded context resolution, streaming model inference, confined
//! tool execution, human decision pauses/resumes, cooperative cancellation,
//! validation & self-correction, and authoritative Decapod reconciliation.

use crate::governed_run::{
    BudgetCapAction, CrossRepoPrecondition, CrossRepoPreconditionOutcome, CustodyBinding,
    DecapodPortError, MeteredValue, PoisonPolicy, ReconciliationStatus, RepositoryRef,
    ResourceBudgetCap, ResourceMeterAccumulator, ResourceMeterReceipt, RetryPolicy, SessionRef,
    TaskRef, WorkClass, WorkUnitRef, WorkspaceRef, evaluate_cross_repo_preconditions,
};
use crate::host_contract::{
    AuthorityStatus, AutonomousOutcomeState, ComparisonContext, ComparisonTurnRecord,
    ComparisonVerdictCompleteness, ConversationMessage, DecisionOption, DecisionReceipt,
    DeniedActionRecord, EgressScope, HANDOFF_ENVELOPE_V2_SCHEMA_VERSION,
    HOST_CONTRACT_SCHEMA_VERSION, HandoffEnvelopeV2, HostEvent, HostFreshness, HostRunState,
    HostSourceType, InboxCategory, InboxItem, InboxResponse, IndependentAssessment,
    InitRepoReceipt, InquisitionContextCapsule, PendingDecision, ProgressDeltaKind,
    ProgressObservation, ProgressObservationKind, ProofApplicability, ProviderErrorKind,
    RejectedHypothesisRecord, RepoBackendClassification, RequestMode, RunDetail, RunEventStore,
    RunInferenceBinding, RunSummary, SdlcFreshnessExpectation, SdlcFreshnessStatus,
    SdlcObservationEntry, SdlcRevisionAnchor, SelectionContext, TOOL_EFFECT_RECEIPT_SCHEMA_VERSION,
    ToolActionIdentity, ToolActualEffectState, ToolEffectReceipt, ToolExecutionLedger,
    ToolExecutionLedgerSnapshot, ToolOutcomeStatus, ToolPermissionState, ToolRetryDecision,
    ToolWorkScope, event_types, reconcile_context_renewal_with_sdlc,
    reconstruct_tool_ledger_from_events, redact_secrets,
};
use crate::kernel_adapter::{
    ActionAdmissionOutcome, BoundedContextBundle, CheckpointValidationOutcome,
    CloudDecisionEvidence, GovernanceKernel, GovernanceTransport, ProposedAction, TodoBindingError,
    git_exact_tag, git_rev_parse_head, git_rev_parse_tree, init_local_repository,
    is_external_permission_blocker, list_modified_files, path_within_scope,
    validate_and_canonicalize_path_scope, validate_decapod_todo_id,
    verify_effective_backend_parity, verify_expected_base_matches,
    verify_validation_outcome_freshness,
};
use crate::orchestration::{
    ConciseLifecycleResponse, HarnessSelectionBinding, OrchestrationEnvelope, ResolvedRoute,
};
use crate::provider::{
    ChatMessage, CompletionOptions, DeltaCallback, ModelProvider, ModelToolCall, ProviderCallError,
};
use crate::tools::{
    DEFAULT_COMMAND_TIMEOUT_SECS, DiscoveredToolDescriptor, EditFileArgs, ListFilesArgs,
    LiveToolGrantStatus, ReadFileArgs, RequestHumanDecisionArgs, ReviewSpecArgs, RunCommandArgs,
    SearchFilesArgs, ToolDiscoveryPolicy, ToolExecutionGuard, ToolGuardAuditReceipt,
    ToolGuardDecision, ToolGuardKind, ToolInputGuardOutcome, ToolOutputGuardOutcome,
    ValidateAndCommitArgs, WriteFileArgs, classify_tool_category, classify_tool_work_scope,
    discover_tools_for_context, execute_list_files, execute_read_file, execute_run_command,
    execute_search_files, partition_tool_call_waves, runtime_tool_definitions,
    verify_live_tool_grant,
};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::broadcast;

/// Structured error category returned by decision, handoff, and pause
/// endpoints so the HTTP layer maps fail-closed rejections to exact status codes (#19).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeActionErrorKind {
    NotFound,
    BadRequest,
    Conflict,
    Forbidden,
    ServiceUnavailable,
}

/// Typed runtime action error preserving machine-readable error code and HTTP
/// status semantics across `anyhow::Error` downcasting (#19).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeActionError {
    pub kind: RuntimeActionErrorKind,
    pub code: String,
    pub message: String,
}

impl RuntimeActionError {
    pub fn not_found(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: RuntimeActionErrorKind::NotFound,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn bad_request(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: RuntimeActionErrorKind::BadRequest,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn conflict(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: RuntimeActionErrorKind::Conflict,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: RuntimeActionErrorKind::Forbidden,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn service_unavailable(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: RuntimeActionErrorKind::ServiceUnavailable,
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn from_todo_binding(err: &TodoBindingError) -> Self {
        match err {
            TodoBindingError::InvalidFormat(msg) => {
                Self::bad_request("INVALID_TODO_ID", msg.clone())
            }
            TodoBindingError::NotFound { reason, .. } => {
                Self::not_found("TODO_NOT_FOUND", reason.clone())
            }
            TodoBindingError::NotOpen { todo_id, status } => Self::conflict(
                "TODO_NOT_OPEN",
                format!(
                    "Decapod todo `{todo_id}` has status `{status}` and cannot be bound to a new governed run"
                ),
            ),
            TodoBindingError::AlreadyClaimed { todo_id, owner } => Self::conflict(
                "TODO_ALREADY_CLAIMED",
                format!("Decapod todo `{todo_id}` is already exclusively claimed by `{owner}`"),
            ),
            TodoBindingError::BackendMismatch { code, reason } => {
                Self::conflict(code.clone(), reason.clone())
            }
            TodoBindingError::BackendUnavailable {
                reason,
                operation_id: Some(op),
            } => Self::service_unavailable(
                "TODO_BACKEND_UNAVAILABLE",
                format!("{reason} [operation_id={op}]"),
            ),
            TodoBindingError::BackendUnavailable {
                reason,
                operation_id: None,
            } => Self::service_unavailable("TODO_BACKEND_UNAVAILABLE", reason.clone()),
        }
    }
}

fn map_todo_binding_err(err: anyhow::Error) -> anyhow::Error {
    if let Some(binding_err) = err.downcast_ref::<TodoBindingError>() {
        return RuntimeActionError::from_todo_binding(binding_err).into();
    }
    err
}

impl std::fmt::Display for RuntimeActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RuntimeActionError {}

/// Optional Amnion-aligned idempotency, revision binding, and Cloud evidence
/// metadata accepted by `POST /v1/runs/{run_id}/decisions` (#19).
#[derive(Debug, Clone, Default)]
pub struct ApplyDecisionOptions {
    pub request_id: Option<String>,
    pub subject_rev: Option<String>,
    pub session_id: Option<String>,
    pub work_unit_id: Option<String>,
    pub intent_id: Option<String>,
    pub external_decision_id: Option<String>,
    pub evidence: Option<CloudDecisionEvidence>,
    /// Independently authenticated policy transition receipt carrier (Ed25519 v1 or WebAuthn v2
    /// JSON envelope, or regular file path) consumed via `decapod govern policy consume --receipt` (#2294).
    pub policy_receipt_envelope: Option<String>,
}

/// Optional Amnion-aligned metadata accepted by `POST /v1/runs/{run_id}/handoff` (#19).
#[derive(Debug, Clone, Default)]
pub struct ApplyHandoffOptions {
    pub handoff_id: Option<String>,
    pub comment: Option<String>,
    pub actor: Option<String>,
    pub request_id: Option<String>,
    pub subject_rev: Option<String>,
    pub session_id: Option<String>,
    pub work_unit_id: Option<String>,
    pub intent_id: Option<String>,
}

/// Options for starting a governed run from conversational intent.
#[derive(Debug, Clone)]
pub struct StartIntentOptions {
    pub repo_path: PathBuf,
    pub intent: String,
    pub agent_id: Option<String>,
    pub auto_init_local: bool,
    pub max_turns: usize,
    pub run_project_tests: bool,
    pub request_mode: RequestMode,
    pub selection_context: Option<SelectionContext>,
    /// Optional immutable paired revision comparison context (`comparison.context.v1`, #30).
    pub comparison_context: Option<ComparisonContext>,
    pub plan_approved: bool,
    /// Optional per-run model override bound at run start (#15).
    pub model: Option<String>,
    /// Optional explicit non-secret account label bound at run start (#88).
    pub account: Option<String>,
    /// Optional per-run reasoning effort control bound at run start (#15).
    pub reasoning_effort: Option<String>,
    /// Optional required egress scope (e.g., `Some(EgressScope::LocalOnly)` refuses hosted providers) (#15).
    pub required_egress_scope: Option<EgressScope>,
    /// Optional immutable expected base commit SHA precondition (#31).
    pub expected_base: Option<String>,
    /// Optional bounded repository-relative path scope (#31).
    pub path_scope: Vec<String>,
    /// Explicit intent confirmation flag kept distinct from `plan_approved` and Decapod
    /// mutation authority (#31). Defaults to `true` for backwards-compatible callers.
    pub intent_confirmed: bool,
    /// Optional existing Decapod todo ID to verify and bind instead of creating a
    /// duplicate task (#37).
    pub todo_id: Option<String>,
    /// Optional upstream cross-repo input preconditions verified via Decapod BEFORE
    /// execution while keeping repository custody strictly single-repository (#40).
    pub cross_repo_preconditions: Vec<CrossRepoPrecondition>,
    /// Optional exact-integer local resource budget cap for this run (#42).
    pub resource_budget_cap: Option<ResourceBudgetCap>,
    /// Optional bounded tool discovery and post-discovery revocation policy (#48).
    pub tool_discovery_policy: Option<ToolDiscoveryPolicy>,
    /// Optional intelligence-first Darkmatter orchestration envelope (#51).
    pub orchestration_envelope: Option<OrchestrationEnvelope>,
    /// Optional resolved harness+model route with failover audit trail (#51).
    pub resolved_route: Option<ResolvedRoute>,
    /// Optional launch-time verified harness/model/account binding (#88).
    pub launch_binding: Option<HarnessSelectionBinding>,
}

impl StartIntentOptions {
    pub fn new(repo_path: impl Into<PathBuf>, intent: impl Into<String>) -> Self {
        Self {
            repo_path: repo_path.into(),
            intent: intent.into(),
            agent_id: None,
            auto_init_local: true,
            max_turns: 24,
            run_project_tests: true,
            request_mode: RequestMode::GovernedChange,
            selection_context: None,
            comparison_context: None,
            // Session-native autonomous engineering (#28): one engineering prompt
            // plus a valid Decapod session advances without mandatory human plan
            // approval; callers may explicitly set `plan_approved = false` to
            // opt into an interactive plan review gate.
            plan_approved: true,
            model: None,
            account: None,
            reasoning_effort: None,
            required_egress_scope: None,
            expected_base: None,
            path_scope: Vec::new(),
            intent_confirmed: true,
            todo_id: None,
            cross_repo_preconditions: Vec::new(),
            resource_budget_cap: None,
            tool_discovery_policy: None,
            orchestration_envelope: None,
            resolved_route: None,
            launch_binding: None,
        }
    }

    pub fn with_orchestration_envelope(mut self, envelope: OrchestrationEnvelope) -> Self {
        self.orchestration_envelope = Some(envelope);
        self
    }

    pub fn with_resolved_route(mut self, resolved: ResolvedRoute) -> Self {
        self.resolved_route = Some(resolved);
        self
    }

    pub fn with_todo_id(mut self, todo_id: impl Into<String>) -> Self {
        self.todo_id = Some(todo_id.into());
        self
    }

    pub fn with_cross_repo_preconditions(
        mut self,
        preconditions: Vec<CrossRepoPrecondition>,
    ) -> Self {
        self.cross_repo_preconditions = preconditions;
        self
    }

    pub fn with_resource_budget_cap(mut self, cap: ResourceBudgetCap) -> Self {
        self.resource_budget_cap = Some(cap);
        self
    }

    pub fn with_tool_discovery_policy(mut self, policy: ToolDiscoveryPolicy) -> Self {
        self.tool_discovery_policy = Some(policy);
        self
    }
}

fn default_attempt_one() -> u32 {
    1
}

/// Persisted non-authoritative run continuation envelope (stored alongside
/// the event log in user cache so restarts can reconstruct conversation state
/// and reconcile custody against Decapod).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedLoopState {
    chat_history: Vec<ChatMessage>,
    approved_targets: Vec<String>,
    base_branch: String,
    next_seq: u64,
    max_turns: usize,
    /// Cumulative completed provider turns consumed against `max_turns` (#100).
    #[serde(default)]
    turns_consumed: usize,
    run_project_tests: bool,
    #[serde(default)]
    request_mode: RequestMode,
    #[serde(default)]
    selection_context: Option<SelectionContext>,
    #[serde(default)]
    comparison_context: Option<ComparisonContext>,
    #[serde(default)]
    comparison_summary_truncated: bool,
    #[serde(default)]
    deferred_tool_call: Option<ModelToolCall>,
    #[serde(default)]
    inference_binding: Option<RunInferenceBinding>,
    #[serde(default)]
    required_egress_scope: Option<EgressScope>,
    #[serde(default)]
    last_validation_fingerprint: Option<(String, String)>,
    #[serde(default)]
    repeated_validation_count: u32,
    #[serde(default)]
    completed_tool_calls: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    consecutive_provider_failures: u32,
    #[serde(default)]
    total_failures: u32,
    #[serde(default)]
    original_error: Option<String>,
    #[serde(default)]
    poisoned_reason: Option<String>,
    /// Lease generation bound when this session claimed or renewed the Decapod task (#28).
    #[serde(default)]
    bound_lease_generation: Option<u64>,
    /// Optional immutable expected base commit bound at intent admission (#31).
    #[serde(default)]
    expected_base: Option<String>,
    /// Canonical bounded repository-relative path scope bound at intent admission (#31).
    #[serde(default)]
    path_scope: Vec<String>,
    /// True once admitted task scope and worktree base were verified before inference (#31).
    #[serde(default)]
    boundary_verified: bool,
    /// Last worktree HEAD SHA observed/committed by Pincher so external drift is rejected on resume (#33).
    #[serde(default)]
    last_known_head_sha: Option<String>,
    /// Upstream cross-repo preconditions bound to this run (#40).
    #[serde(default)]
    cross_repo_preconditions: Vec<CrossRepoPrecondition>,
    /// Optional exact-integer local resource budget cap bound to this run (#42).
    #[serde(default)]
    resource_budget_cap: Option<ResourceBudgetCap>,
    /// Bounded SDLC observations hydrated with the Inquisition capsule for context renewal (#40).
    #[serde(default)]
    sdlc_observations: Vec<SdlcObservationEntry>,
    /// Rejected hypotheses accumulated during the run for zero-transcript handoff emission (#40).
    #[serde(default)]
    rejected_hypotheses: Vec<RejectedHypothesisRecord>,
    /// Monotonic turn index bound into every tool action identity (#48).
    #[serde(default)]
    turn_index: u32,
    /// Current run continuation attempt bound into every tool action identity (#48).
    #[serde(default = "default_attempt_one")]
    attempt_count: u32,
    /// Monotonic working-state mutation counter detecting edits and A->B->A restores while HEAD is unchanged (#48).
    #[serde(default)]
    working_state_generation: u64,
    /// Optional bounded tool discovery policy bound to this run (#48).
    #[serde(default)]
    tool_discovery_policy: Option<ToolDiscoveryPolicy>,
    /// Snapshot of tool descriptors exposed during discovery (NEVER a live grant) (#48).
    #[serde(default)]
    discovered_tools: Vec<DiscoveredToolDescriptor>,
    /// Tools revoked after discovery that MUST be denied at live invocation time (#48).
    #[serde(default)]
    revoked_tools: Vec<String>,
    /// Unresolved ambiguous/timed-out tool invocations that MUST be reconciled before retry (#48).
    #[serde(default)]
    uncertain_tool_invocations: BTreeMap<String, ToolEffectReceipt>,
    /// Optional Darkmatter orchestration envelope preserved across turns (#51).
    #[serde(default)]
    orchestration_envelope: Option<OrchestrationEnvelope>,
    /// Optional resolved harness+model route preserved across turns (#51).
    #[serde(default)]
    resolved_route: Option<ResolvedRoute>,
}

struct FollowUp<'a> {
    message: &'a str,
    request_mode: Option<RequestMode>,
    selection_context: Option<SelectionContext>,
    comparison_context: Option<ComparisonContext>,
}

mod run_writer;
use run_writer::{Interrupt, Writer, Writers};

/// Internal marker error indicating final checkpoint or turn-limit persistence failed.
/// Must never be masked as a usable turn-limit handoff or swallowed into `Ok(RunDetail)` (#100).
#[derive(Debug, Clone)]
struct CheckpointPersistenceError(String);

impl std::fmt::Display for CheckpointPersistenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CheckpointPersistenceError {}

struct TurnLimitSummary {
    message: String,
    last_confirmed_change: String,
    remaining_obligations: Vec<String>,
    allowed_next_step: String,
}

/// Core runtime engine orchestrating governed multi-turn agent runs.
#[derive(Clone)]
pub struct PincherRuntime {
    kernel: Arc<dyn GovernanceKernel>,
    provider: Arc<dyn ModelProvider>,
    event_store: RunEventStore,
    default_agent_id: String,
    event_tx: broadcast::Sender<HostEvent>,
    writers: Writers,
    retry_policy: RetryPolicy,
    poison_policy: PoisonPolicy,
    command_timeout_secs: u64,
}

impl PincherRuntime {
    pub fn new(
        kernel: Arc<dyn GovernanceKernel>,
        provider: Arc<dyn ModelProvider>,
        event_store: RunEventStore,
        default_agent_id: impl Into<String>,
    ) -> Self {
        let (event_tx, _) = broadcast::channel(1024);
        Self {
            kernel,
            provider,
            event_store,
            default_agent_id: default_agent_id.into(),
            event_tx,
            writers: Writers::default(),
            retry_policy: RetryPolicy::bounded_default(),
            poison_policy: PoisonPolicy::bounded_default(),
            command_timeout_secs: DEFAULT_COMMAND_TIMEOUT_SECS,
        }
    }

    /// Configure an explicit bounded command timeout in seconds for `run_command` tool calls (#48).
    pub fn with_command_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.command_timeout_secs = timeout_secs.max(1);
        self
    }

    /// Configure an explicit bounded [`RetryPolicy`] for provider turns and runtime work classes (#8).
    pub fn with_retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    /// Configure an explicit [`PoisonPolicy`] for quarantining repeatedly failing runs (#8).
    pub fn with_poison_policy(mut self, poison_policy: PoisonPolicy) -> Self {
        self.poison_policy = poison_policy;
        self
    }

    pub fn retry_policy(&self) -> &RetryPolicy {
        &self.retry_policy
    }

    pub fn poison_policy(&self) -> &PoisonPolicy {
        &self.poison_policy
    }

    pub fn kernel(&self) -> &Arc<dyn GovernanceKernel> {
        &self.kernel
    }

    pub fn provider(&self) -> &Arc<dyn ModelProvider> {
        &self.provider
    }

    pub fn event_store(&self) -> &RunEventStore {
        &self.event_store
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<HostEvent> {
        self.event_tx.subscribe()
    }

    /// Explicitly inspect and initialize a user-selected local directory via the
    /// pinned Decapod kernel lifecycle with canonical readback verification (#16).
    pub fn init_local_repo(
        &self,
        raw_path: &str,
        create_git_if_missing: bool,
    ) -> Result<InitRepoReceipt> {
        init_local_repository(self.kernel.as_ref(), raw_path, create_git_if_missing)
    }

    /// Start a governed run and await its completion, pause, block, or failure.
    pub async fn run_intent(&self, opts: StartIntentOptions) -> Result<RunDetail> {
        let (detail, loop_state, repo_root, writer) = self.prepare_run(&opts)?;
        if matches!(
            detail.summary.state,
            HostRunState::Blocked | HostRunState::Failed | HostRunState::HandedOff
        ) {
            return Ok(detail);
        }
        self.execute_turns(&repo_root, detail, loop_state, writer)
            .await
    }

    /// Start a governed run in the background (used by `POST /v1/intents`),
    /// returning immediately after prompt admission and custody binding.
    pub async fn start_intent_background(&self, opts: StartIntentOptions) -> Result<RunDetail> {
        let (detail, loop_state, repo_root, writer) = self.prepare_run(&opts)?;
        if matches!(
            detail.summary.state,
            HostRunState::Blocked | HostRunState::Failed | HostRunState::HandedOff
        ) {
            return Ok(detail);
        }
        let runtime = self.clone();
        let initial = detail.clone();
        writer.wait(None)?;
        tokio::spawn(async move {
            let _ = runtime
                .execute_turns(&repo_root, detail, loop_state, writer)
                .await;
        });
        Ok(initial)
    }

    /// Record a human decision receipt (`approve`, `deny`, or `respond`) and
    /// automatically resume the run from authoritative Decapod state.
    pub async fn apply_decision(
        &self,
        repo_path: &Path,
        run_id: &str,
        decision_id: &str,
        action: &str,
        comment: Option<String>,
        actor: &str,
    ) -> Result<RunDetail> {
        self.apply_decision_with_options(
            repo_path,
            run_id,
            decision_id,
            action,
            comment,
            actor,
            ApplyDecisionOptions::default(),
        )
        .await
    }

    /// Hardened human decision consumption enforcing fail-closed idempotency,
    /// expiry, exact revision/repo/run binding, independent Cloud verification,
    /// canonical Amnion-aligned receipt digests, and Decapod execution + readback (#19).
    #[allow(clippy::too_many_arguments)]
    pub async fn apply_decision_with_options(
        &self,
        repo_path: &Path,
        run_id: &str,
        decision_id: &str,
        action: &str,
        comment: Option<String>,
        actor: &str,
        opts: ApplyDecisionOptions,
    ) -> Result<RunDetail> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let repo_root_str = repo_root.to_string_lossy().to_string();
        let writer = self.acquire_writer(&repo_root, run_id)?;
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| {
                anyhow::Error::new(RuntimeActionError::not_found(
                    "RUN_NOT_FOUND",
                    format!("run `{run_id}` not found"),
                ))
            })?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;
        self.require_process_claim(&repo_root, &detail, &loop_state)?;

        let normalized_action = action.trim().to_ascii_lowercase();
        if normalized_action.is_empty() {
            return Err(RuntimeActionError::bad_request(
                "INVALID_DECISION_ACTION",
                "decision action must not be empty",
            )
            .into());
        }
        let redacted_comment = comment.as_ref().map(|c| redact_secrets(c));
        let clean_actor = actor.trim();
        if clean_actor.is_empty() || clean_actor.eq_ignore_ascii_case("unknown") {
            return Err(RuntimeActionError::bad_request(
                "INVALID_DECISION_ACTOR",
                "decision actor must be explicit and non-'unknown'",
            )
            .into());
        }

        let supplied_req_id = opts
            .request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let supplied_subject_rev = opts
            .subject_rev
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let supplied_ext_id = opts
            .external_decision_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                opts.evidence
                    .as_ref()
                    .and_then(|e| e.external_decision_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });

        // 1. Idempotency check BEFORE mutating or rejecting already-resolved decisions.
        if let Some(ref req_id) = supplied_req_id
            && let Some(existing) = detail
                .decision_receipts
                .iter()
                .find(|r| r.request_id.as_deref() == Some(req_id.as_str()))
                .cloned()
        {
            let rev_matches = supplied_subject_rev
                .as_deref()
                .is_none_or(|sr| existing.subject_rev.as_deref() == Some(sr));
            let ext_matches = supplied_ext_id
                .as_deref()
                .is_none_or(|eid| existing.external_decision_id.as_deref() == Some(eid));
            let same_payload = existing.decision_id == decision_id
                && existing.action == normalized_action
                && existing.comment == redacted_comment
                && existing.actor == clean_actor
                && rev_matches
                && ext_matches;
            if same_payload {
                return Ok(detail);
            }
            let reason = format!(
                "idempotency conflict: request_id `{req_id}` was already recorded with a different decision payload"
            );
            self.record_action_denial(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "decision",
                "REQUEST_ID_CONFLICT",
                &reason,
                Some(decision_id.to_string()),
            )?;
            return Err(RuntimeActionError::conflict("REQUEST_ID_CONFLICT", reason).into());
        }

        // 2. Locate target decision and enforce foreign-binding, resolved, expiry, and revision invariants.
        let Some(decision_idx) = detail
            .pending_decisions
            .iter()
            .position(|d| d.decision_id == decision_id)
        else {
            let reason = format!("pending decision `{decision_id}` not found on run `{run_id}`");
            self.record_action_denial(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "decision",
                "DECISION_NOT_FOUND",
                &reason,
                Some(decision_id.to_string()),
            )?;
            return Err(RuntimeActionError::not_found("DECISION_NOT_FOUND", reason).into());
        };

        let decision_snapshot = detail.pending_decisions[decision_idx].clone();

        if decision_snapshot.run_id != run_id {
            let reason = format!(
                "decision `{decision_id}` belongs to run `{}` and cannot be applied to `{run_id}`",
                decision_snapshot.run_id
            );
            self.record_action_denial(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "decision",
                "DECISION_FOREIGN_BINDING",
                &reason,
                Some(decision_id.to_string()),
            )?;
            return Err(RuntimeActionError::forbidden("DECISION_FOREIGN_BINDING", reason).into());
        }

        if let Some(ref target_repo) = decision_snapshot.target_repo {
            let canon_target = fs::canonicalize(Path::new(target_repo))
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| target_repo.clone());
            // Enforce repo binding when target_repo is a filesystem path.
            if Path::new(target_repo).is_absolute() && canon_target != repo_root_str {
                let reason = format!(
                    "decision `{decision_id}` is bound to repository `{canon_target}`, not `{repo_root_str}`"
                );
                self.record_action_denial(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    "decision",
                    "DECISION_FOREIGN_BINDING",
                    &reason,
                    Some(decision_id.to_string()),
                )?;
                return Err(
                    RuntimeActionError::forbidden("DECISION_FOREIGN_BINDING", reason).into(),
                );
            }
        }

        if decision_snapshot.resolved {
            let reason = format!("decision `{decision_id}` on run `{run_id}` is already resolved");
            self.record_action_denial(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "decision",
                "DECISION_ALREADY_RESOLVED",
                &reason,
                Some(decision_id.to_string()),
            )?;
            return Err(RuntimeActionError::conflict("DECISION_ALREADY_RESOLVED", reason).into());
        }

        if let Some(exp) = decision_snapshot.expires_at
            && exp <= Utc::now()
        {
            let reason = format!(
                "decision `{decision_id}` expired at {} and cannot be admitted",
                exp.to_rfc3339()
            );
            self.record_action_denial(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "decision",
                "DECISION_EXPIRED",
                &reason,
                Some(decision_id.to_string()),
            )?;
            return Err(RuntimeActionError::conflict("DECISION_EXPIRED", reason).into());
        }

        // Exact revision binding: reject stale `subject_rev` OR moved worktree HEAD!
        let live_head = detail.summary.head_sha.clone();
        if let (Some(bound_sha), Some(cur_head)) = (
            decision_snapshot.candidate_sha.as_deref(),
            live_head.as_deref(),
        ) && bound_sha != cur_head
        {
            let reason = format!(
                "decision `{decision_id}` is bound to candidate `{bound_sha}`, but worktree HEAD moved to `{cur_head}`"
            );
            self.record_action_denial(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "decision",
                "DECISION_STALE_REVISION",
                &reason,
                Some(decision_id.to_string()),
            )?;
            return Err(RuntimeActionError::conflict("DECISION_STALE_REVISION", reason).into());
        }

        let expected_rev = decision_snapshot
            .candidate_sha
            .as_deref()
            .or(live_head.as_deref());
        if let (Some(supplied), Some(expected)) = (supplied_subject_rev.as_deref(), expected_rev)
            && supplied != expected
        {
            let reason = format!(
                "decision `{decision_id}` subject_rev `{supplied}` does not match expected revision `{expected}`"
            );
            self.record_action_denial(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "decision",
                "DECISION_STALE_REVISION",
                &reason,
                Some(decision_id.to_string()),
            )?;
            return Err(RuntimeActionError::conflict("DECISION_STALE_REVISION", reason).into());
        }

        // 3. Independent authority verification for `cloud_portal` and
        //    `repository_contract_transition` gates!
        //    NEVER treat a bare UI `"approve"` click as cryptographic authority!
        let is_approval = matches!(normalized_action.as_str(), "approve" | "approved" | "grant");
        let is_cloud_gate = decision_snapshot.consent_channel.as_deref() == Some("cloud_portal");
        let is_contract_gate = decision_snapshot.category == "repository_contract_transition"
            || decision_snapshot.scope.as_deref() == Some("repo.pr-readiness.v1");
        let supplied_policy_receipt = opts
            .policy_receipt_envelope
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let mut verified_authority_basis = Some("local_human_decision".to_string());
        let mut verified_ext_decision_id = supplied_ext_id.clone();
        let mut verified_authority_generation = decision_snapshot.authority_generation;
        let mut verified_expires_at = decision_snapshot.expires_at;

        if is_cloud_gate && is_approval {
            let cloud_outcome = self
                .kernel
                .verify_cloud_decision(&decision_snapshot, opts.evidence.as_ref());
            if !cloud_outcome.verified {
                let reason = redact_secrets(&cloud_outcome.reason);
                self.record_action_denial(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    "decision",
                    "CLOUD_AUTHORITY_UNVERIFIED",
                    &reason,
                    Some(decision_id.to_string()),
                )?;
                return Err(
                    RuntimeActionError::forbidden("CLOUD_AUTHORITY_UNVERIFIED", reason).into(),
                );
            }
            verified_authority_basis = cloud_outcome
                .authority_basis
                .or_else(|| Some("cloud_verified_decision".to_string()));
            verified_ext_decision_id = cloud_outcome.external_decision_id.or(supplied_ext_id);
            verified_authority_generation = cloud_outcome
                .authority_generation
                .or(decision_snapshot.authority_generation);
            verified_expires_at = cloud_outcome.expires_at.or(decision_snapshot.expires_at);
        } else if is_contract_gate && is_approval {
            if let Some(ref envelope) = supplied_policy_receipt {
                let lower = envelope.to_ascii_lowercase();
                let is_webauthn = lower.contains("webauthn")
                    || lower.contains("\"schema_version\":2")
                    || lower.contains("\"schema_version\": 2")
                    || lower.contains("\"version\":2")
                    || lower.contains("\"version\": 2");
                if is_webauthn {
                    let reason = format!(
                        "WEBAUTHN_CEREMONY_UNSUPPORTED: WebAuthn/passkey v2 receipts were removed in Decapod v0.185.0; ordinary repository-contract transitions for `{decision_id}` are session-native and machine-adjudicated"
                    );
                    self.record_action_denial(
                        &repo_root,
                        &mut detail,
                        &mut loop_state,
                        "decision",
                        "WEBAUTHN_CEREMONY_UNSUPPORTED",
                        &reason,
                        Some(decision_id.to_string()),
                    )?;
                    return Err(RuntimeActionError::forbidden(
                        "WEBAUTHN_CEREMONY_UNSUPPORTED",
                        reason,
                    )
                    .into());
                }
                verified_authority_basis = Some("signed_policy_receipt".to_string());
            } else {
                let reason = format!(
                    "LOCAL_AUTHORITY_RECEIPT_REQUIRED: repository contract transition `{decision_id}` cannot be authorized by a bare approval; ordinary non-weakening transitions are machine-adjudicated by Decapod v0.185.0 without human ceremonies, while explicit maintainer policy transitions require an independently signed Ed25519 receipt or verified Cloud decision"
                );
                self.record_action_denial(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    "decision",
                    "LOCAL_AUTHORITY_RECEIPT_REQUIRED",
                    &reason,
                    Some(decision_id.to_string()),
                )?;
                return Err(RuntimeActionError::forbidden(
                    "LOCAL_AUTHORITY_RECEIPT_REQUIRED",
                    reason,
                )
                .into());
            }
        }

        // 4. Commit resolution and build canonical DecisionReceipt with Amnion-aligned SHA-256 ack digest.
        detail.pending_decisions[decision_idx].resolved = true;
        let target_path = decision_snapshot.target_path.clone();
        let decision_title = decision_snapshot.title.clone();
        let proposed_op = decision_snapshot.proposed_action.clone();
        let ack_status = match normalized_action.as_str() {
            "deny" | "denied" | "reject" => "rejected",
            _ => "accepted",
        };
        let repo_id_for_ack = decision_snapshot
            .target_repo
            .as_deref()
            .unwrap_or(&detail.summary.repo_path);
        let effective_request_id = supplied_req_id
            .unwrap_or_else(|| format!("req_{}", ulid::Ulid::new().to_string().to_lowercase()));
        let effective_subject_rev = supplied_subject_rev
            .or_else(|| decision_snapshot.candidate_sha.clone())
            .or_else(|| detail.summary.head_sha.clone());
        let effective_scope = decision_snapshot
            .scope
            .clone()
            .or_else(|| target_path.clone())
            .or_else(|| detail.summary.branch.clone());

        let receipt = DecisionReceipt {
            receipt_id: format!("rcpt_{}", ulid::Ulid::new().to_string().to_lowercase()),
            receipt_sha256: None,
            decision_id: decision_id.to_string(),
            run_id: run_id.to_string(),
            action: normalized_action.clone(),
            comment: redacted_comment.clone(),
            actor: clean_actor.to_string(),
            subject_rev: effective_subject_rev,
            operation: proposed_op.or_else(|| Some("decision.ack".to_string())),
            scope: effective_scope,
            custody_id: detail.summary.todo_id.clone(),
            request_id: Some(effective_request_id),
            authority_basis: verified_authority_basis,
            external_decision_id: verified_ext_decision_id,
            policy_receipt_envelope: supplied_policy_receipt,
            authority_generation: verified_authority_generation,
            expires_at: verified_expires_at,
            canonical_ack_sha256: None,
            intent_id: opts
                .intent_id
                .or_else(|| Some(detail.summary.intent_id.clone())),
            session_id: opts.session_id,
            work_unit_id: opts
                .work_unit_id
                .or_else(|| detail.summary.work_unit_id.clone()),
            freshness: HostFreshness::Fresh,
            decided_at: Utc::now(),
        }
        .with_canonical_ack_sha256(repo_id_for_ack, ack_status)
        .with_computed_sha256();
        detail.decision_receipts.push(receipt.clone());
        detail.summary.pending_decisions = detail
            .pending_decisions
            .iter()
            .filter(|d| !d.resolved)
            .count();

        let (event_type, feedback_msg) = match normalized_action.as_str() {
            "approve" | "approved" | "grant" => {
                if let Some(target) = target_path
                    && !loop_state.approved_targets.contains(&target)
                {
                    loop_state.approved_targets.push(target);
                }
                let msg = format!(
                    "Human APPROVED decision `{decision_id}` ({decision_title}). {}",
                    redacted_comment.as_deref().unwrap_or("Proceed.")
                );
                (event_types::APPROVAL_GRANTED, msg)
            }
            "deny" | "denied" | "reject" => {
                loop_state.deferred_tool_call = None;
                let msg = format!(
                    "Human DENIED decision `{decision_id}` ({decision_title}). {}",
                    redacted_comment
                        .as_deref()
                        .unwrap_or("Do not perform that action; adjust approach or conclude.")
                );
                (event_types::APPROVAL_DENIED, msg)
            }
            _ => {
                let msg = format!(
                    "Human responded to decision `{decision_id}` ({decision_title}) with `{normalized_action}`: {}",
                    redacted_comment.as_deref().unwrap_or("")
                );
                (event_types::APPROVAL_GRANTED, msg)
            }
        };

        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_type,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({
                "receipt": receipt,
            }),
        )?;

        if let Some(ref task_id) = detail.summary.todo_id {
            self.kernel.record_action_effect(
                &repo_root,
                task_id,
                &format!(
                    "[decision:{decision_id}] action={normalized_action} actor={clean_actor} receipt_sha256={} canonical_ack_sha256={}",
                    receipt.receipt_sha256.as_deref().unwrap_or("none"),
                    receipt.canonical_ack_sha256.as_deref().unwrap_or("none"),
                ),
            )?;
        }

        // Feed the receipt back to the agent conversation.
        loop_state
            .chat_history
            .push(ChatMessage::user(feedback_msg.clone()));
        detail.messages.push(ConversationMessage {
            message_id: format!("msg_{}", ulid::Ulid::new().to_string().to_lowercase()),
            role: "user".to_string(),
            content: feedback_msg,
            timestamp: Utc::now(),
            tool_name: None,
            tool_call_id: None,
        });

        self.ensure_worktree_for_resume(&repo_root, &mut detail)?;

        // 5. Consume the authorized decision through the Decapod governance kernel
        //    and independently read back canonical validation proof when applicable (#19).
        if is_approval && let Some(wt_path) = detail.summary.worktree_path.clone() {
            let task_id = detail
                .summary
                .todo_id
                .clone()
                .unwrap_or_else(|| "unknown".to_string());
            let exec_out = self.kernel.consume_decision_and_execute(
                &repo_root,
                Path::new(&wt_path),
                &detail.summary.agent_id,
                &task_id,
                &decision_snapshot,
                &receipt,
                loop_state.run_project_tests,
            )?;

            if let Some(val_outcome) = exec_out.validation {
                let verified = self.record_validation_outcome(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    &val_outcome,
                )?;
                if verified {
                    self.emit(
                        &repo_root,
                        &mut detail,
                        &mut loop_state,
                        event_types::RUN_RESUMED,
                        HostSourceType::Decapod,
                        HostFreshness::Fresh,
                        serde_json::json!({
                            "trigger": "decision_receipt",
                            "decision_id": decision_id,
                            "action_taken": exec_out.action_taken,
                        }),
                    )?;
                    self.reconcile_in_place(&repo_root, &mut detail);
                    self.persist_state(&repo_root, &detail, &loop_state)?;
                    return Ok(detail);
                }
            }
        }

        // If a human explicitly denied a validation/contract gate, transition to Blocked
        // cleanly without burning an unnecessary model turn when no deferred tool exists.
        if !is_approval
            && matches!(
                decision_snapshot.category.as_str(),
                "repository_contract_transition" | "plan_approval"
            )
            && loop_state.deferred_tool_call.is_none()
        {
            detail.summary.disposition = Some("decision_denied".to_string());
            detail.summary.error_message = Some(format!(
                "Human denied `{}` ({})",
                decision_id, decision_title
            ));
            self.transition_state(
                &repo_root,
                &mut detail,
                &mut loop_state,
                HostRunState::Blocked,
                HostSourceType::Decapod,
            )?;
            self.persist_state(&repo_root, &detail, &loop_state)?;
            return Ok(detail);
        }

        self.transition_state(
            &repo_root,
            &mut detail,
            &mut loop_state,
            HostRunState::Active,
            HostSourceType::Decapod,
        )?;
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::RUN_RESUMED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({ "trigger": "decision_receipt", "decision_id": decision_id }),
        )?;
        self.persist_state(&repo_root, &detail, &loop_state)?;

        self.execute_turns(&repo_root, detail, loop_state, writer)
            .await
    }

    /// Accept or reject a run handoff (`POST /v1/runs/{run_id}/handoff`),
    /// emitting `handoff.accepted` or `handoff.rejected` with a canonical
    /// Amnion-aligned `DecisionReceipt` and idempotent `request_id` enforcement (#19).
    pub fn apply_handoff(
        &self,
        repo_path: &Path,
        run_id: &str,
        action: &str,
        opts: ApplyHandoffOptions,
    ) -> Result<RunDetail> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let _writer = self.acquire_writer(&repo_root, run_id)?;
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| {
                anyhow::Error::new(RuntimeActionError::not_found(
                    "RUN_NOT_FOUND",
                    format!("run `{run_id}` not found"),
                ))
            })?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;
        self.require_process_claim(&repo_root, &detail, &loop_state)?;

        let normalized_action = match action.trim().to_ascii_lowercase().as_str() {
            "accept" | "accepted" => "accept",
            "reject" | "rejected" | "deny" => "reject",
            other => {
                return Err(RuntimeActionError::bad_request(
                    "INVALID_HANDOFF_ACTION",
                    format!("unsupported handoff action `{other}`; expected `accept` or `reject`"),
                )
                .into());
            }
        };

        let actor = opts
            .actor
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("human")
            .to_string();
        let redacted_comment = opts.comment.as_ref().map(|c| redact_secrets(c));
        let handoff_id = opts
            .handoff_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("hnd_{run_id}"));
        let supplied_req_id = opts
            .request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let supplied_subject_rev = opts
            .subject_rev
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        // Idempotency check BEFORE mutating state.
        if let Some(ref req_id) = supplied_req_id
            && let Some(existing) = detail
                .decision_receipts
                .iter()
                .find(|r| r.request_id.as_deref() == Some(req_id.as_str()))
                .cloned()
        {
            let rev_matches = supplied_subject_rev
                .as_deref()
                .is_none_or(|sr| existing.subject_rev.as_deref() == Some(sr));
            let same_payload = existing.decision_id == handoff_id
                && existing.action == normalized_action
                && existing.comment == redacted_comment
                && existing.actor == actor
                && rev_matches;
            if same_payload {
                return Ok(detail);
            }
            let reason = format!(
                "idempotency conflict: request_id `{req_id}` was already recorded with a different handoff payload"
            );
            self.record_action_denial(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "handoff",
                "REQUEST_ID_CONFLICT",
                &reason,
                Some(handoff_id),
            )?;
            return Err(RuntimeActionError::conflict("REQUEST_ID_CONFLICT", reason).into());
        }

        if let (Some(supplied), Some(expected)) = (
            supplied_subject_rev.as_deref(),
            detail.summary.head_sha.as_deref(),
        ) && supplied != expected
        {
            let reason = format!(
                "handoff `{handoff_id}` subject_rev `{supplied}` does not match current HEAD `{expected}`"
            );
            self.record_action_denial(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "handoff",
                "HANDOFF_STALE_REVISION",
                &reason,
                Some(handoff_id),
            )?;
            return Err(RuntimeActionError::conflict("HANDOFF_STALE_REVISION", reason).into());
        }

        let (event_type, next_state, operation, ack_status) = if normalized_action == "accept" {
            (
                event_types::HANDOFF_ACCEPTED,
                HostRunState::HandedOff,
                "handoff.accept",
                "accepted",
            )
        } else {
            (
                event_types::HANDOFF_REJECTED,
                HostRunState::Blocked,
                "handoff.reject",
                "rejected",
            )
        };

        let effective_request_id = supplied_req_id
            .unwrap_or_else(|| format!("req_{}", ulid::Ulid::new().to_string().to_lowercase()));
        let receipt = DecisionReceipt {
            receipt_id: format!("rcpt_{}", ulid::Ulid::new().to_string().to_lowercase()),
            receipt_sha256: None,
            decision_id: handoff_id.clone(),
            run_id: run_id.to_string(),
            action: normalized_action.to_string(),
            comment: redacted_comment.clone(),
            actor: actor.clone(),
            subject_rev: supplied_subject_rev.or_else(|| detail.summary.head_sha.clone()),
            operation: Some(operation.to_string()),
            scope: detail.summary.branch.clone(),
            custody_id: detail.summary.todo_id.clone(),
            request_id: Some(effective_request_id),
            authority_basis: Some("human_handoff".to_string()),
            external_decision_id: None,
            policy_receipt_envelope: None,
            authority_generation: None,
            expires_at: None,
            canonical_ack_sha256: None,
            intent_id: opts
                .intent_id
                .or_else(|| Some(detail.summary.intent_id.clone())),
            session_id: opts.session_id,
            work_unit_id: opts
                .work_unit_id
                .or_else(|| detail.summary.work_unit_id.clone()),
            freshness: HostFreshness::Fresh,
            decided_at: Utc::now(),
        }
        .with_canonical_ack_sha256(&detail.summary.repo_path, ack_status)
        .with_computed_sha256();

        detail.decision_receipts.push(receipt.clone());
        detail.summary.disposition = Some(if normalized_action == "accept" {
            "handoff_accepted".to_string()
        } else {
            "handoff_rejected".to_string()
        });
        if normalized_action == "reject" {
            detail.summary.error_message = Some(
                redacted_comment
                    .clone()
                    .unwrap_or_else(|| format!("Handoff `{handoff_id}` rejected by `{actor}`")),
            );
        }

        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_type,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({
                "handoff_id": handoff_id,
                "receipt": receipt,
            }),
        )?;

        if let Some(ref task_id) = detail.summary.todo_id {
            self.kernel.record_action_effect(
                &repo_root,
                task_id,
                &format!(
                    "[handoff:{handoff_id}] action={normalized_action} actor={actor} canonical_ack_sha256={}",
                    receipt.canonical_ack_sha256.as_deref().unwrap_or("none")
                ),
            )?;
        }

        self.transition_state(
            &repo_root,
            &mut detail,
            &mut loop_state,
            next_state,
            HostSourceType::Decapod,
        )?;
        self.persist_state(&repo_root, &detail, &loop_state)?;
        Ok(detail)
    }

    /// Cleanly pause an active or waiting run (`POST /v1/runs/{run_id}/pause`),
    /// emitting `run.paused` and transitioning to `Interrupted` while preserving
    /// Decapod custody. Returns `409 Conflict` (`RUN_NOT_PAUSABLE`) without
    /// mutating state if the run is already terminal (#19).
    pub fn pause_run(
        &self,
        repo_path: &Path,
        run_id: &str,
        request_id: Option<String>,
        subject_rev: Option<String>,
    ) -> Result<RunDetail> {
        self.interrupt_run(repo_path, run_id, Interrupt::Pause(request_id), subject_rev)
    }

    #[allow(clippy::too_many_arguments)]
    fn record_action_denial(
        &self,
        repo_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        tool: &str,
        code: &str,
        reason: &str,
        target: Option<String>,
    ) -> Result<()> {
        let denial = DeniedActionRecord {
            denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
            tool: tool.to_string(),
            code: code.to_string(),
            reason: redact_secrets(reason),
            target,
            occurred_at: Utc::now(),
            source_type: HostSourceType::Decapod,
        };
        detail.denied_actions.push(denial.clone());
        detail.summary.denied_actions = detail.denied_actions.len();
        self.emit(
            repo_root,
            detail,
            loop_state,
            event_types::ACTION_DENIED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({ "denial": denial }),
        )?;
        self.persist_state(repo_root, detail, loop_state)?;
        Ok(())
    }

    fn record_validation_outcome(
        &self,
        repo_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        outcome: &CheckpointValidationOutcome,
    ) -> Result<bool> {
        detail.summary.head_sha = Some(outcome.candidate_sha.clone());
        loop_state.last_known_head_sha = Some(outcome.candidate_sha.clone());
        detail.summary.candidate_tree_sha = outcome.candidate_tree_sha.clone();
        detail.summary.accepted_base_sha = outcome.accepted_base_sha.clone();
        detail.summary.authority_status = outcome.validation.authority_status;
        detail.summary.proof_applicability = outcome.proof.proof_applicability;
        detail.summary.publication_ready = outcome.validation.publication_ready;
        detail.summary.validation_scope = outcome.validation.validation_scope.clone();
        detail.summary.kernel_receipt_id = outcome.validation.kernel_receipt_id.clone();
        detail.summary.kernel_receipt_sha256 = outcome.validation.kernel_receipt_sha256.clone();
        detail.validations.push(outcome.validation.clone());
        detail.proofs.push(outcome.proof.clone());
        detail.summary.validation_passed = Some(outcome.validation.passed);
        detail.summary.proof_verified = Some(outcome.proof.verified);

        let canonically_verified = outcome.validation.passed
            && outcome.proof.verified
            && outcome.validation.authority_status == AuthorityStatus::VerifiedCurrent
            && outcome.proof.proof_applicability == ProofApplicability::Current
            && outcome.validation.kernel_receipt_sha256.is_some();

        if canonically_verified {
            loop_state.last_validation_fingerprint = None;
            loop_state.repeated_validation_count = 0;
            detail.summary.disposition = None;
            detail.summary.outcome_state = Some(AutonomousOutcomeState::Completed);
            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::VALIDATION_PASSED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({ "validation": outcome.validation }),
            )?;
            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::PROOF_VERIFIED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({ "proof": outcome.proof }),
            )?;
            detail.summary.authoritative = true;
            detail.summary.source_type = HostSourceType::Decapod;
            detail.summary.error_message = None;
            self.transition_state(
                repo_root,
                detail,
                loop_state,
                HostRunState::Ready,
                HostSourceType::Decapod,
            )?;
            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::RUN_READY,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({
                    "candidate_sha": outcome.candidate_sha,
                    "candidate_tree_sha": outcome.candidate_tree_sha,
                    "accepted_base_sha": outcome.accepted_base_sha,
                    "checkpoint_id": outcome.checkpoint_id,
                    "kernel_receipt_id": outcome.validation.kernel_receipt_id,
                    "kernel_receipt_sha256": outcome.validation.kernel_receipt_sha256,
                    "validation_scope": outcome.validation.validation_scope,
                    "publication_ready": outcome.validation.publication_ready,
                    "authority_status": outcome.validation.authority_status.as_str(),
                    "proof_applicability": outcome.proof.proof_applicability.as_str(),
                    "authoritative": true,
                }),
            )?;
            Ok(true)
        } else {
            detail.summary.authoritative = true;
            detail.summary.source_type = HostSourceType::Decapod;
            detail.summary.outcome_state = Some(outcome.validation.outcome_state);
            if let Some(first_failure) = outcome.validation.failures.first() {
                detail.summary.error_message = Some(first_failure.clone());
            }
            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::VALIDATION_FAILED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({ "validation": outcome.validation }),
            )?;
            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::PROOF_FAILED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({ "proof": outcome.proof }),
            )?;
            Ok(false)
        }
    }

    /// Send a follow-up conversational message to an existing run and resume.
    pub async fn send_message(
        &self,
        repo_path: &Path,
        run_id: &str,
        message: &str,
    ) -> Result<RunDetail> {
        self.send_message_with_options(repo_path, run_id, message, None, None)
            .await
    }

    /// Record an independently observed assessment/check without letting the
    /// provider or host grant readiness (#33).
    ///
    /// Enforces assessment identity uniqueness, exact-duplicate idempotency,
    /// canonical supersession (`supersedes_assessment_id`), stale-subject
    /// applicability downgrade, and `RunDetail::assessments` persistence (so
    /// explicit abstentions without free-form limitations survive compaction).
    pub fn record_independent_assessment(
        &self,
        repo_path: &Path,
        run_id: &str,
        mut assessment: IndependentAssessment,
    ) -> Result<RunDetail> {
        assessment.grants_readiness = false;
        assessment.assessment_id = assessment.assessment_id.trim().to_string();
        assessment.kind = assessment.kind.trim().to_string();
        assessment.result = assessment.result.trim().to_string();
        assessment.applicability = assessment.applicability.trim().to_string();
        assessment.subject_sha = assessment
            .subject_sha
            .take()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        assessment.criterion = assessment
            .criterion
            .take()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        assessment.supersedes_assessment_id = assessment
            .supersedes_assessment_id
            .take()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        if assessment.assessment_id.is_empty()
            || assessment.kind.is_empty()
            || assessment.result.is_empty()
        {
            return Err(RuntimeActionError::bad_request(
                "INVALID_ASSESSMENT",
                "INVALID_ASSESSMENT: assessment_id, kind, and result must be non-empty",
            )
            .into());
        }
        if assessment.evidence_refs.iter().any(|r| r.trim().is_empty()) {
            return Err(RuntimeActionError::bad_request(
                "INVALID_ASSESSMENT",
                "INVALID_ASSESSMENT: evidence_refs must not contain empty or whitespace-only references",
            )
            .into());
        }
        assessment.evidence_refs = assessment
            .evidence_refs
            .into_iter()
            .map(|r| r.trim().to_string())
            .collect();
        assessment.evidence_refs.sort();
        assessment.evidence_refs.dedup();
        assessment.limitations = assessment
            .limitations
            .into_iter()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        assessment.limitations.sort();
        assessment.limitations.dedup();

        if assessment.supersedes_assessment_id.as_deref() == Some(assessment.assessment_id.as_str())
        {
            return Err(RuntimeActionError::conflict(
                "ASSESSMENT_SELF_SUPERSESSION",
                format!(
                    "ASSESSMENT_SELF_SUPERSESSION: assessment `{}` cannot supersede itself",
                    assessment.assessment_id
                ),
            )
            .into());
        }

        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let _writer = self.acquire_writer(&repo_root, run_id)?;
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| {
                anyhow::Error::new(RuntimeActionError::not_found(
                    "RUN_NOT_FOUND",
                    format!("run `{run_id}` not found"),
                ))
            })?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;
        self.require_process_claim(&repo_root, &detail, &loop_state)?;

        // Never stamp an assessment for a non-HEAD subject as "current" / Fresh.
        let mut event_freshness = HostFreshness::Fresh;
        if let (Some(subj), Some(head)) = (
            assessment.subject_sha.as_deref(),
            detail.summary.head_sha.as_deref(),
        ) && !subj.eq_ignore_ascii_case(head)
            && assessment.applicability.eq_ignore_ascii_case("current")
        {
            assessment.applicability = "historical".to_string();
            event_freshness = HostFreshness::Stale;
        }

        // Exact duplicate retry is idempotent: return current detail without emitting a duplicate event.
        if detail.assessments.iter().any(|existing| {
            existing.assessment_id == assessment.assessment_id
                && existing.subject_sha == assessment.subject_sha
                && existing.criterion == assessment.criterion
                && existing.kind == assessment.kind
                && existing.result.eq_ignore_ascii_case(&assessment.result)
                && existing
                    .applicability
                    .eq_ignore_ascii_case(&assessment.applicability)
                && existing.supersedes_assessment_id == assessment.supersedes_assessment_id
                && existing.evidence_refs == assessment.evidence_refs
                && existing.limitations == assessment.limitations
        }) {
            return Ok(detail);
        }

        // Reject reusing the same assessment_id across distinct subjects, criteria, or outcomes.
        if let Some(existing) = detail
            .assessments
            .iter()
            .find(|a| a.assessment_id == assessment.assessment_id)
        {
            return Err(RuntimeActionError::conflict(
                "ASSESSMENT_IDENTITY_CONFLICT",
                format!(
                    "ASSESSMENT_IDENTITY_CONFLICT: assessment_id `{}` already recorded for subject={:?} criterion={:?} result=`{}`",
                    existing.assessment_id, existing.subject_sha, existing.criterion, existing.result
                ),
            )
            .into());
        }

        // Reject contradictory active verdicts on the same (subject_sha, criterion) without
        // an explicit canonical `supersedes_assessment_id` link.
        let superseded_ids: std::collections::BTreeSet<&str> = detail
            .assessments
            .iter()
            .filter_map(|a| a.supersedes_assessment_id.as_deref())
            .chain(assessment.supersedes_assessment_id.as_deref())
            .collect();
        if assessment.subject_sha.is_some()
            && assessment.criterion.is_some()
            && assessment.applicability.eq_ignore_ascii_case("current")
            && let Some(conflict) = detail.assessments.iter().find(|existing| {
                !superseded_ids.contains(existing.assessment_id.as_str())
                    && existing.subject_sha == assessment.subject_sha
                    && existing.criterion == assessment.criterion
                    && existing.applicability.eq_ignore_ascii_case("current")
                    && !existing.result.eq_ignore_ascii_case(&assessment.result)
            })
        {
            return Err(RuntimeActionError::conflict(
                "ASSESSMENT_CONTRADICTORY_VERDICT",
                format!(
                    "ASSESSMENT_CONTRADICTORY_VERDICT: active assessment `{}` already recorded result=`{}` for subject={:?} criterion={:?}; provide supersedes_assessment_id to supersede canonically",
                    conflict.assessment_id, conflict.result, conflict.subject_sha, conflict.criterion
                ),
            )
            .into());
        }

        let payload = serde_json::to_value(&assessment)?;
        detail.assessments.push(assessment);
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::ASSESSMENT_OBSERVED,
            HostSourceType::Pincher,
            event_freshness,
            payload,
        )?;
        self.persist_state(&repo_root, &detail, &loop_state)?;
        Ok(detail)
    }

    /// Send a follow-up conversational message with optional `RequestMode` and
    /// bounded read-only `SelectionContext` orientation.
    pub async fn send_message_with_options(
        &self,
        repo_path: &Path,
        run_id: &str,
        message: &str,
        request_mode: Option<RequestMode>,
        selection_context: Option<SelectionContext>,
    ) -> Result<RunDetail> {
        self.send_message_with_comparison(
            repo_path,
            run_id,
            message,
            request_mode,
            selection_context,
            None,
        )
        .await
    }

    /// Send a follow-up conversational message while optionally binding a new
    /// ordered `ComparisonContext` (or preserving the original pair on existing comparison runs) (#30).
    pub async fn send_message_with_comparison(
        &self,
        repo_path: &Path,
        run_id: &str,
        message: &str,
        request_mode: Option<RequestMode>,
        selection_context: Option<SelectionContext>,
        comparison_context: Option<ComparisonContext>,
    ) -> Result<RunDetail> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let writer = self.acquire_writer(&repo_root, run_id)?;
        self.send_owned_message(
            repo_root,
            run_id,
            writer,
            FollowUp {
                message,
                request_mode,
                selection_context,
                comparison_context,
            },
        )
        .await
    }

    async fn send_owned_message(
        &self,
        repo_root: PathBuf,
        run_id: &str,
        writer: Writer,
        input: FollowUp<'_>,
    ) -> Result<RunDetail> {
        let FollowUp {
            message,
            request_mode,
            selection_context,
            comparison_context,
        } = input;
        let admission = self.kernel.evaluate_prompt(message)?;
        if !admission.allowed {
            return Err(anyhow!(
                "message blocked by Decapod prompt safety gate: {}",
                admission.findings.join("; ")
            ));
        }

        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| anyhow!("run `{run_id}` not found"))?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;

        Self::check_not_handed_off(&detail)?;
        self.require_process_claim(&repo_root, &detail, &loop_state)?;

        // Fail closed: an exhausted turn allowance requires explicit continuation
        // authorization via `continue_run_with_additional_turns` rather than an
        // implicit budget refresh (#100).
        if detail.summary.disposition.as_deref() == Some("turn_limit_reached")
            && loop_state.turns_consumed >= loop_state.max_turns
        {
            return Err(RuntimeActionError::conflict(
                "TURN_LIMIT_EXHAUSTED",
                format!(
                    "run `{run_id}` reached its authorized turn allowance ({}/{}); authorize additional turns before continuing",
                    loop_state.turns_consumed, loop_state.max_turns
                ),
            )
            .into());
        }
        // the caller explicitly requested governed_change AND Decapod custody exists,
        // and never allow governed_change mutations while a read-only comparison is active.
        if let Some(mode) = request_mode {
            if mode == RequestMode::GovernedChange && loop_state.comparison_context.is_some() {
                return Err(RuntimeActionError::bad_request(
                    "COMPARISON_READ_ONLY_REQUIRED",
                    "COMPARISON_READ_ONLY_REQUIRED: cannot switch a comparison-bound run into governed_change",
                )
                .into());
            }
            if mode == RequestMode::GovernedChange
                && detail.summary.request_mode == RequestMode::ReadOnly
                && (detail.summary.todo_id.is_none() || detail.summary.worktree_path.is_none())
            {
                return Err(anyhow!(
                    "READ_ONLY_ESCALATION_DENIED: start a new governed_change run to acquire Decapod custody and an isolated worktree"
                ));
            }
            loop_state.request_mode = mode;
            detail.summary.request_mode = mode;
        }
        if let Some(ctx) = selection_context
            && loop_state.comparison_context.is_none()
        {
            detail.summary.selection_context = Some(ctx.clone());
            loop_state.selection_context = Some(ctx.clone());
            loop_state
                .chat_history
                .push(ChatMessage::system(ctx.to_bounded_orientation_text()));
        }
        if let Some(raw_cmp) = comparison_context {
            if loop_state.request_mode != RequestMode::ReadOnly {
                return Err(RuntimeActionError::bad_request(
                    "COMPARISON_READ_ONLY_REQUIRED",
                    "COMPARISON_READ_ONLY_REQUIRED: comparison turns are strictly read-only",
                )
                .into());
            }
            let normalized = raw_cmp
                .normalize_and_validate()
                .map_err(|(c, m)| RuntimeActionError::bad_request(c, m))?;
            if let Some(existing_diff) = detail.comparisons.iter().find(|c| {
                c.comparison_id == normalized.comparison_id
                    && c.context.pair_fingerprint != normalized.pair_fingerprint
            }) {
                return Err(RuntimeActionError::conflict(
                    "COMPARISON_ID_CONFLICT",
                    format!(
                        "COMPARISON_ID_CONFLICT: comparison_id `{}` is already bound to pair_fingerprint `{}` (incoming `{}`)",
                        normalized.comparison_id,
                        existing_diff.context.pair_fingerprint,
                        normalized.pair_fingerprint
                    ),
                )
                .into());
            }
            let (orientation, truncated) = normalized.to_bounded_orientation_text();
            let verdict = ComparisonTurnRecord::clamp_verdict_completeness(
                &normalized,
                normalized.max_verdict_completeness(),
                truncated,
            );
            let notes = build_comparison_coverage_notes(&normalized, truncated);
            loop_state.comparison_context = Some(normalized.clone());
            loop_state.comparison_summary_truncated = truncated;
            detail.summary.comparison_context = Some(normalized.clone());
            if !detail.comparisons.iter().any(|c| {
                c.comparison_id == normalized.comparison_id
                    && c.context.pair_fingerprint == normalized.pair_fingerprint
            }) {
                detail.comparisons.push(ComparisonTurnRecord {
                    comparison_id: normalized.comparison_id.clone(),
                    question: redact_secrets(message),
                    context: normalized.clone(),
                    verdict_completeness: verdict,
                    coverage_notes: notes.clone(),
                    citations: Vec::new(),
                    answer: None,
                    in_flight: true,
                    run_id: Some(detail.summary.run_id.clone()),
                });
            }
            let bound_payload = serde_json::json!({
                "comparison_id": normalized.comparison_id,
                "question": redact_secrets(message),
                "context": normalized,
                "verdict_completeness": verdict,
                "coverage_notes": notes,
            });
            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::COMPARISON_BOUND,
                HostSourceType::Pincher,
                HostFreshness::Fresh,
                bound_payload,
            )?;
            loop_state
                .chat_history
                .push(ChatMessage::system(orientation));
        }

        let clean = redact_secrets(message);
        loop_state
            .chat_history
            .push(ChatMessage::user(clean.clone()));
        detail.messages.push(ConversationMessage {
            message_id: format!("msg_{}", ulid::Ulid::new().to_string().to_lowercase()),
            role: "user".to_string(),
            content: clean,
            timestamp: Utc::now(),
            tool_name: None,
            tool_call_id: None,
        });

        if loop_state.request_mode != RequestMode::ReadOnly {
            if let Err((code, reason)) =
                verify_effective_backend_parity(&repo_root, RepoBackendClassification::Local)
            {
                return Err(RuntimeActionError::conflict(code, reason).into());
            }
            self.ensure_worktree_for_resume(&repo_root, &mut detail)?;
            if loop_state.expected_base.is_some() || !loop_state.path_scope.is_empty() {
                if let (Some(wt_str), Some(tid)) = (
                    detail.summary.worktree_path.as_deref(),
                    detail.summary.todo_id.as_deref(),
                ) {
                    if let Err((code, reason)) = self.kernel.verify_admitted_boundary(
                        &repo_root,
                        Path::new(wt_str),
                        tid,
                        loop_state.expected_base.as_deref(),
                        &loop_state.path_scope,
                    ) {
                        return Err(RuntimeActionError::conflict(code, reason).into());
                    }
                } else {
                    return Err(RuntimeActionError::conflict(
                        "PRECONDITION_UNVERIFIABLE",
                        "PRECONDITION_UNVERIFIABLE: missing worktree or task custody for bounded intent continuation",
                    )
                    .into());
                }
            }
        }
        self.transition_state(
            &repo_root,
            &mut detail,
            &mut loop_state,
            HostRunState::Active,
            HostSourceType::Pincher,
        )?;
        let mode_str = loop_state.request_mode.as_str().to_string();
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::RUN_RESUMED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({
                "trigger": "user_message",
                "request_mode": mode_str,
            }),
        )?;
        self.persist_state(&repo_root, &detail, &loop_state)?;

        self.execute_turns(&repo_root, detail, loop_state, writer)
            .await
    }

    /// Cooperatively interrupt the current owner. No parallel snapshot writer
    /// is started while an effect or final checkpoint is in flight.
    pub fn cancel_run(&self, repo_path: &Path, run_id: &str) -> Result<RunDetail> {
        self.interrupt_run(repo_path, run_id, Interrupt::Cancel, None)
    }

    fn interrupt_run(
        &self,
        repo_path: &Path,
        run_id: &str,
        request: Interrupt,
        subject_rev: Option<String>,
    ) -> Result<RunDetail> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        // Validate the target before signaling any worker. Re-read the
        // observation after obtaining ownership to use the latest checkpoint.
        let load = || -> Result<RunDetail> {
            let detail = self
                .load_and_reconcile_detail(&repo_root, run_id)?
                .ok_or_else(|| {
                    RuntimeActionError::not_found(
                        "RUN_NOT_FOUND",
                        format!("run `{run_id}` not found"),
                    )
                })?;
            if let Some(ref supplied) = subject_rev
                && !supplied.trim().is_empty()
                && let Some(ref current) = detail.summary.head_sha
                && supplied.trim() != current
            {
                return Err(RuntimeActionError::conflict(
                    "PAUSE_STALE_REVISION",
                    format!(
                        "pause subject_rev `{supplied}` does not match current HEAD `{current}`"
                    ),
                )
                .into());
            }
            if matches!(request, Interrupt::Pause(_))
                && matches!(
                    detail.summary.state,
                    HostRunState::Ready | HostRunState::Failed | HostRunState::HandedOff
                )
            {
                return Err(RuntimeActionError::conflict(
                    "RUN_NOT_PAUSABLE",
                    format!(
                        "run `{run_id}` is in terminal state `{}` and cannot be paused",
                        detail.summary.state.as_str()
                    ),
                )
                .into());
            }
            Ok(detail)
        };
        load()?;
        let (_writer, meter) = self
            .writers
            .enter(self.writer_path(&repo_root, run_id), Some(request.clone()))?;
        let mut detail = load()?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;
        if let Some((started, mut meter)) = meter {
            let worktree = detail
                .summary
                .worktree_path
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| repo_root.clone());
            meter.wall_clock_ms = MeteredValue::observed(
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
            self.record_meter_receipt(
                &repo_root,
                &worktree,
                &mut detail,
                &mut loop_state,
                &mut meter,
            )?;
        }
        self.apply_interruption(&repo_root, &mut detail, &mut loop_state, request)?;
        self.persist_state(&repo_root, &detail, &loop_state)?;
        Ok(detail)
    }

    fn apply_interruption(
        &self,
        repo_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        request: Interrupt,
    ) -> Result<()> {
        if matches!(
            detail.summary.state,
            HostRunState::Interrupted
                | HostRunState::Ready
                | HostRunState::HandedOff
                | HostRunState::Failed
        ) {
            return Ok(());
        }
        self.transition_state(
            repo_root,
            detail,
            loop_state,
            HostRunState::Interrupted,
            HostSourceType::Pincher,
        )?;
        let (kind, reason, request_id) = match request {
            Interrupt::Pause(id) => (event_types::RUN_PAUSED, "paused", id),
            Interrupt::Cancel => (event_types::RUN_INTERRUPTED, "cancelled", None),
        };
        self.emit(
            repo_root,
            detail,
            loop_state,
            kind,
            HostSourceType::Pincher,
            HostFreshness::Fresh,
            serde_json::json!({
                "reason": reason,
                "request_id": request_id,
                "custody_preserved": true,
                "todo_id": detail.summary.todo_id,
                "branch": detail.summary.branch,
                "head_sha": detail.summary.head_sha,
            }),
        )?;
        self.emit_zero_transcript_handoff(
            repo_root,
            detail,
            loop_state,
            "interrupted",
            Some(reason),
        )
    }

    /// Cooperatively cancel ALL currently executing runs (used on SIGINT/SIGTERM).
    pub fn cancel_all_active(&self) {
        self.writers.cancel_all();
    }

    fn check_not_handed_off(detail: &RunDetail) -> Result<()> {
        if detail.summary.state == HostRunState::HandedOff {
            return Err(RuntimeActionError::conflict(
                "RUN_HANDED_OFF",
                format!(
                    "run `{}` is already handed off and cannot be resumed",
                    detail.summary.run_id
                ),
            )
            .into());
        }
        Ok(())
    }

    fn acquire_writer(&self, repo_root: &Path, run_id: &str) -> Result<Writer> {
        // Unknown runs must not create permanent lock files.
        if !self
            .event_store
            .detail_cache_path(repo_root, run_id)
            .try_exists()?
        {
            return Err(RuntimeActionError::not_found(
                "RUN_NOT_FOUND",
                format!("run `{run_id}` not found"),
            )
            .into());
        }
        self.writers.acquire(self.writer_path(repo_root, run_id))
    }

    fn writer_path(&self, repo_root: &Path, run_id: &str) -> PathBuf {
        self.event_store
            .event_log_path(repo_root, run_id)
            .with_extension("writer.lock")
    }

    /// Revoke a previously discovered tool on an existing run so subsequent live
    /// invocations fail closed (`TOOL_GRANT_REVOKED_AFTER_DISCOVERY`) (#48).
    pub fn revoke_tool_after_discovery(
        &self,
        repo_path: &Path,
        run_id: &str,
        tool_name: &str,
        reason: &str,
    ) -> Result<RunDetail> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let _writer = self.acquire_writer(&repo_root, run_id)?;
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| {
                anyhow::Error::new(RuntimeActionError::not_found(
                    "RUN_NOT_FOUND",
                    format!("run `{run_id}` not found"),
                ))
            })?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;
        self.require_process_claim(&repo_root, &detail, &loop_state)?;
        let clean_name = tool_name.trim().to_string();
        if !loop_state
            .revoked_tools
            .iter()
            .any(|t| t.eq_ignore_ascii_case(&clean_name))
        {
            loop_state.revoked_tools.push(clean_name.clone());
        }
        if let Some(ref mut policy) = loop_state.tool_discovery_policy
            && !policy
                .revoked_tools
                .iter()
                .any(|t| t.eq_ignore_ascii_case(&clean_name))
        {
            policy.revoked_tools.push(clean_name.clone());
        }
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::ACTION_DENIED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({
                "code": "TOOL_GRANT_REVOKED_AFTER_DISCOVERY",
                "tool": clean_name,
                "reason": redact_secrets(reason),
                "revocation_recorded": true,
            }),
        )?;
        self.persist_state(&repo_root, &detail, &loop_state)?;
        Ok(detail)
    }

    /// Reconcile an ambiguous/timed-out tool invocation against authoritative state
    /// BEFORE permitting any retry or reuse (#48).
    pub fn reconcile_uncertain_tool_effect(
        &self,
        repo_path: &Path,
        run_id: &str,
        invocation_id: &str,
        reconciliation: ReconciliationStatus,
        observed_effect: Option<ToolActualEffectState>,
        reconciled_by_session: &str,
    ) -> Result<ToolRetryDecision> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let _writer = self.acquire_writer(&repo_root, run_id)?;
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| {
                anyhow::Error::new(RuntimeActionError::not_found(
                    "RUN_NOT_FOUND",
                    format!("run `{run_id}` not found"),
                ))
            })?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;
        self.require_process_claim(&repo_root, &detail, &loop_state)?;
        let live_lease_gen = detail
            .summary
            .todo_id
            .as_deref()
            .and_then(|tid| self.kernel.current_task_lease_generation(&repo_root, tid))
            .or(loop_state.bound_lease_generation);

        let mut ledger = ToolExecutionLedger::new(
            run_id,
            loop_state.attempt_count.max(1),
            loop_state.turn_index,
            live_lease_gen,
            Some(reconciled_by_session.to_string()),
        );
        for receipt in &detail.tool_effect_receipts {
            let ev = crate::host_contract::ToolDeliveryEvent::Dispatched {
                identity: receipt.identity.clone(),
                permission: receipt.permission.clone(),
                attempted: receipt.attempted,
                supersedes_invocation_id: receipt.supersedes_invocation_id.clone(),
                diagnostic: receipt.diagnostic.clone(),
            };
            ledger.apply_event(&ev, &[]);
        }
        let decision = ledger.evaluate_retry_before_reissue(
            invocation_id,
            Some(&reconciliation),
            live_lease_gen,
        );

        let mut matched_scope_key = None;
        for (k, rec) in &loop_state.uncertain_tool_invocations {
            if rec.identity.invocation_id == invocation_id {
                matched_scope_key = Some(k.clone());
                break;
            }
        }

        if let Some(receipt) = detail
            .tool_effect_receipts
            .iter_mut()
            .find(|r| r.identity.invocation_id == invocation_id)
        {
            match &reconciliation {
                ReconciliationStatus::VerifiedApplied { .. } => {
                    if let Some(eff) = observed_effect {
                        receipt.actual_effect = eff;
                    }
                    receipt.observed_outcome = ToolOutcomeStatus::Applied;
                    receipt.reconciliation_required = false;
                    receipt.blind_retry_authorized = false;
                    receipt.diagnostic = Some(format!(
                        "reconciled verified_applied by session `{reconciled_by_session}`"
                    ));
                    if let Some(key) = matched_scope_key {
                        loop_state.uncertain_tool_invocations.remove(&key);
                    }
                }
                ReconciliationStatus::VerifiedNotApplied => {
                    receipt.actual_effect = ToolActualEffectState::NotAppliedVerified;
                    receipt.reconciliation_required = false;
                    receipt.blind_retry_authorized = false;
                    receipt.diagnostic = Some(format!(
                        "reconciled verified_not_applied by session `{reconciled_by_session}`"
                    ));
                    if let Some(key) = matched_scope_key {
                        loop_state.uncertain_tool_invocations.remove(&key);
                    }
                }
                ReconciliationStatus::StillUncertain { reason } => {
                    receipt.actual_effect = ToolActualEffectState::Uncertain {
                        reason: redact_secrets(reason),
                    };
                    receipt.observed_outcome = ToolOutcomeStatus::Unknown;
                    receipt.reconciliation_required = true;
                    receipt.blind_retry_authorized = false;
                    receipt.diagnostic = Some(redact_secrets(reason));
                }
                ReconciliationStatus::NotRequired => {
                    receipt.reconciliation_required = false;
                }
            }
            receipt.sanitize_with_secrets(&[]);
            let updated_clone = receipt.clone();
            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::TOOL_FINISHED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({
                    "tool": updated_clone.identity.tool_name,
                    "tool_call_id": updated_clone.identity.tool_call_id,
                    "invocation_id": updated_clone.identity.invocation_id,
                    "reconciled": true,
                    "tool_effect_receipt": updated_clone,
                }),
            )?;
        }
        self.persist_state(&repo_root, &detail, &loop_state)?;
        Ok(decision)
    }

    /// Reconstruct deterministic tool execution state purely from the persisted
    /// `pincher.host.v1` JSONL event stream without transferring credentials or raw transcripts (#48).
    pub fn reconstruct_tool_state(
        &self,
        repo_path: &Path,
        run_id: &str,
        extra_secrets: &[&str],
    ) -> Result<ToolExecutionLedgerSnapshot> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let events = self.event_store.read_events(&repo_root, run_id, None)?;
        Ok(reconstruct_tool_ledger_from_events(&events, extra_secrets))
    }

    /// Resume an interrupted or persisted run, reconstructing state from
    /// non-authoritative logs + authoritative Decapod custody and re-ensuring
    /// the isolated worktree if needed.
    pub async fn resume_run(
        &self,
        repo_path: &Path,
        run_id: &str,
        optional_message: Option<&str>,
    ) -> Result<RunDetail> {
        self.resume_run_with_options(repo_path, run_id, optional_message, None, None)
            .await
    }

    pub async fn resume_run_with_options(
        &self,
        repo_path: &Path,
        run_id: &str,
        optional_message: Option<&str>,
        request_mode: Option<RequestMode>,
        selection_context: Option<SelectionContext>,
    ) -> Result<RunDetail> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let writer = self.acquire_writer(&repo_root, run_id)?;
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| {
                anyhow::Error::new(RuntimeActionError::not_found(
                    "RUN_NOT_FOUND",
                    format!("run `{run_id}` not found"),
                ))
            })?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;

        // Fail closed: quarantined poison work cannot resume without root-cause repair (#8).
        if let Some(poison_reason) = &loop_state.poisoned_reason {
            return Err(RuntimeActionError::conflict(
                "RUN_POISONED",
                format!(
                    "run `{run_id}` is quarantined as poison work ({poison_reason}); original_error={}",
                    loop_state.original_error.as_deref().unwrap_or("unknown")
                ),
            )
            .into());
        }

        // Fail closed: restarting with the same exhausted turn allowance must NOT
        // grant a fresh budget, trigger an implicit retry, or repeat edits (#100).
        if detail.summary.disposition.as_deref() == Some("turn_limit_reached")
            && loop_state.turns_consumed >= loop_state.max_turns
        {
            return Err(RuntimeActionError::conflict(
                "TURN_LIMIT_EXHAUSTED",
                format!(
                    "run `{run_id}` reached its authorized turn allowance ({}/{}); authorize additional turns via continue_run_with_additional_turns before resuming",
                    loop_state.turns_consumed, loop_state.max_turns
                ),
            )
            .into());
        }

        Self::check_not_handed_off(&detail)?;
        self.require_process_claim(&repo_root, &detail, &loop_state)?;

        // When resuming with an explicit follow-up message on a governed run, still enforce
        // context renewal / stale worktree HEAD rejection before delegating to send_message!
        if let Some(msg) = optional_message {
            let effective_mode = request_mode.unwrap_or(loop_state.request_mode);
            if effective_mode == RequestMode::GovernedChange
                && let Some(wt) = detail.summary.worktree_path.as_deref()
            {
                let live_base_sha = self
                    .kernel
                    .resolve_accepted_base(&repo_root)
                    .ok()
                    .map(|(_, sha)| sha);
                let live_wt_head = git_rev_parse_head(Path::new(wt)).ok();
                let verified_refs: Vec<String> = detail
                    .proofs
                    .iter()
                    .filter(|p| {
                        p.verified
                            && p.proof_applicability == ProofApplicability::Current
                            && live_wt_head
                                .as_deref()
                                .is_some_and(|h| p.candidate_sha.eq_ignore_ascii_case(h))
                    })
                    .flat_map(|p| p.evidence_refs.iter().cloned())
                    .collect();
                let renewal = reconcile_context_renewal_with_sdlc(
                    format!("ren_{}", ulid::Ulid::new().to_string().to_lowercase()),
                    "resume_with_message_reconciliation",
                    detail.summary.todo_id.clone(),
                    loop_state.expected_base.as_deref(),
                    live_base_sha.as_deref(),
                    loop_state
                        .last_known_head_sha
                        .as_deref()
                        .or(detail.summary.head_sha.as_deref()),
                    live_wt_head.as_deref(),
                    loop_state.path_scope.clone(),
                    Vec::new(),
                    verified_refs,
                    loop_state.completed_tool_calls.len(),
                    Some(detail.summary.repo_path.as_str()),
                    &loop_state.sdlc_observations,
                    None,
                    Utc::now(),
                );
                let renewal_freshness = if renewal.stale_context_rejected {
                    HostFreshness::Stale
                } else {
                    HostFreshness::Fresh
                };
                let renewal_payload = serde_json::to_value(&renewal).unwrap_or_default();
                self.emit(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    event_types::CONTEXT_RENEWED,
                    HostSourceType::Decapod,
                    renewal_freshness,
                    renewal_payload,
                )?;
                if renewal.stale_context_rejected {
                    let stale_msg = renewal.stale_reason.unwrap_or_else(|| {
                        "STALE_CONTEXT_REJECTED: worktree or base revision drifted".to_string()
                    });
                    detail.summary.freshness = HostFreshness::Stale;
                    detail.summary.error_message = Some(stale_msg.clone());
                    let _ = self.persist_state(&repo_root, &detail, &loop_state);
                    return Err(
                        RuntimeActionError::conflict("STALE_CONTEXT_REJECTED", stale_msg).into(),
                    );
                }
                self.persist_state(&repo_root, &detail, &loop_state)?;
            }
            // Preserve the same writer from context renewal through inference.
            return self
                .send_owned_message(
                    repo_root,
                    run_id,
                    writer,
                    FollowUp {
                        message: msg,
                        request_mode,
                        selection_context,
                        comparison_context: None,
                    },
                )
                .await;
        }

        // Fail closed: blocked approval can resume ONLY after Decapod/decision consumption records the required approval (#8).
        if !detail.pending_decisions.is_empty()
            || detail.summary.state == HostRunState::AwaitingApproval
        {
            let decision_ids: Vec<&str> = detail
                .pending_decisions
                .iter()
                .map(|d| d.decision_id.as_str())
                .collect();
            return Err(RuntimeActionError::conflict(
                "APPROVAL_REQUIRED",
                format!(
                    "run `{run_id}` has unresolved approval gate(s) [{}]; submit verified approval via decide before resuming",
                    decision_ids.join(", ")
                ),
            )
            .into());
        }

        // Fail closed: verify effective backend parity BEFORE querying local SQLite
        // task lease custody so a hosted/malformed config transition surfaces
        // `BACKEND_CONFIGURATION_MISMATCH` rather than misreporting lease absence (#32, #56).
        if loop_state.request_mode != RequestMode::ReadOnly
            && let Err((code, reason)) =
                verify_effective_backend_parity(&repo_root, RepoBackendClassification::Local)
        {
            return Err(RuntimeActionError::conflict(code, reason).into());
        }

        // Fail closed: competing session displaced this run's task custody or
        // advanced its lease generation (#28).
        if loop_state.request_mode != RequestMode::ReadOnly
            && let Some(ref tid) = detail.summary.todo_id
        {
            let displaced_by_owner = detail
                .summary
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("COMPETING_SESSION_CONFLICT"));
            let live_gen = self.kernel.current_task_lease_generation(&repo_root, tid);
            let displaced_by_gen = match (loop_state.bound_lease_generation, live_gen) {
                (Some(bound), Some(live)) => live != bound,
                (Some(_), None) => true,
                _ => false,
            };
            if displaced_by_owner || displaced_by_gen {
                detail.summary.outcome_state = Some(AutonomousOutcomeState::Uncertain);
                detail.summary.disposition = Some("competing_session_conflict".to_string());
                let reason = detail.summary.error_message.clone().unwrap_or_else(|| {
                    format!(
                        "COMPETING_SESSION_CONFLICT: task `{tid}` custody or lease generation changed while run `{run_id}` was inactive"
                    )
                });
                detail.summary.error_message = Some(reason.clone());
                let _ = self.persist_state(&repo_root, &detail, &loop_state);
                return Err(
                    RuntimeActionError::conflict("COMPETING_SESSION_CONFLICT", reason).into(),
                );
            }
        }

        if let Some(mode) = request_mode {
            if mode == RequestMode::GovernedChange
                && detail.summary.request_mode == RequestMode::ReadOnly
                && (detail.summary.todo_id.is_none() || detail.summary.worktree_path.is_none())
            {
                return Err(anyhow!(
                    "READ_ONLY_ESCALATION_DENIED: start a new governed_change run to acquire Decapod custody and an isolated worktree"
                ));
            }
            loop_state.request_mode = mode;
            detail.summary.request_mode = mode;
        }
        if let Some(ctx) = selection_context
            && loop_state.comparison_context.is_none()
        {
            detail.summary.selection_context = Some(ctx.clone());
            loop_state.selection_context = Some(ctx.clone());
            loop_state
                .chat_history
                .push(ChatMessage::system(ctx.to_bounded_orientation_text()));
        }

        if loop_state.request_mode != RequestMode::ReadOnly {
            if let Err((code, reason)) =
                verify_effective_backend_parity(&repo_root, RepoBackendClassification::Local)
            {
                return Err(RuntimeActionError::conflict(code, reason).into());
            }
            self.ensure_worktree_for_resume(&repo_root, &mut detail)?;

            // Verify explicit bounded intent preconditions (#31) first so BASE_MISMATCH
            // is preserved when accepted base advanced past expected_base.
            if loop_state.expected_base.is_some() || !loop_state.path_scope.is_empty() {
                if let (Some(wt_str), Some(tid)) = (
                    detail.summary.worktree_path.as_deref(),
                    detail.summary.todo_id.as_deref(),
                ) {
                    if let Err((code, reason)) = self.kernel.verify_admitted_boundary(
                        &repo_root,
                        Path::new(wt_str),
                        tid,
                        loop_state.expected_base.as_deref(),
                        &loop_state.path_scope,
                    ) {
                        return Err(RuntimeActionError::conflict(code, reason).into());
                    }
                } else {
                    return Err(RuntimeActionError::conflict(
                        "PRECONDITION_UNVERIFIABLE",
                        "PRECONDITION_UNVERIFIABLE: missing worktree or task custody for bounded intent continuation",
                    )
                    .into());
                }
            }

            // Reconcile bounded context renewal against live custody and revisions (#33).
            let live_base_sha = self
                .kernel
                .resolve_accepted_base(&repo_root)
                .ok()
                .map(|(_, sha)| sha);
            let live_wt_head = detail
                .summary
                .worktree_path
                .as_deref()
                .and_then(|p| git_rev_parse_head(Path::new(p)).ok());
            let mut verified_refs = Vec::new();
            for p in &detail.proofs {
                if p.verified
                    && p.proof_applicability == ProofApplicability::Current
                    && live_wt_head
                        .as_deref()
                        .is_some_and(|h| p.candidate_sha.eq_ignore_ascii_case(h))
                {
                    verified_refs.extend(p.evidence_refs.iter().cloned());
                }
            }
            let renewal = reconcile_context_renewal_with_sdlc(
                format!("ren_{}", ulid::Ulid::new().to_string().to_lowercase()),
                "resume_reconciliation",
                detail.summary.todo_id.clone(),
                loop_state.expected_base.as_deref(),
                live_base_sha.as_deref(),
                loop_state
                    .last_known_head_sha
                    .as_deref()
                    .or(detail.summary.head_sha.as_deref()),
                live_wt_head.as_deref(),
                loop_state.path_scope.clone(),
                Vec::new(),
                verified_refs,
                loop_state.completed_tool_calls.len(),
                Some(detail.summary.repo_path.as_str()),
                &loop_state.sdlc_observations,
                None,
                Utc::now(),
            );
            let renewal_freshness = if renewal.stale_context_rejected {
                HostFreshness::Stale
            } else {
                HostFreshness::Fresh
            };
            let renewal_payload = serde_json::to_value(&renewal).unwrap_or_default();
            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::CONTEXT_RENEWED,
                HostSourceType::Decapod,
                renewal_freshness,
                renewal_payload,
            )?;
            if renewal.stale_context_rejected {
                let stale_msg = renewal.stale_reason.unwrap_or_else(|| {
                    "STALE_CONTEXT_REJECTED: worktree or base revision drifted".to_string()
                });
                detail.summary.freshness = HostFreshness::Stale;
                detail.summary.error_message = Some(stale_msg.clone());
                let _ = self.persist_state(&repo_root, &detail, &loop_state);
                return Err(
                    RuntimeActionError::conflict("STALE_CONTEXT_REJECTED", stale_msg).into(),
                );
            }
        }
        self.transition_state(
            &repo_root,
            &mut detail,
            &mut loop_state,
            HostRunState::Active,
            HostSourceType::Decapod,
        )?;
        let resume_payload = serde_json::json!({
            "trigger": "resume",
            "worktree_path": detail.summary.worktree_path,
            "branch": detail.summary.branch,
            "request_mode": loop_state.request_mode.as_str(),
        });
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::RUN_RESUMED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            resume_payload,
        )?;
        self.persist_state(&repo_root, &detail, &loop_state)?;

        self.execute_turns(&repo_root, detail, loop_state, writer)
            .await
    }

    /// Authorize additional turn allowance for a run that stopped at
    /// `turn_limit_reached`, revalidating custody ownership and current
    /// worktree/base revisions before continuing only the unfinished work (#100).
    pub async fn continue_run_with_additional_turns(
        &self,
        repo_path: &Path,
        run_id: &str,
        additional_turns: usize,
    ) -> Result<RunDetail> {
        if additional_turns == 0 {
            return Err(RuntimeActionError::bad_request(
                "INVALID_TURN_ALLOWANCE",
                "additional_turns must be >= 1 to authorize continuation",
            )
            .into());
        }

        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let writer = self.acquire_writer(&repo_root, run_id)?;
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| {
                anyhow::Error::new(RuntimeActionError::not_found(
                    "RUN_NOT_FOUND",
                    format!("run `{run_id}` not found"),
                ))
            })?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;

        // Fail closed: quarantined poison work cannot continue without root-cause repair (#8).
        if let Some(poison_reason) = &loop_state.poisoned_reason {
            return Err(RuntimeActionError::conflict(
                "RUN_POISONED",
                format!(
                    "run `{run_id}` is quarantined as poison work ({poison_reason}); original_error={}",
                    loop_state.original_error.as_deref().unwrap_or("unknown")
                ),
            )
            .into());
        }

        if !detail.pending_decisions.is_empty()
            || detail.summary.state == HostRunState::AwaitingApproval
        {
            let decision_ids: Vec<&str> = detail
                .pending_decisions
                .iter()
                .map(|d| d.decision_id.as_str())
                .collect();
            return Err(RuntimeActionError::conflict(
                "APPROVAL_REQUIRED",
                format!(
                    "run `{run_id}` has unresolved approval gate(s) [{}]; submit verified approval via decide before continuing",
                    decision_ids.join(", ")
                ),
            )
            .into());
        }

        if detail.summary.state == HostRunState::HandedOff {
            return Err(RuntimeActionError::conflict(
                "RUN_HANDED_OFF",
                format!("run `{run_id}` is already handed off and cannot be continued"),
            )
            .into());
        }

        self.require_process_claim(&repo_root, &detail, &loop_state)?;
        // Revalidate backend parity, task ownership / lease generation, worktree,
        // admitted boundary, and current revision BEFORE authorizing additional turns.
        if loop_state.request_mode != RequestMode::ReadOnly {
            if let Err((code, reason)) =
                verify_effective_backend_parity(&repo_root, RepoBackendClassification::Local)
            {
                return Err(RuntimeActionError::conflict(code, reason).into());
            }

            if let Some(ref tid) = detail.summary.todo_id {
                let displaced_by_owner = detail
                    .summary
                    .error_message
                    .as_deref()
                    .is_some_and(|m| m.contains("COMPETING_SESSION_CONFLICT"));
                let live_gen = self.kernel.current_task_lease_generation(&repo_root, tid);
                let displaced_by_gen = match (loop_state.bound_lease_generation, live_gen) {
                    (Some(bound), Some(live)) => live != bound,
                    (Some(_), None) => true,
                    _ => false,
                };
                if displaced_by_owner || displaced_by_gen {
                    detail.summary.outcome_state = Some(AutonomousOutcomeState::Uncertain);
                    detail.summary.disposition = Some("competing_session_conflict".to_string());
                    let reason = detail.summary.error_message.clone().unwrap_or_else(|| {
                        format!(
                            "COMPETING_SESSION_CONFLICT: task `{tid}` custody or lease generation changed while run `{run_id}` was paused at turn limit"
                        )
                    });
                    detail.summary.error_message = Some(reason.clone());
                    let _ = self.persist_state(&repo_root, &detail, &loop_state);
                    return Err(
                        RuntimeActionError::conflict("COMPETING_SESSION_CONFLICT", reason).into(),
                    );
                }
            }

            self.ensure_worktree_for_resume(&repo_root, &mut detail)?;

            if loop_state.expected_base.is_some() || !loop_state.path_scope.is_empty() {
                if let (Some(wt_str), Some(tid)) = (
                    detail.summary.worktree_path.as_deref(),
                    detail.summary.todo_id.as_deref(),
                ) {
                    if let Err((code, reason)) = self.kernel.verify_admitted_boundary(
                        &repo_root,
                        Path::new(wt_str),
                        tid,
                        loop_state.expected_base.as_deref(),
                        &loop_state.path_scope,
                    ) {
                        return Err(RuntimeActionError::conflict(code, reason).into());
                    }
                } else {
                    return Err(RuntimeActionError::conflict(
                        "PRECONDITION_UNVERIFIABLE",
                        "PRECONDITION_UNVERIFIABLE: missing worktree or task custody for bounded intent continuation",
                    )
                    .into());
                }
            }

            let live_base_sha = self
                .kernel
                .resolve_accepted_base(&repo_root)
                .ok()
                .map(|(_, sha)| sha);
            let live_wt_head = detail
                .summary
                .worktree_path
                .as_deref()
                .and_then(|p| git_rev_parse_head(Path::new(p)).ok());
            let mut verified_refs = Vec::new();
            for p in &detail.proofs {
                if p.verified
                    && p.proof_applicability == ProofApplicability::Current
                    && live_wt_head
                        .as_deref()
                        .is_some_and(|h| p.candidate_sha.eq_ignore_ascii_case(h))
                {
                    verified_refs.extend(p.evidence_refs.iter().cloned());
                }
            }
            let renewal = reconcile_context_renewal_with_sdlc(
                format!("ren_{}", ulid::Ulid::new().to_string().to_lowercase()),
                "authorized_turn_continuation_reconciliation",
                detail.summary.todo_id.clone(),
                loop_state.expected_base.as_deref(),
                live_base_sha.as_deref(),
                loop_state
                    .last_known_head_sha
                    .as_deref()
                    .or(detail.summary.head_sha.as_deref()),
                live_wt_head.as_deref(),
                loop_state.path_scope.clone(),
                Vec::new(),
                verified_refs,
                loop_state.completed_tool_calls.len(),
                Some(detail.summary.repo_path.as_str()),
                &loop_state.sdlc_observations,
                None,
                Utc::now(),
            );
            let renewal_freshness = if renewal.stale_context_rejected {
                HostFreshness::Stale
            } else {
                HostFreshness::Fresh
            };
            let renewal_payload = serde_json::to_value(&renewal).unwrap_or_default();
            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::CONTEXT_RENEWED,
                HostSourceType::Decapod,
                renewal_freshness,
                renewal_payload,
            )?;
            if renewal.stale_context_rejected {
                let stale_msg = renewal.stale_reason.unwrap_or_else(|| {
                    "STALE_CONTEXT_REJECTED: worktree or base revision drifted".to_string()
                });
                detail.summary.freshness = HostFreshness::Stale;
                detail.summary.error_message = Some(stale_msg.clone());
                let _ = self.persist_state(&repo_root, &detail, &loop_state);
                return Err(
                    RuntimeActionError::conflict("STALE_CONTEXT_REJECTED", stale_msg).into(),
                );
            }
        }

        loop_state.max_turns = loop_state.max_turns.saturating_add(additional_turns);
        loop_state.attempt_count = loop_state.attempt_count.saturating_add(1);
        detail.summary.disposition = None;
        detail.summary.error_message = None;
        detail.summary.outcome_state = Some(AutonomousOutcomeState::Pending);

        self.transition_state(
            &repo_root,
            &mut detail,
            &mut loop_state,
            HostRunState::Active,
            HostSourceType::Decapod,
        )?;
        let resume_payload = serde_json::json!({
            "trigger": "authorized_turn_continuation",
            "additional_turns": additional_turns,
            "turns_consumed": loop_state.turns_consumed,
            "authorized_max_turns": loop_state.max_turns,
            "worktree_path": detail.summary.worktree_path,
            "branch": detail.summary.branch,
            "request_mode": loop_state.request_mode.as_str(),
        });
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::RUN_RESUMED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            resume_payload,
        )?;
        self.persist_state(&repo_root, &detail, &loop_state)?;

        self.execute_turns(&repo_root, detail, loop_state, writer)
            .await
    }

    /// Build a portfolio-wide deduplicated attention & decision inbox across all
    /// provided repositories, grouped by canonical decision/attention ID.
    pub fn build_inbox(&self, repos: &[PathBuf]) -> Result<InboxResponse> {
        let mut grouped: BTreeMap<String, InboxItem> = BTreeMap::new();
        let mut scanned = 0usize;

        for raw_repo in repos {
            let Ok(repo_root) = fs::canonicalize(raw_repo) else {
                let key = format!("unavailable:repo:{}", raw_repo.display());
                grouped.entry(key.clone()).or_insert_with(|| InboxItem {
                    item_id: key,
                    decision_id: None,
                    category: InboxCategory::UnavailableSource,
                    repo_path: raw_repo.to_string_lossy().to_string(),
                    run_id: String::new(),
                    todo_id: None,
                    branch: None,
                    title: "Repository unavailable".to_string(),
                    summary: format!("Repository path {} is inaccessible", raw_repo.display()),
                    authority_status: AuthorityStatus::Unverified,
                    proof_applicability: ProofApplicability::Unavailable,
                    freshness: HostFreshness::Unavailable,
                    source_type: HostSourceType::Pincher,
                    options: Vec::new(),
                    related_run_ids: Vec::new(),
                    created_at: Utc::now(),
                    receipt: None,
                });
                continue;
            };
            scanned += 1;

            let run_ids = self
                .event_store
                .list_run_ids(&repo_root)
                .unwrap_or_default();
            for run_id in run_ids {
                let Ok(Some(detail)) = self.load_and_reconcile_detail(&repo_root, &run_id) else {
                    continue;
                };
                let summary = &detail.summary;

                // 1. Human decisions required (grouped & deduplicated by canonical decision_id).
                for decision in &detail.pending_decisions {
                    if decision.resolved {
                        continue;
                    }
                    let key = format!("decision:{}", decision.decision_id);
                    grouped
                        .entry(key.clone())
                        .and_modify(|existing| {
                            if !existing.related_run_ids.contains(&summary.run_id) {
                                existing.related_run_ids.push(summary.run_id.clone());
                            }
                        })
                        .or_insert_with(|| InboxItem {
                            item_id: key,
                            decision_id: Some(decision.decision_id.clone()),
                            category: InboxCategory::HumanDecisionRequired,
                            repo_path: summary.repo_path.clone(),
                            run_id: summary.run_id.clone(),
                            todo_id: summary.todo_id.clone(),
                            branch: summary.branch.clone(),
                            title: decision.title.clone(),
                            summary: decision.rationale.clone(),
                            authority_status: summary.authority_status,
                            proof_applicability: summary.proof_applicability,
                            freshness: summary.freshness,
                            source_type: HostSourceType::Decapod,
                            options: decision.options.clone(),
                            related_run_ids: vec![summary.run_id.clone()],
                            created_at: decision.requested_at,
                            receipt: detail
                                .decision_receipts
                                .iter()
                                .rev()
                                .find(|r| r.decision_id == decision.decision_id)
                                .cloned(),
                        });
                }

                // 2. Unavailable source.
                if summary.freshness == HostFreshness::Unavailable
                    || summary.proof_applicability == ProofApplicability::Unavailable
                {
                    let key = format!("unavailable:{}", summary.run_id);
                    grouped.entry(key.clone()).or_insert_with(|| InboxItem {
                        item_id: key,
                        decision_id: None,
                        category: InboxCategory::UnavailableSource,
                        repo_path: summary.repo_path.clone(),
                        run_id: summary.run_id.clone(),
                        todo_id: summary.todo_id.clone(),
                        branch: summary.branch.clone(),
                        title: format!("Source unavailable for {}", summary.run_id),
                        summary: summary
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "Decapod store or worktree unavailable".to_string()),
                        authority_status: summary.authority_status,
                        proof_applicability: summary.proof_applicability,
                        freshness: summary.freshness,
                        source_type: summary.source_type,
                        options: Vec::new(),
                        related_run_ids: vec![summary.run_id.clone()],
                        created_at: summary.updated_at,
                        receipt: None,
                    });
                    continue;
                }

                // 3. Stale or historical evidence.
                if summary.authority_status == AuthorityStatus::Historical
                    || matches!(
                        summary.proof_applicability,
                        ProofApplicability::Historical | ProofApplicability::Stale
                    )
                {
                    let key = format!("stale:{}", summary.run_id);
                    grouped.entry(key.clone()).or_insert_with(|| InboxItem {
                        item_id: key,
                        decision_id: None,
                        category: InboxCategory::StaleEvidence,
                        repo_path: summary.repo_path.clone(),
                        run_id: summary.run_id.clone(),
                        todo_id: summary.todo_id.clone(),
                        branch: summary.branch.clone(),
                        title: format!("Stale or historical proof on {}", summary.run_id),
                        summary: summary.error_message.clone().unwrap_or_else(|| {
                            "Repository HEAD or working tree changed since canonical Decapod validation receipt"
                                .to_string()
                        }),
                        authority_status: summary.authority_status,
                        proof_applicability: summary.proof_applicability,
                        freshness: summary.freshness,
                        source_type: HostSourceType::Decapod,
                        options: Vec::new(),
                        related_run_ids: vec![summary.run_id.clone()],
                        created_at: summary.updated_at,
                        receipt: None,
                    });
                }

                // 4. Automated remediation needed (failed validation or failed run).
                if summary.authority_status == AuthorityStatus::Failed
                    || summary.state == HostRunState::Failed
                    || summary.validation_passed == Some(false)
                {
                    let key = format!("remediation:{}", summary.run_id);
                    let latest_failure = detail
                        .validations
                        .last()
                        .and_then(|v| v.failures.first().cloned())
                        .or_else(|| summary.error_message.clone())
                        .unwrap_or_else(|| "Validation failed; remediation required".to_string());
                    grouped.entry(key.clone()).or_insert_with(|| InboxItem {
                        item_id: key,
                        decision_id: None,
                        category: InboxCategory::AutomatedRemediation,
                        repo_path: summary.repo_path.clone(),
                        run_id: summary.run_id.clone(),
                        todo_id: summary.todo_id.clone(),
                        branch: summary.branch.clone(),
                        title: format!("Validation/remediation needed for {}", summary.run_id),
                        summary: latest_failure,
                        authority_status: summary.authority_status,
                        proof_applicability: summary.proof_applicability,
                        freshness: summary.freshness,
                        source_type: HostSourceType::Decapod,
                        options: Vec::new(),
                        related_run_ids: vec![summary.run_id.clone()],
                        created_at: summary.updated_at,
                        receipt: None,
                    });
                }

                // 5. Advisory (blocked without pending decision, or denied actions recorded).
                if (summary.authority_status == AuthorityStatus::Blocked
                    && summary.pending_decisions == 0)
                    || summary.denied_actions > 0
                {
                    let key = format!("advisory:{}", summary.run_id);
                    let reason = detail
                        .denied_actions
                        .last()
                        .map(|d| format!("{}: {}", d.code, d.reason))
                        .or_else(|| summary.error_message.clone())
                        .unwrap_or_else(|| "Run blocked or had denied actions".to_string());
                    grouped.entry(key.clone()).or_insert_with(|| InboxItem {
                        item_id: key,
                        decision_id: None,
                        category: InboxCategory::Advisory,
                        repo_path: summary.repo_path.clone(),
                        run_id: summary.run_id.clone(),
                        todo_id: summary.todo_id.clone(),
                        branch: summary.branch.clone(),
                        title: format!("Governance advisory on {}", summary.run_id),
                        summary: reason,
                        authority_status: summary.authority_status,
                        proof_applicability: summary.proof_applicability,
                        freshness: summary.freshness,
                        source_type: HostSourceType::Decapod,
                        options: Vec::new(),
                        related_run_ids: vec![summary.run_id.clone()],
                        created_at: summary.updated_at,
                        receipt: detail.decision_receipts.last().cloned(),
                    });
                }
            }
        }

        let mut items: Vec<InboxItem> = grouped.into_values().collect();
        items.sort_by(|a, b| {
            let rank = |c: InboxCategory| match c {
                InboxCategory::HumanDecisionRequired => 0u8,
                InboxCategory::UnavailableSource => 1,
                InboxCategory::StaleEvidence => 2,
                InboxCategory::AutomatedRemediation => 3,
                InboxCategory::Advisory => 4,
            };
            rank(a.category)
                .cmp(&rank(b.category))
                .then_with(|| b.created_at.cmp(&a.created_at))
                .then_with(|| a.item_id.cmp(&b.item_id))
        });

        Ok(InboxResponse {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            generated_at: Utc::now(),
            repos_scanned: scanned,
            total_items: items.len(),
            items,
        })
    }

    /// List all runs for a repository, reconciled against authoritative Decapod state.
    pub fn list_runs(&self, repo_path: &Path) -> Result<Vec<RunSummary>> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let run_ids = self.event_store.list_run_ids(&repo_root)?;
        let mut summaries = Vec::new();
        for run_id in run_ids {
            if let Ok(Some(detail)) = self.load_and_reconcile_detail(&repo_root, &run_id) {
                summaries.push(detail.summary);
            }
        }
        summaries.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        Ok(summaries)
    }

    /// Get detailed run state reconciled against authoritative Decapod state.
    pub fn get_run_detail(&self, repo_path: &Path, run_id: &str) -> Result<Option<RunDetail>> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        self.load_and_reconcile_detail(&repo_root, run_id)
    }

    pub fn read_events(
        &self,
        repo_path: &Path,
        run_id: &str,
        after_seq: Option<u64>,
    ) -> Result<Vec<HostEvent>> {
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        self.event_store.read_events(&repo_root, run_id, after_seq)
    }

    // -----------------------------------------------------------------------
    // Internal lifecycle methods
    // -----------------------------------------------------------------------

    fn prepare_run(
        &self,
        opts: &StartIntentOptions,
    ) -> Result<(RunDetail, PersistedLoopState, PathBuf, Writer)> {
        let repo_root = fs::canonicalize(&opts.repo_path).with_context(|| {
            format!(
                "repository path does not exist: {}",
                opts.repo_path.display()
            )
        })?;
        let agent_id = opts
            .agent_id
            .clone()
            .unwrap_or_else(|| self.default_agent_id.clone());

        // 0. If caller supplied an existing Decapod todo_id (#37), validate format
        //    and verify the task exists in the repository's elected Decapod backend
        //    BEFORE creating a run or emitting any events (zero silent SQLite fallback).
        let bound_existing_task = if let Some(raw_todo_id) = opts.todo_id.as_deref() {
            let valid_id = validate_decapod_todo_id(raw_todo_id)
                .map_err(|e| anyhow::Error::new(RuntimeActionError::from_todo_binding(&e)))?;
            let existing = self
                .kernel
                .verify_existing_task(&repo_root, &valid_id)
                .map_err(map_todo_binding_err)?;
            if opts.request_mode == RequestMode::GovernedChange
                && matches!(
                    existing.status.trim().to_ascii_lowercase().as_str(),
                    "done" | "completed" | "closed" | "archived"
                )
            {
                return Err(RuntimeActionError::conflict(
                    "TODO_NOT_OPEN",
                    format!(
                        "Decapod todo `{}` has status `{}` and cannot be bound to a new governed run",
                        existing.task_id, existing.status
                    ),
                )
                .into());
            }
            Some(existing)
        } else {
            None
        };
        let initial_todo_id = bound_existing_task.as_ref().map(|t| t.task_id.clone());
        let initial_work_unit_id = initial_todo_id.as_ref().map(|id| format!("wu_{id}"));

        let run_id = format!("run_{}", ulid::Ulid::new().to_string().to_lowercase());
        let writer = self
            .writers
            .acquire(self.writer_path(&repo_root, &run_id))?;
        let intent_id = format!("int_{}", ulid::Ulid::new().to_string().to_lowercase());
        let now = Utc::now();
        let transport = self.kernel.transport().as_str().to_string();
        let provider_status = self.provider.status();
        let effective_model = opts
            .model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| provider_status.model.clone());
        let effective_reasoning = opts
            .reasoning_effort
            .clone()
            .filter(|r| !r.trim().is_empty())
            .or_else(|| provider_status.reasoning_effort.clone());
        let effective_account = opts
            .account
            .clone()
            .filter(|a| !a.trim().is_empty())
            .or_else(|| opts.launch_binding.as_ref().and_then(|b| b.account.clone()))
            .or_else(|| {
                opts.resolved_route
                    .as_ref()
                    .and_then(|r| r.selected.account.clone())
            });
        let inference_binding = RunInferenceBinding {
            provider: provider_status.provider_name.clone(),
            model: effective_model,
            account: effective_account,
            reasoning_effort: effective_reasoning,
            egress_scope: provider_status.egress_scope,
            config_revision: provider_status.config_revision.clone(),
        };

        let initial_usage_posture = opts
            .resolved_route
            .as_ref()
            .map(|r| r.usage_posture.clone())
            .or_else(|| {
                opts.orchestration_envelope
                    .as_ref()
                    .and_then(|e| e.usage_posture.clone())
            });
        let effective_orchestration_route =
            match (opts.resolved_route.clone(), opts.launch_binding.clone()) {
                (Some(mut route), Some(binding)) => {
                    route.launch_binding = Some(binding);
                    Some(route)
                }
                (Some(route), None) => Some(route),
                (None, Some(binding)) => {
                    let mut selected =
                        crate::orchestration::HarnessRoute::new(&binding.harness, &binding.model);
                    selected.account = binding.account.clone();
                    Some(ResolvedRoute {
                        selected,
                        route_source: binding.route_source,
                        orchestrator_policy: crate::orchestration::OrchestratorPolicy::ExplicitOnly,
                        failed_over: false,
                        failover_attempts: Vec::new(),
                        remaining_fallback_chain: Vec::new(),
                        usage_posture: crate::orchestration::UsageBudgetPosture::default(),
                        launch_binding: Some(binding),
                    })
                }
                (None, None) => None,
            };
        let mut detail = RunDetail {
            summary: RunSummary {
                schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
                run_id: run_id.clone(),
                intent_id: intent_id.clone(),
                intent: redact_secrets(&opts.intent),
                state: HostRunState::Created,
                source_type: HostSourceType::Pincher,
                freshness: HostFreshness::Fresh,
                authoritative: false,
                authority_status: AuthorityStatus::Unverified,
                proof_applicability: ProofApplicability::Missing,
                publication_ready: false,
                validation_scope: None,
                kernel_receipt_id: None,
                kernel_receipt_sha256: None,
                repo_path: repo_root.to_string_lossy().to_string(),
                worktree_path: None,
                branch: None,
                head_sha: None,
                candidate_tree_sha: None,
                accepted_base_sha: None,
                expected_base_sha: opts.expected_base.clone(),
                path_scope: Vec::new(),
                boundary_verified: None,
                agent_id: agent_id.clone(),
                todo_id: initial_todo_id.clone(),
                work_unit_id: initial_work_unit_id.clone(),
                transport,
                request_mode: opts.request_mode,
                selection_context: opts.selection_context.clone(),
                comparison_context: opts.comparison_context.clone(),
                inference_binding: Some(inference_binding.clone()),
                active_target: None,
                disposition: None,
                outcome_state: Some(AutonomousOutcomeState::Pending),
                pending_decisions: 0,
                denied_actions: 0,
                validation_passed: None,
                proof_verified: None,
                event_count: 0,
                created_at: now,
                updated_at: now,
                error_message: None,
            },
            messages: vec![ConversationMessage {
                message_id: format!("msg_{}", ulid::Ulid::new().to_string().to_lowercase()),
                role: "user".to_string(),
                content: redact_secrets(&opts.intent),
                timestamp: now,
                tool_name: None,
                tool_call_id: None,
            }],
            pending_decisions: Vec::new(),
            decision_receipts: Vec::new(),
            denied_actions: Vec::new(),
            validations: Vec::new(),
            proofs: Vec::new(),
            modified_files: Vec::new(),
            comparisons: Vec::new(),
            assessments: Vec::new(),
            inquisition_capsule: None,
            handoff_envelopes: Vec::new(),
            resource_meters: Vec::new(),
            tool_guard_audits: Vec::new(),
            tool_effect_receipts: Vec::new(),
            orchestration_route: effective_orchestration_route,
            concise_lifecycle: None,
            usage_posture: initial_usage_posture,
            session_observation: None,
            last_assistant_message: None,
        };
        detail.concise_lifecycle = Some(ConciseLifecycleResponse::from_run_detail(
            &detail,
            detail.orchestration_route.as_ref(),
        ));
        detail.summary.active_target = Some(
            crate::host_contract::DispatchTargetIdentity::from_run_detail(
                &detail,
                None,
                detail.orchestration_route.as_ref(),
            ),
        );

        let mut loop_state = PersistedLoopState {
            chat_history: Vec::new(),
            approved_targets: Vec::new(),
            base_branch: "main".to_string(),
            next_seq: 1,
            max_turns: opts.max_turns.max(1),
            turns_consumed: 0,
            run_project_tests: opts.run_project_tests,
            request_mode: opts.request_mode,
            selection_context: opts.selection_context.clone(),
            comparison_context: opts.comparison_context.clone(),
            comparison_summary_truncated: false,
            deferred_tool_call: None,
            inference_binding: Some(inference_binding.clone()),
            required_egress_scope: opts.required_egress_scope,
            last_validation_fingerprint: None,
            repeated_validation_count: 0,
            completed_tool_calls: BTreeMap::new(),
            consecutive_provider_failures: 0,
            total_failures: 0,
            original_error: None,
            poisoned_reason: None,
            bound_lease_generation: None,
            expected_base: opts.expected_base.clone(),
            path_scope: Vec::new(),
            boundary_verified: false,
            last_known_head_sha: None,
            cross_repo_preconditions: opts.cross_repo_preconditions.clone(),
            resource_budget_cap: opts.resource_budget_cap.clone(),
            sdlc_observations: Vec::new(),
            rejected_hypotheses: Vec::new(),
            turn_index: 0,
            attempt_count: 1,
            working_state_generation: 0,
            tool_discovery_policy: opts.tool_discovery_policy.clone(),
            discovered_tools: Vec::new(),
            revoked_tools: opts
                .tool_discovery_policy
                .as_ref()
                .map(|p| p.revoked_tools.clone())
                .unwrap_or_default(),
            uncertain_tool_invocations: BTreeMap::new(),
            orchestration_envelope: opts.orchestration_envelope.clone(),
            resolved_route: opts.resolved_route.clone(),
        };

        let intent_payload = serde_json::json!({
            "intent_id": intent_id,
            "repo_path": detail.summary.repo_path,
            "request_mode": opts.request_mode.as_str(),
            "selection_context": opts.selection_context,
            "todo_id": detail.summary.todo_id,
        });
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::INTENT_CREATED,
            HostSourceType::Pincher,
            HostFreshness::Fresh,
            intent_payload,
        )?;

        // 1. MANDATORY PROMPT SAFETY GATE — fail closed BEFORE any inference or mutation!
        let admission = self.kernel.evaluate_prompt(&opts.intent)?;
        if !admission.allowed {
            let reason = if admission.findings.is_empty() {
                format!(
                    "Prompt blocked by Decapod safety gate ({})",
                    admission.status
                )
            } else {
                admission.findings.join("; ")
            };
            detail.denied_actions.push(DeniedActionRecord {
                denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                tool: "prompt_admission".to_string(),
                code: "PROMPT_BLOCKED".to_string(),
                reason: reason.clone(),
                target: None,
                occurred_at: Utc::now(),
                source_type: HostSourceType::Decapod,
            });
            detail.summary.denied_actions = detail.denied_actions.len();
            detail.summary.error_message = Some(reason.clone());
            detail.summary.authoritative = true;
            detail.summary.authority_status = AuthorityStatus::Blocked;
            detail.summary.proof_applicability = ProofApplicability::Denied;
            detail.summary.outcome_state = Some(AutonomousOutcomeState::Denied);
            detail.summary.source_type = HostSourceType::Decapod;

            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::ACTION_DENIED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({
                    "tool": "prompt_admission",
                    "code": "PROMPT_BLOCKED",
                    "reason": reason,
                    "prompt_sha256": admission.prompt_sha256,
                }),
            )?;
            self.transition_state(
                &repo_root,
                &mut detail,
                &mut loop_state,
                HostRunState::Blocked,
                HostSourceType::Decapod,
            )?;
            self.persist_state(&repo_root, &detail, &loop_state)?;
            return Ok((detail, loop_state, repo_root, writer));
        }

        // 1b. Enforce run-bound egress policy BEFORE any inference (#15).
        if opts.required_egress_scope == Some(EgressScope::LocalOnly)
            && inference_binding.egress_scope != EgressScope::LocalOnly
        {
            let reason = format!(
                "LOCAL_ONLY_EGRESS_VIOLATION: refusing to route local_only run to hosted provider `{}` (egress_scope={})",
                inference_binding.provider,
                inference_binding.egress_scope.as_str()
            );
            detail.denied_actions.push(DeniedActionRecord {
                denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                tool: "provider_egress".to_string(),
                code: "LOCAL_ONLY_EGRESS_VIOLATION".to_string(),
                reason: reason.clone(),
                target: Some(inference_binding.provider.clone()),
                occurred_at: Utc::now(),
                source_type: HostSourceType::Decapod,
            });
            detail.summary.denied_actions = detail.denied_actions.len();
            detail.summary.error_message = Some(reason.clone());
            detail.summary.disposition = Some("egress_violation".to_string());
            detail.summary.authoritative = true;
            detail.summary.authority_status = AuthorityStatus::Blocked;
            detail.summary.proof_applicability = ProofApplicability::Denied;
            detail.summary.outcome_state = Some(AutonomousOutcomeState::Denied);
            detail.summary.source_type = HostSourceType::Decapod;
            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::ACTION_DENIED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({
                    "tool": "provider_egress",
                    "code": "LOCAL_ONLY_EGRESS_VIOLATION",
                    "reason": reason,
                    "provider": inference_binding.provider,
                    "egress_scope": inference_binding.egress_scope.as_str(),
                }),
            )?;
            self.transition_state(
                &repo_root,
                &mut detail,
                &mut loop_state,
                HostRunState::Blocked,
                HostSourceType::Decapod,
            )?;
            self.persist_state(&repo_root, &detail, &loop_state)?;
            return Ok((detail, loop_state, repo_root, writer));
        }

        // 1c. Natural-language explicit local repository initialization (#16).
        if let Some(target_path) = detect_natural_language_init_repo(&opts.intent) {
            if opts.request_mode == RequestMode::ReadOnly {
                let reason = format!(
                    "READ_ONLY_INQUIRY_MUTATION_DENIED: refusing local repository initialization for `{}` in strict read_only mode",
                    redact_secrets(&target_path)
                );
                detail.denied_actions.push(DeniedActionRecord {
                    denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                    tool: "init_local_repo".to_string(),
                    code: "READ_ONLY_INQUIRY_MUTATION_DENIED".to_string(),
                    reason: reason.clone(),
                    target: Some(redact_secrets(&target_path)),
                    occurred_at: Utc::now(),
                    source_type: HostSourceType::Decapod,
                });
                detail.summary.denied_actions = detail.denied_actions.len();
                detail.summary.error_message = Some(reason.clone());
                detail.summary.disposition = Some("read_only_denied".to_string());
                detail.summary.authoritative = true;
                detail.summary.authority_status = AuthorityStatus::Blocked;
                detail.summary.proof_applicability = ProofApplicability::Denied;
                detail.summary.source_type = HostSourceType::Decapod;
                self.emit(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    event_types::ACTION_DENIED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "tool": "init_local_repo",
                        "code": "READ_ONLY_INQUIRY_MUTATION_DENIED",
                        "reason": reason,
                        "target": redact_secrets(&target_path),
                    }),
                )?;
                self.transition_state(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    HostRunState::Blocked,
                    HostSourceType::Decapod,
                )?;
                self.persist_state(&repo_root, &detail, &loop_state)?;
                return Ok((detail, loop_state, repo_root, writer));
            }

            let receipt = self.init_local_repo(&target_path, false)?;
            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::REPO_INITIALIZED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({ "receipt": receipt }),
            )?;
            let summary_text = format!(
                "Local Decapod repository initialization `{}` for `{}`: {} (entrypoints: {}, specs: {}). {}",
                receipt.status,
                receipt
                    .canonical_path
                    .as_deref()
                    .unwrap_or(&receipt.requested_path),
                receipt.message,
                receipt.entrypoints_verified.join(", "),
                receipt.specs_verified.len(),
                receipt.external_agent_handoff.guidance,
            );
            detail.last_assistant_message = Some(summary_text.clone());
            detail.messages.push(ConversationMessage {
                message_id: format!("msg_{}", ulid::Ulid::new().to_string().to_lowercase()),
                role: "assistant".to_string(),
                content: summary_text,
                timestamp: Utc::now(),
                tool_name: None,
                tool_call_id: None,
            });
            detail.summary.disposition = Some(receipt.status.clone());
            detail.summary.authoritative = true;
            detail.summary.source_type = HostSourceType::Decapod;
            if receipt.initialized {
                detail.summary.authority_status = AuthorityStatus::Incomplete;
                detail.summary.proof_applicability = ProofApplicability::Missing;
                self.transition_state(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    HostRunState::HandedOff,
                    HostSourceType::Decapod,
                )?;
            } else {
                detail.summary.error_message = Some(receipt.message.clone());
                detail.summary.authority_status = AuthorityStatus::Blocked;
                detail.summary.proof_applicability = ProofApplicability::Denied;
                self.transition_state(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    HostRunState::Blocked,
                    HostSourceType::Decapod,
                )?;
            }
            self.persist_state(&repo_root, &detail, &loop_state)?;
            return Ok((detail, loop_state, repo_root, writer));
        }

        // 1d. Cross-repo input preconditions (#40) — verified fail-closed via Decapod
        //     BEFORE task/worktree creation or inference while keeping repository custody
        //     strictly single-repository. Abstentions and conflicts NEVER default to allow.
        if !opts.cross_repo_preconditions.is_empty() {
            let eval = evaluate_cross_repo_preconditions(&opts.cross_repo_preconditions, |pre| {
                self.kernel
                    .verify_cross_repo_precondition(&repo_root, pre)
                    .map_err(|e| DecapodPortError::Incomplete {
                        operation: "federation.verify_precondition".to_string(),
                        reason: e.to_string(),
                    })
            });
            let eval_freshness = if eval.all_satisfied {
                HostFreshness::Fresh
            } else {
                HostFreshness::Stale
            };
            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::CROSS_REPO_PRECONDITION_EVALUATED,
                HostSourceType::Decapod,
                eval_freshness,
                serde_json::to_value(&eval).unwrap_or_default(),
            )?;
            if !eval.all_satisfied {
                let mut reasons = Vec::new();
                for outcome in &eval.outcomes {
                    match outcome {
                        CrossRepoPreconditionOutcome::Verified { .. } => {}
                        CrossRepoPreconditionOutcome::Conflict {
                            precondition,
                            code,
                            reason,
                            conflicting_refs,
                        } => {
                            reasons.push(format!("{code}: {reason}"));
                            loop_state
                                .rejected_hypotheses
                                .push(RejectedHypothesisRecord {
                                    hypothesis_id: format!(
                                        "hyp_{}",
                                        ulid::Ulid::new().to_string().to_lowercase()
                                    ),
                                    summary: format!(
                                        "Cross-repo precondition conflict on `{}`",
                                        precondition.upstream_repo_id
                                    ),
                                    failure_reason: format!("{code}: {reason}"),
                                    evidence_refs: conflicting_refs.clone(),
                                    recorded_at: Utc::now(),
                                });
                        }
                        CrossRepoPreconditionOutcome::Abstained {
                            precondition,
                            code,
                            reason,
                        }
                        | CrossRepoPreconditionOutcome::Failed {
                            precondition,
                            code,
                            reason,
                        } => {
                            reasons.push(format!("{code}: {reason}"));
                            loop_state
                                .rejected_hypotheses
                                .push(RejectedHypothesisRecord {
                                    hypothesis_id: format!(
                                        "hyp_{}",
                                        ulid::Ulid::new().to_string().to_lowercase()
                                    ),
                                    summary: format!(
                                        "Unsatisfied cross-repo precondition on `{}`",
                                        precondition.upstream_repo_id
                                    ),
                                    failure_reason: format!("{code}: {reason}"),
                                    evidence_refs: vec![precondition.canonical_xrepo_ref()],
                                    recorded_at: Utc::now(),
                                });
                        }
                    }
                }
                let code = if eval.has_conflicts {
                    "CROSS_REPO_PRECONDITION_CONFLICT"
                } else if eval.has_abstentions {
                    "CROSS_REPO_PRECONDITION_ABSTAINED"
                } else {
                    "CROSS_REPO_PRECONDITION_FAILED"
                };
                self.fail_prepare_precondition(
                    &repo_root,
                    &mut detail,
                    &mut loop_state,
                    "cross_repo_precondition",
                    code,
                    &reasons.join("; "),
                    opts.cross_repo_preconditions
                        .first()
                        .map(|p| p.canonical_xrepo_ref()),
                )?;
                return Ok((detail, loop_state, repo_root, writer));
            }
        }

        // Strict Read-Only inquiry path: NEVER creates tasks, NEVER mutates the
        // repository or branches, and refuses all mutating tool calls at admission.
        if opts.request_mode == RequestMode::ReadOnly {
            let mut comparison_orientation: Option<String> = None;
            if let Some(raw_cmp) = opts.comparison_context.clone() {
                match raw_cmp.normalize_and_validate() {
                    Ok(normalized) => {
                        let (orientation, truncated) = normalized.to_bounded_orientation_text();
                        let verdict = ComparisonTurnRecord::clamp_verdict_completeness(
                            &normalized,
                            normalized.max_verdict_completeness(),
                            truncated,
                        );
                        let notes = build_comparison_coverage_notes(&normalized, truncated);
                        detail.summary.comparison_context = Some(normalized.clone());
                        loop_state.comparison_context = Some(normalized.clone());
                        loop_state.comparison_summary_truncated = truncated;
                        detail.comparisons.push(ComparisonTurnRecord {
                            comparison_id: normalized.comparison_id.clone(),
                            question: redact_secrets(&opts.intent),
                            context: normalized.clone(),
                            verdict_completeness: verdict,
                            coverage_notes: notes.clone(),
                            citations: Vec::new(),
                            answer: None,
                            in_flight: true,
                            run_id: Some(detail.summary.run_id.clone()),
                        });
                        let bound_payload = serde_json::json!({
                            "comparison_id": normalized.comparison_id,
                            "question": redact_secrets(&opts.intent),
                            "context": normalized,
                            "verdict_completeness": verdict,
                            "coverage_notes": notes,
                        });
                        self.emit(
                            &repo_root,
                            &mut detail,
                            &mut loop_state,
                            event_types::COMPARISON_BOUND,
                            HostSourceType::Pincher,
                            HostFreshness::Fresh,
                            bound_payload,
                        )?;
                        comparison_orientation = Some(orientation);
                    }
                    Err((code, reason)) => {
                        self.fail_prepare_precondition(
                            &repo_root,
                            &mut detail,
                            &mut loop_state,
                            "comparison_context",
                            &code,
                            &reason,
                            None,
                        )?;
                        return Ok((detail, loop_state, repo_root, writer));
                    }
                }
            }

            let ro_head = git_rev_parse_head(&repo_root).ok();
            let ro_todo_id = detail.summary.todo_id.clone();
            let inquiry_task = ro_todo_id.as_deref().unwrap_or("read_only_inquiry");
            detail.summary.worktree_path = Some(repo_root.to_string_lossy().to_string());
            detail.summary.head_sha = ro_head.clone();
            detail.summary.candidate_tree_sha = git_rev_parse_tree(&repo_root).ok();
            detail.summary.authority_status = AuthorityStatus::Unverified;
            detail.summary.proof_applicability = ProofApplicability::Missing;

            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::RUN_STARTED,
                HostSourceType::Pincher,
                HostFreshness::Fresh,
                serde_json::json!({
                    "request_mode": RequestMode::ReadOnly.as_str(),
                    "repo_path": repo_root.to_string_lossy(),
                    "head_sha": ro_head,
                    "todo_id": ro_todo_id,
                }),
            )?;

            let mut ctx_bundle = self.kernel.resolve_bounded_context(
                &repo_root,
                &agent_id,
                inquiry_task,
                &opts.intent,
            )?;
            self.hydrate_inquisition_for_run(
                &repo_root,
                &repo_root,
                &agent_id,
                inquiry_task,
                &opts.intent,
                ro_head.as_deref(),
                &mut detail,
                &mut loop_state,
                &mut ctx_bundle,
            )?;
            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::CONTEXT_RESOLVED,
                HostSourceType::Pincher,
                HostFreshness::Fresh,
                serde_json::json!({
                    "context_ref": ctx_bundle.context_ref,
                    "files_indexed": ctx_bundle.files.len(),
                    "request_mode": RequestMode::ReadOnly.as_str(),
                }),
            )?;

            let mut sys_prompt = build_system_prompt(
                &ctx_bundle,
                opts.request_mode,
                opts.selection_context.as_ref(),
            );
            if let Some(cmp_text) = comparison_orientation {
                sys_prompt.push_str("\n\n");
                sys_prompt.push_str(&cmp_text);
            }
            if let (Some(env), Some(resolved)) = (
                opts.orchestration_envelope.as_ref(),
                opts.resolved_route.as_ref(),
            ) {
                sys_prompt.push_str("\n\n");
                sys_prompt.push_str(&env.to_bounded_orientation_text(resolved));
            }
            loop_state
                .chat_history
                .push(ChatMessage::system(sys_prompt));
            loop_state
                .chat_history
                .push(ChatMessage::user(redact_secrets(&opts.intent)));

            self.transition_state(
                &repo_root,
                &mut detail,
                &mut loop_state,
                HostRunState::Active,
                HostSourceType::Pincher,
            )?;
            self.persist_state(&repo_root, &detail, &loop_state)?;
            return Ok((detail, loop_state, repo_root, writer));
        }

        // Comparisons are strictly read-only (#30); refuse governed mutation attempts with comparison_context.
        if opts.comparison_context.is_some() {
            self.fail_prepare_precondition(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "comparison_context",
                "COMPARISON_READ_ONLY_REQUIRED",
                "COMPARISON_READ_ONLY_REQUIRED: comparison turns are strictly read-only and must not mutate governed work; submit separate governed_change work through session-native admission",
                None,
            )?;
            return Ok((detail, loop_state, repo_root, writer));
        }

        // 2. Governed-change admission preconditions (#31, #32) — fail closed BEFORE
        //    creating tasks, worktrees, running inference, or mutating any file.
        if !opts.intent_confirmed {
            self.fail_prepare_precondition(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "intent_admission",
                "INTENT_CONFIRMATION_REQUIRED",
                "INTENT_CONFIRMATION_REQUIRED: governed intent requires explicit confirmation before Decapod task admission or edits (distinct from plan approval and mutation authority)",
                None,
            )?;
            return Ok((detail, loop_state, repo_root, writer));
        }

        // 2a. Hosted vs Local effective backend parity guard (#32).
        // When using the compiled-in NativeLibrary (local-only) adapter or when no
        // external todo_id is bound, enforce local backend parity before mutation.
        if (self.kernel.transport() == GovernanceTransport::NativeLibrary
            || bound_existing_task.is_none())
            && let Err((code, reason)) =
                verify_effective_backend_parity(&repo_root, RepoBackendClassification::Local)
        {
            self.fail_prepare_precondition(
                &repo_root,
                &mut detail,
                &mut loop_state,
                "backend_parity",
                &code,
                &reason,
                Some(repo_root.to_string_lossy().to_string()),
            )?;
            return Ok((detail, loop_state, repo_root, writer));
        }

        // 2b. Canonical bounded path scope validation (#31).
        let canonical_scope = if opts.path_scope.is_empty() {
            Vec::new()
        } else {
            match validate_and_canonicalize_path_scope(&repo_root, &opts.path_scope) {
                Ok(scope) => scope,
                Err((code, reason)) => {
                    self.fail_prepare_precondition(
                        &repo_root,
                        &mut detail,
                        &mut loop_state,
                        "intent_boundary",
                        &code,
                        &reason,
                        Some(opts.path_scope.join(",")),
                    )?;
                    return Ok((detail, loop_state, repo_root, writer));
                }
            }
        };
        detail.summary.path_scope = canonical_scope.clone();
        loop_state.path_scope = canonical_scope.clone();

        // 2c. Pre-admission expected_base verification (#31).
        if let Some(ref expected_base) = opts.expected_base {
            let resolved_base = match self.kernel.resolve_accepted_base(&repo_root) {
                Ok((_, sha)) => sha,
                Err(e) => {
                    self.fail_prepare_precondition(
                        &repo_root,
                        &mut detail,
                        &mut loop_state,
                        "intent_boundary",
                        "PRECONDITION_UNVERIFIABLE",
                        &format!("PRECONDITION_UNVERIFIABLE: {e}"),
                        Some(expected_base.clone()),
                    )?;
                    return Ok((detail, loop_state, repo_root, writer));
                }
            };
            detail.summary.accepted_base_sha = Some(resolved_base.clone());
            match verify_expected_base_matches(&repo_root, expected_base, &resolved_base) {
                Ok(canonical_expected_sha) => {
                    detail.summary.expected_base_sha = Some(canonical_expected_sha.clone());
                    loop_state.expected_base = Some(canonical_expected_sha);
                }
                Err((code, reason)) => {
                    self.fail_prepare_precondition(
                        &repo_root,
                        &mut detail,
                        &mut loop_state,
                        "intent_boundary",
                        &code,
                        &reason,
                        Some(expected_base.clone()),
                    )?;
                    return Ok((detail, loop_state, repo_root, writer));
                }
            }
        }

        // 2d. Ensure repository is initialized for Decapod governance.
        if bound_existing_task.is_none()
            || self.kernel.transport() == GovernanceTransport::NativeLibrary
        {
            self.kernel
                .ensure_local_repo_initialized(&repo_root, opts.auto_init_local)?;
        }

        // 3. Bind an existing Decapod todo (if supplied via #37) OR create + claim
        //    a fresh Decapod todo BEFORE creating the isolated worktree.
        let fallback_title = opts
            .intent
            .lines()
            .next()
            .unwrap_or("Pincher governed run")
            .trim();
        let (task, claimed_generation) = if let Some(ref existing) = bound_existing_task {
            self.kernel
                .bind_task_with_lease(&repo_root, &agent_id, &existing.task_id, &opts.intent)
                .map_err(map_todo_binding_err)?
        } else {
            self.kernel.create_task_with_lease(
                &repo_root,
                &agent_id,
                fallback_title,
                &opts.intent,
                &canonical_scope,
            )?
        };
        let title = if task.title.trim().is_empty() {
            fallback_title
        } else {
            task.title.trim()
        };
        detail.summary.todo_id = Some(task.task_id.clone());
        detail.summary.work_unit_id = Some(format!("wu_{}", task.task_id));
        loop_state.bound_lease_generation = claimed_generation;
        self.require_process_claim(&repo_root, &detail, &loop_state)?;

        // 4. Create isolated Decapod worktree branch (main/master is NEVER mutated!).
        let wt = self.kernel.ensure_isolated_worktree_with_scope(
            &repo_root,
            &agent_id,
            &task.task_id,
            title,
            &canonical_scope,
        )?;

        // 4a. Post-admission boundary verification (#31): verify admitted Decapod task
        //     scope and worktree base match the requested boundary BEFORE inference or edits.
        if loop_state.expected_base.is_some() || !canonical_scope.is_empty() {
            match self.kernel.verify_admitted_boundary(
                &repo_root,
                &wt.worktree_path,
                &task.task_id,
                loop_state.expected_base.as_deref(),
                &canonical_scope,
            ) {
                Ok(verification) => {
                    detail.summary.accepted_base_sha = Some(verification.resolved_base_sha);
                    detail.summary.boundary_verified = Some(true);
                    loop_state.boundary_verified = true;
                }
                Err((code, reason)) => {
                    detail.summary.worktree_path =
                        Some(wt.worktree_path.to_string_lossy().to_string());
                    detail.summary.branch = Some(wt.branch.clone());
                    detail.summary.head_sha = Some(wt.head_sha.clone());
                    detail.summary.boundary_verified = Some(false);
                    loop_state.boundary_verified = false;
                    self.fail_prepare_precondition(
                        &repo_root,
                        &mut detail,
                        &mut loop_state,
                        "intent_boundary",
                        &code,
                        &reason,
                        Some(task.task_id.clone()),
                    )?;
                    return Ok((detail, loop_state, repo_root, writer));
                }
            }
        }
        if opts.plan_approved {
            self.require_process_claim(&repo_root, &detail, &loop_state)?;
            self.kernel.approve_workbranch_plan(&wt.worktree_path)?;
        }
        detail.summary.worktree_path = Some(wt.worktree_path.to_string_lossy().to_string());
        detail.summary.branch = Some(wt.branch.clone());
        detail.summary.head_sha = Some(wt.head_sha.clone());
        loop_state.last_known_head_sha = Some(wt.head_sha.clone());
        detail.summary.candidate_tree_sha = git_rev_parse_tree(&wt.worktree_path).ok();
        detail.summary.authority_status = AuthorityStatus::Incomplete;
        detail.summary.proof_applicability = ProofApplicability::Missing;
        loop_state.base_branch = wt.base_branch.clone();

        let run_started_payload = serde_json::json!({
            "todo_id": task.task_id,
            "branch": wt.branch,
            "base_branch": wt.base_branch,
            "worktree_path": wt.worktree_path.to_string_lossy(),
            "head_sha": wt.head_sha,
            "request_mode": opts.request_mode.as_str(),
            "expected_base_sha": detail.summary.expected_base_sha,
            "path_scope": detail.summary.path_scope,
            "boundary_verified": detail.summary.boundary_verified,
        });
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::RUN_STARTED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            run_started_payload,
        )?;

        // 5. Resolve bounded context and hydrate read-only Inquisition capsule (#40) before calling the model provider.
        let mut ctx_bundle = self.kernel.resolve_bounded_context(
            &wt.worktree_path,
            &agent_id,
            &task.task_id,
            &opts.intent,
        )?;
        self.hydrate_inquisition_for_run(
            &repo_root,
            &wt.worktree_path,
            &agent_id,
            &task.task_id,
            &opts.intent,
            Some(wt.head_sha.as_str()),
            &mut detail,
            &mut loop_state,
            &mut ctx_bundle,
        )?;
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::CONTEXT_RESOLVED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({
                "context_ref": ctx_bundle.context_ref,
                "files_indexed": ctx_bundle.files.len(),
                "proof_commands": ctx_bundle.proof_commands,
            }),
        )?;

        let mut governed_sys_prompt = build_system_prompt(
            &ctx_bundle,
            opts.request_mode,
            opts.selection_context.as_ref(),
        );
        if let (Some(env), Some(resolved)) = (
            opts.orchestration_envelope.as_ref(),
            opts.resolved_route.as_ref(),
        ) {
            governed_sys_prompt.push_str("\n\n");
            governed_sys_prompt.push_str(&env.to_bounded_orientation_text(resolved));
        }
        loop_state
            .chat_history
            .push(ChatMessage::system(governed_sys_prompt));
        loop_state
            .chat_history
            .push(ChatMessage::user(redact_secrets(&opts.intent)));

        self.transition_state(
            &repo_root,
            &mut detail,
            &mut loop_state,
            HostRunState::Active,
            HostSourceType::Pincher,
        )?;
        self.persist_state(&repo_root, &detail, &loop_state)?;

        Ok((detail, loop_state, repo_root, writer))
    }

    #[allow(clippy::too_many_arguments)]
    fn fail_prepare_precondition(
        &self,
        repo_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        tool: &str,
        code: &str,
        reason: &str,
        target: Option<String>,
    ) -> Result<()> {
        let clean_reason = redact_secrets(reason);
        let denial = DeniedActionRecord {
            denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
            tool: tool.to_string(),
            code: code.to_string(),
            reason: clean_reason.clone(),
            target: target.map(|t| redact_secrets(&t)),
            occurred_at: Utc::now(),
            source_type: HostSourceType::Decapod,
        };
        detail.denied_actions.push(denial.clone());
        detail.summary.denied_actions = detail.denied_actions.len();
        detail.summary.error_message = Some(clean_reason.clone());
        detail.summary.disposition = Some(code.to_ascii_lowercase());
        detail.summary.authoritative = true;
        detail.summary.authority_status = AuthorityStatus::Blocked;
        detail.summary.proof_applicability = ProofApplicability::Denied;
        detail.summary.outcome_state = Some(AutonomousOutcomeState::Denied);
        detail.summary.source_type = HostSourceType::Decapod;
        self.emit(
            repo_root,
            detail,
            loop_state,
            event_types::ACTION_DENIED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({
                "denial": denial,
                "code": code,
                "reason": clean_reason,
            }),
        )?;
        self.transition_state(
            repo_root,
            detail,
            loop_state,
            HostRunState::Blocked,
            HostSourceType::Decapod,
        )?;
        let _ = self.emit_zero_transcript_handoff(
            repo_root,
            detail,
            loop_state,
            "blocked",
            Some(&clean_reason),
        );
        self.persist_state(repo_root, detail, loop_state)?;
        Ok(())
    }

    async fn execute_turns(
        &self,
        repo_root: &Path,
        mut detail: RunDetail,
        mut loop_state: PersistedLoopState,
        writer: Writer,
    ) -> Result<RunDetail> {
        writer.execute()?;
        let cancelled = &writer.signal.cancelled;
        let worktree_for_meter = detail
            .summary
            .worktree_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| repo_root.to_path_buf());
        let (model_id, provider_id) = loop_state
            .inference_binding
            .as_ref()
            .map(|b| (b.model.clone(), b.provider.clone()))
            .unwrap_or_else(|| {
                let st = self.provider.status();
                (st.model, st.provider_name)
            });
        let run_started = std::time::Instant::now();
        let mut meter = ResourceMeterAccumulator::new(
            &detail.summary.run_id,
            self.build_custody_binding(&detail),
            model_id,
            provider_id,
        )
        .with_git_anchor(
            detail.summary.head_sha.clone(),
            detail.summary.branch.clone(),
            git_exact_tag(&worktree_for_meter),
        );
        let mut meter_emitted_in_loop = false;

        let result = self
            .execute_turns_inner(
                repo_root,
                &mut detail,
                &mut loop_state,
                &writer,
                run_started,
                &mut meter,
                &mut meter_emitted_in_loop,
            )
            .await;

        // The interrupting caller may have assumed ownership of the saved
        // checkpoint while inference was pending. A stale completion stops here.
        let interruption = writer.finish()?;

        if !meter_emitted_in_loop {
            let elapsed_ms = u64::try_from(run_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            meter.wall_clock_ms = MeteredValue::observed(elapsed_ms);
            let _ = self.record_meter_receipt(
                repo_root,
                &worktree_for_meter,
                &mut detail,
                &mut loop_state,
                &mut meter,
            );
        }

        match result {
            Ok(()) => {
                self.reconcile_in_place(repo_root, &mut detail);
                if cancelled.load(Ordering::Acquire) {
                    self.apply_interruption(
                        repo_root,
                        &mut detail,
                        &mut loop_state,
                        interruption.unwrap_or(Interrupt::Cancel),
                    )?;
                } else if detail.summary.state == HostRunState::Blocked
                    && detail.handoff_envelopes.is_empty()
                {
                    let reason = detail.summary.error_message.clone();
                    let _ = self.emit_zero_transcript_handoff(
                        repo_root,
                        &mut detail,
                        &mut loop_state,
                        "blocked",
                        reason.as_deref(),
                    );
                }
                let refreshed_lifecycle = ConciseLifecycleResponse::from_run_detail(
                    &detail,
                    detail.orchestration_route.as_ref(),
                );
                if let Some(ref posture) = refreshed_lifecycle.usage_posture {
                    detail.usage_posture = Some(posture.clone());
                }
                detail.concise_lifecycle = Some(refreshed_lifecycle);
                self.persist_state(repo_root, &detail, &loop_state)?;
                Ok(detail)
            }
            Err(err) => {
                // Never mask a failed final checkpoint or imply a usable handoff when
                // persistence failed (#100).
                if err.downcast_ref::<CheckpointPersistenceError>().is_some() {
                    return Err(err);
                }
                let provider_err = err.downcast_ref::<ProviderCallError>();
                let is_cancelled = cancelled.load(Ordering::Acquire)
                    || provider_err
                        .is_some_and(|pe| pe.detail.kind == ProviderErrorKind::Cancelled);
                if is_cancelled {
                    self.apply_interruption(
                        repo_root,
                        &mut detail,
                        &mut loop_state,
                        interruption.unwrap_or(Interrupt::Cancel),
                    )?;
                } else {
                    let safe_err = redact_secrets(&err.to_string());
                    if loop_state.original_error.is_none() {
                        loop_state.original_error = Some(safe_err.clone());
                    }
                    loop_state.total_failures = loop_state.total_failures.saturating_add(1);
                    if loop_state.poisoned_reason.is_none()
                        && (loop_state.consecutive_provider_failures
                            >= self.poison_policy.max_consecutive_failures
                            || loop_state.total_failures >= self.poison_policy.max_total_failures)
                    {
                        loop_state.poisoned_reason = Some(format!(
                            "quarantined after {} consecutive provider / {} total failures",
                            loop_state.consecutive_provider_failures, loop_state.total_failures
                        ));
                    }
                    detail.summary.error_message = Some(safe_err.clone());
                    let fail_payload = if let Some(pe) = provider_err {
                        detail.summary.disposition = Some(pe.detail.kind.as_str().to_string());
                        serde_json::json!({
                            "error": safe_err,
                            "original_error": loop_state.original_error,
                            "poisoned": loop_state.poisoned_reason.is_some(),
                            "poison_reason": loop_state.poisoned_reason,
                            "provider_error": pe.detail,
                        })
                    } else {
                        serde_json::json!({
                            "error": safe_err,
                            "original_error": loop_state.original_error,
                            "poisoned": loop_state.poisoned_reason.is_some(),
                            "poison_reason": loop_state.poisoned_reason,
                        })
                    };
                    let _ = self.transition_state(
                        repo_root,
                        &mut detail,
                        &mut loop_state,
                        HostRunState::Failed,
                        HostSourceType::Pincher,
                    );
                    let _ = self.emit(
                        repo_root,
                        &mut detail,
                        &mut loop_state,
                        event_types::RUN_FAILED,
                        HostSourceType::Pincher,
                        HostFreshness::Fresh,
                        fail_payload,
                    );
                    let _ = self.emit_zero_transcript_handoff(
                        repo_root,
                        &mut detail,
                        &mut loop_state,
                        "failed",
                        Some(&safe_err),
                    );
                }
                self.persist_state(repo_root, &detail, &loop_state)?;
                Ok(detail)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_turns_inner(
        &self,
        repo_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        writer: &Writer,
        run_started: std::time::Instant,
        meter: &mut ResourceMeterAccumulator,
        meter_emitted_in_loop: &mut bool,
    ) -> Result<()> {
        let cancelled = &writer.signal.cancelled;
        let (tools, discovered_descriptors) =
            if let Some(ref mut policy) = loop_state.tool_discovery_policy {
                policy.request_mode = loop_state.request_mode;
                let discovery = discover_tools_for_context(policy);
                let defs = discovery
                    .exposed
                    .iter()
                    .map(|d| d.definition.clone())
                    .collect::<Vec<_>>();
                (defs, discovery.exposed)
            } else {
                let defs = runtime_tool_definitions();
                let descriptors = defs
                    .iter()
                    .map(|def| DiscoveredToolDescriptor {
                        category: classify_tool_category(&def.name),
                        definition: def.clone(),
                        deferred: false,
                        required_governance: matches!(
                            def.name.as_str(),
                            "validate_and_commit" | "review_spec" | "request_human_decision"
                        ),
                        grants_execution_authority: false,
                    })
                    .collect::<Vec<_>>();
                (defs, descriptors)
            };
        loop_state.discovered_tools = discovered_descriptors;
        let worktree_root = PathBuf::from(
            detail
                .summary
                .worktree_path
                .as_deref()
                .ok_or_else(|| anyhow!("missing worktree_path in run state"))?,
        );

        // If a deferred tool call was awaiting human approval and was just approved,
        // execute it immediately before calling the provider again.
        if cancelled.load(Ordering::Acquire) {
            anyhow::bail!("run cancelled");
        }
        if let Some(deferred) = loop_state.deferred_tool_call.take() {
            let outcome = self
                .handle_tool_call(
                    repo_root,
                    &worktree_root,
                    detail,
                    loop_state,
                    &deferred,
                    meter,
                )
                .await?;
            match outcome {
                ToolStepOutcome::Continue(tool_msg) => {
                    loop_state.chat_history.push(tool_msg);
                    self.persist_state(repo_root, detail, loop_state)?;
                }
                ToolStepOutcome::PauseForDecision | ToolStepOutcome::HaltNoProgress => {
                    return Ok(());
                }
            }
        }

        while loop_state.turns_consumed < loop_state.max_turns {
            if cancelled.load(Ordering::Acquire) {
                return Err(anyhow!("run cancelled"));
            }
            loop_state.turn_index = loop_state.turn_index.saturating_add(1);

            let delta_tx = self.event_tx.clone();
            let delta_meta = DeltaMeta::from_detail(detail);
            let signal = writer.signal.clone();
            let delta_cb: DeltaCallback = Arc::new(move |chunk: &str| {
                if chunk.is_empty() || signal.cancelled.load(Ordering::Acquire) {
                    return;
                }
                let ev = HostEvent::new(
                    0,
                    event_types::ASSISTANT_DELTA,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    &delta_meta.intent_id,
                    &delta_meta.run_id,
                    &delta_meta.correlation_id,
                    None,
                    &delta_meta.agent_id,
                    delta_meta.todo_id.clone(),
                    delta_meta.work_unit_id.clone(),
                    &delta_meta.transport,
                    serde_json::json!({ "delta": redact_secrets(chunk) }),
                )
                .with_inference_binding(delta_meta.inference_binding.clone());
                let _ = delta_tx.send(ev);
            });

            let completion_opts = CompletionOptions {
                binding: loop_state.inference_binding.clone(),
                required_egress_scope: loop_state.required_egress_scope,
                known_model: None,
            };
            let provider_budget = self.retry_policy.budget(WorkClass::ProviderInference);
            let max_provider_attempts = provider_budget.max_attempts.max(1);
            let mut completion_opt = None;
            let mut succeeded_on_retry = false;
            for attempt in 1..=max_provider_attempts {
                if cancelled.load(Ordering::Acquire) {
                    return Err(anyhow!("run cancelled"));
                }
                if attempt > 1 {
                    meter.record_retry();
                }
                self.require_process_claim(repo_root, detail, loop_state)?;
                writer.wait(Some((run_started, Box::new(meter.clone()))))?;
                let response = tokio::select! {
                    biased;
                    _ = writer.signal.wake.notified() => Err(anyhow!("run cancelled")),
                    result = self.provider.complete_with_options(
                        &loop_state.chat_history,
                        &tools,
                        cancelled,
                        Some(Arc::clone(&delta_cb)),
                        &completion_opts,
                    ) => result,
                };
                writer.execute()?;
                self.require_process_claim(repo_root, detail, loop_state)?;
                match response {
                    Ok(c) => {
                        loop_state.consecutive_provider_failures = 0;
                        succeeded_on_retry = attempt > 1;
                        completion_opt = Some(c);
                        break;
                    }
                    Err(err) => {
                        let safe_err = redact_secrets(&err.to_string());
                        if loop_state.original_error.is_none() {
                            loop_state.original_error = Some(safe_err.clone());
                        }
                        let retryable = err.downcast_ref::<ProviderCallError>().is_some_and(|pe| {
                            pe.detail.retryable
                                && pe.detail.kind != ProviderErrorKind::UncertainEffect
                                && pe.detail.kind != ProviderErrorKind::Cancelled
                        });
                        if retryable {
                            loop_state.consecutive_provider_failures =
                                loop_state.consecutive_provider_failures.saturating_add(1);
                        }
                        if retryable
                            && attempt < max_provider_attempts
                            && !cancelled.load(Ordering::Acquire)
                        {
                            let backoff_ms = provider_budget.backoff_ms_for_retry(attempt - 1);
                            if backoff_ms > 0 {
                                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms))
                                    .await;
                            }
                            continue;
                        }
                        return Err(err);
                    }
                }
            }
            let completion = completion_opt
                .ok_or_else(|| anyhow!("provider inference exhausted bounded retry attempts"))?;
            loop_state.turns_consumed = loop_state.turns_consumed.saturating_add(1);

            // Record exact-integer provider token usage (#42) — NEVER fabricate 0 on omission!
            if let Some(ref usage) = completion.usage {
                meter.record_token_usage(
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cached_input_tokens,
                    usage.reasoning_tokens,
                    succeeded_on_retry,
                );
            } else {
                meter.record_token_usage_unobserved(
                    "provider omitted token usage telemetry",
                    succeeded_on_retry,
                );
            }
            meter.wall_clock_ms = MeteredValue::observed(
                u64::try_from(run_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            );

            // Evaluate optional local resource budget cap (#42) before executing any tools.
            if let Some(cap) = loop_state.resource_budget_cap.clone()
                && let Some(escalation) = meter.evaluate_budget_cap(&cap)
            {
                let _ = self.record_meter_receipt(
                    repo_root,
                    &worktree_root,
                    detail,
                    loop_state,
                    meter,
                )?;
                *meter_emitted_in_loop = true;
                match escalation.action {
                    BudgetCapAction::EscalateHumanDecision => {
                        let decision = PendingDecision {
                            decision_id: format!(
                                "dec_{}",
                                ulid::Ulid::new().to_string().to_lowercase()
                            ),
                            run_id: detail.summary.run_id.clone(),
                            title: "Local resource budget cap exceeded".to_string(),
                            rationale: escalation.summary.clone(),
                            category: "resource_budget_cap".to_string(),
                            options: vec![
                                DecisionOption {
                                    id: "approve".to_string(),
                                    label: "Approve continuation".to_string(),
                                    description: Some(
                                        "Allow this governed run to exceed the local resource budget cap"
                                            .to_string(),
                                    ),
                                },
                                DecisionOption {
                                    id: "deny".to_string(),
                                    label: "Halt run".to_string(),
                                    description: Some(
                                        "Stop execution and preserve custody handoff".to_string(),
                                    ),
                                },
                            ],
                            requested_at: Utc::now(),
                            proposed_action: Some("continue_over_budget".to_string()),
                            target_path: None,
                            target_repo: Some(detail.summary.repo_path.clone()),
                            scope: detail.summary.branch.clone(),
                            candidate_sha: detail.summary.head_sha.clone(),
                            base_sha: detail.summary.accepted_base_sha.clone(),
                            consequences: Some(escalation.summary.clone()),
                            authority_required: Some("human_operator_decision".to_string()),
                            expires_at: Some(Utc::now() + chrono::Duration::hours(1)),
                            consent_channel: Some("local".to_string()),
                            consent_url: None,
                            cloud_request_id: None,
                            expected_revision: None,
                            authority_generation: None,
                            resolved: false,
                        };
                        detail.pending_decisions.push(decision.clone());
                        detail.summary.pending_decisions = detail
                            .pending_decisions
                            .iter()
                            .filter(|d| !d.resolved)
                            .count();
                        detail.summary.disposition =
                            Some("resource_budget_cap_exceeded".to_string());
                        detail.summary.error_message = Some(escalation.summary.clone());
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::APPROVAL_REQUESTED,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({
                                "decision": decision,
                                "budget_escalation": escalation,
                            }),
                        )?;
                        self.transition_state(
                            repo_root,
                            detail,
                            loop_state,
                            HostRunState::AwaitingApproval,
                            HostSourceType::Decapod,
                        )?;
                        return Ok(());
                    }
                    BudgetCapAction::HaltBlocked => {
                        detail.summary.disposition =
                            Some("resource_budget_cap_exceeded".to_string());
                        detail.summary.error_message = Some(escalation.summary.clone());
                        self.transition_state(
                            repo_root,
                            detail,
                            loop_state,
                            HostRunState::Blocked,
                            HostSourceType::Decapod,
                        )?;
                        let _ = self.emit_zero_transcript_handoff(
                            repo_root,
                            detail,
                            loop_state,
                            "blocked",
                            Some(&escalation.summary),
                        );
                        return Ok(());
                    }
                }
            }

            if cancelled.load(Ordering::Acquire) {
                return Err(anyhow!("run cancelled"));
            }

            let clean_content = redact_secrets(&completion.content);
            if !clean_content.is_empty() {
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::PROVIDER_TOKEN,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "model": completion.model,
                        "chars": clean_content.len(),
                    }),
                )?;
                let mut msg_payload = serde_json::json!({
                    "content": clean_content,
                    "tool_call_count": completion.tool_calls.len(),
                });
                if let Some(ref cmp) = loop_state.comparison_context
                    && let Some(obj) = msg_payload.as_object_mut()
                {
                    obj.insert(
                        "comparison_id".to_string(),
                        serde_json::Value::String(cmp.comparison_id.clone()),
                    );
                    obj.insert(
                        "pair_fingerprint".to_string(),
                        serde_json::Value::String(cmp.pair_fingerprint.clone()),
                    );
                }
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::ASSISTANT_MESSAGE,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    msg_payload,
                )?;
                if let Some(cmp) = loop_state.comparison_context.clone()
                    && completion.tool_calls.is_empty()
                {
                    let citations = cmp.build_side_bound_citations();
                    let notes = build_comparison_coverage_notes(
                        &cmp,
                        loop_state.comparison_summary_truncated,
                    );
                    let verdict = ComparisonTurnRecord::clamp_verdict_completeness(
                        &cmp,
                        ComparisonVerdictCompleteness::Complete,
                        loop_state.comparison_summary_truncated,
                    );
                    if let Some(rec) = detail.comparisons.iter_mut().find(|c| {
                        c.comparison_id == cmp.comparison_id
                            && c.context.pair_fingerprint == cmp.pair_fingerprint
                    }) {
                        rec.citations = citations.clone();
                        rec.verdict_completeness = verdict;
                        rec.coverage_notes = notes.clone();
                        rec.answer = Some(clean_content.clone());
                        rec.in_flight = false;
                    }
                    let cit_payload = serde_json::json!({
                        "comparison_id": cmp.comparison_id,
                        "pair_fingerprint": cmp.pair_fingerprint,
                        "verdict_completeness": verdict,
                        "coverage_notes": notes,
                        "citations": citations,
                        "answer": clean_content,
                    });
                    self.emit(
                        repo_root,
                        detail,
                        loop_state,
                        event_types::COMPARISON_CITATIONS,
                        HostSourceType::Pincher,
                        HostFreshness::Fresh,
                        cit_payload,
                    )?;
                }
                detail.last_assistant_message = Some(clean_content.clone());
                detail.messages.push(ConversationMessage {
                    message_id: format!("msg_{}", ulid::Ulid::new().to_string().to_lowercase()),
                    role: "assistant".to_string(),
                    content: clean_content.clone(),
                    timestamp: Utc::now(),
                    tool_name: None,
                    tool_call_id: None,
                });
            }

            loop_state.chat_history.push(ChatMessage::assistant(
                if clean_content.is_empty() {
                    None
                } else {
                    Some(clean_content)
                },
                completion.tool_calls.clone(),
            ));

            if completion.tool_calls.is_empty() {
                // Model completed its response. Reconcile modified files and
                // keep authoritative Ready ONLY if Decapod validation + proof passed.
                detail.modified_files =
                    list_modified_files(&worktree_root, &loop_state.base_branch);
                detail.summary.head_sha = git_rev_parse_head(&worktree_root).ok();
                loop_state.last_known_head_sha = detail.summary.head_sha.clone();
                self.persist_state(repo_root, detail, loop_state)?;
                return Ok(());
            }

            if self
                .execute_turn_tool_calls(
                    repo_root,
                    &worktree_root,
                    detail,
                    loop_state,
                    &completion.tool_calls,
                    cancelled,
                    meter,
                )
                .await?
            {
                self.persist_state(repo_root, detail, loop_state)?;
                return Ok(());
            }

            detail.modified_files = list_modified_files(&worktree_root, &loop_state.base_branch);
            detail.summary.head_sha = git_rev_parse_head(&worktree_root).ok();
            loop_state.last_known_head_sha = detail.summary.head_sha.clone();
            self.persist_state(repo_root, detail, loop_state)
                .map_err(|e| {
                    anyhow::Error::new(CheckpointPersistenceError(format!(
                        "final checkpoint persistence failed: {e}"
                    )))
                })?;

            if cancelled.load(Ordering::Acquire) {
                return Err(anyhow!("run cancelled"));
            }
        }

        // Turn allowance exhausted (#100).
        // First verify no stronger stop reason (cancellation, completion on the last turn,
        // existing blocked/approval/terminal state, or lost ownership) occurred.
        if cancelled.load(Ordering::Acquire) {
            return Err(anyhow!("run cancelled"));
        }
        if matches!(
            detail.summary.state,
            HostRunState::Ready
                | HostRunState::Blocked
                | HostRunState::AwaitingApproval
                | HostRunState::Interrupted
                | HostRunState::Failed
                | HostRunState::HandedOff
        ) {
            return Ok(());
        }

        if loop_state.request_mode != RequestMode::ReadOnly
            && let Some(ref tid) = detail.summary.todo_id
            && let Some(bound_gen) = loop_state.bound_lease_generation
        {
            let live_gen = self.kernel.current_task_lease_generation(repo_root, tid);
            if live_gen != Some(bound_gen) {
                let reason = format!(
                    "COMPETING_SESSION_CONFLICT: task `{tid}` lease_generation moved from {bound_gen} to {live_gen:?}; lost ownership before turn-limit handoff"
                );
                detail.summary.outcome_state = Some(AutonomousOutcomeState::Uncertain);
                detail.summary.disposition = Some("competing_session_conflict".to_string());
                detail.summary.error_message = Some(reason.clone());
                self.transition_state(
                    repo_root,
                    detail,
                    loop_state,
                    HostRunState::Blocked,
                    HostSourceType::Decapod,
                )
                .map_err(|e| {
                    anyhow::Error::new(CheckpointPersistenceError(format!(
                        "failed to persist lost-ownership transition: {e}"
                    )))
                })?;
                let envelope = self.build_zero_transcript_handoff(
                    detail,
                    loop_state,
                    "blocked",
                    Some(&reason),
                )?;
                detail.handoff_envelopes.push(envelope.clone());
                if let Err(e) = self.persist_state(repo_root, detail, loop_state) {
                    detail.handoff_envelopes.pop();
                    return Err(CheckpointPersistenceError(format!(
                        "failed to persist lost-ownership checkpoint: {e}"
                    ))
                    .into());
                }
                let wt_opt = detail.summary.worktree_path.as_deref().map(Path::new);
                let rpc_receipt = self
                    .kernel
                    .emit_handoff_envelope(repo_root, wt_opt, &envelope)
                    .ok();
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::HANDOFF_ENVELOPE_EMITTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "envelope": envelope,
                        "decapod_receipt": rpc_receipt,
                    }),
                )
                .map_err(|e| {
                    anyhow::Error::new(CheckpointPersistenceError(format!(
                        "failed to persist lost-ownership handoff event: {e}"
                    )))
                })?;
                return Ok(());
            }
        }

        // Reuse #60 resource accounting BEFORE building the handoff so the receipt
        // is anchored in `evidence_refs` and `usage_posture` without duplicate emission.
        if !*meter_emitted_in_loop {
            let elapsed_ms = u64::try_from(run_started.elapsed().as_millis()).unwrap_or(u64::MAX);
            meter.wall_clock_ms = MeteredValue::observed(elapsed_ms);
            self.record_meter_receipt(repo_root, &worktree_root, detail, loop_state, meter)
                .map_err(|e| {
                    anyhow::Error::new(CheckpointPersistenceError(format!(
                        "failed to persist resource meter receipt at turn limit: {e}"
                    )))
                })?;
            *meter_emitted_in_loop = true;
        }

        // Zero additional inference or tool calls; zero failure quota consumed;
        // preserve any real failures that preceded the turn limit (#100).
        let summary = self.build_turn_limit_summary(detail, loop_state);
        detail.summary.disposition = Some("turn_limit_reached".to_string());
        detail.summary.outcome_state = Some(AutonomousOutcomeState::Pending);
        detail.summary.error_message = Some(summary.message.clone());

        self.transition_state(
            repo_root,
            detail,
            loop_state,
            HostRunState::Blocked,
            HostSourceType::Pincher,
        )
        .map_err(|e| {
            anyhow::Error::new(CheckpointPersistenceError(format!(
                "failed to persist turn-limit blocked transition: {e}"
            )))
        })?;

        let envelope = self.build_zero_transcript_handoff(
            detail,
            loop_state,
            "blocked",
            Some(&summary.message),
        )?;
        detail.handoff_envelopes.push(envelope.clone());
        let refreshed_lifecycle =
            ConciseLifecycleResponse::from_run_detail(detail, detail.orchestration_route.as_ref());
        if let Some(ref posture) = refreshed_lifecycle.usage_posture {
            detail.usage_posture = Some(posture.clone());
        }
        detail.concise_lifecycle = Some(refreshed_lifecycle);

        // Persist the final checkpoint BEFORE emitting the handoff event so a
        // persistence failure never implies a usable handoff (#100).
        if let Err(e) = self.persist_state(repo_root, detail, loop_state) {
            detail.handoff_envelopes.pop();
            return Err(CheckpointPersistenceError(format!(
                "turn-limit final checkpoint persistence failed: {e}"
            ))
            .into());
        }

        let wt_opt = detail.summary.worktree_path.as_deref().map(Path::new);
        let rpc_receipt = self
            .kernel
            .emit_handoff_envelope(repo_root, wt_opt, &envelope)
            .ok();
        self.emit(
            repo_root,
            detail,
            loop_state,
            event_types::HANDOFF_ENVELOPE_EMITTED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({
                "envelope": envelope,
                "decapod_receipt": rpc_receipt,
                "disposition": "turn_limit_reached",
                "turns_consumed": loop_state.turns_consumed,
                "max_turns": loop_state.max_turns,
                "failure_quota_consumed": false,
                "prior_total_failures": loop_state.total_failures,
                "last_confirmed_change": summary.last_confirmed_change,
                "remaining_obligations": summary.remaining_obligations,
                "allowed_next_step": summary.allowed_next_step,
            }),
        )
        .map_err(|e| {
            anyhow::Error::new(CheckpointPersistenceError(format!(
                "failed to persist turn-limit handoff event: {e}"
            )))
        })?;
        Ok(())
    }

    /// Execute one provider turn's tool calls, dispatching provably disjoint read/write
    /// waves concurrently with independent per-call authorization while serializing
    /// overlapping scopes and shared-workspace operations under kernel policy (#48).
    ///
    /// Returns `Ok(true)` when execution should stop/pause early (`PauseForDecision` or
    /// `HaltNoProgress`).
    #[allow(clippy::too_many_arguments)]
    async fn execute_turn_tool_calls(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        tool_calls: &[ModelToolCall],
        cancelled: &AtomicBool,
        meter: &mut ResourceMeterAccumulator,
    ) -> Result<bool> {
        let waves = partition_tool_call_waves(worktree_root, tool_calls);
        for wave in waves {
            if cancelled.load(Ordering::Acquire) {
                return Err(anyhow!("run cancelled"));
            }
            if !wave.concurrent || wave.indices.len() <= 1 {
                for idx in wave.indices {
                    if cancelled.load(Ordering::Acquire) {
                        return Err(anyhow!("run cancelled"));
                    }
                    let tc = &tool_calls[idx];
                    let step = self
                        .handle_tool_call(repo_root, worktree_root, detail, loop_state, tc, meter)
                        .await?;
                    match step {
                        ToolStepOutcome::Continue(msg) => {
                            loop_state.chat_history.push(msg);
                        }
                        ToolStepOutcome::PauseForDecision | ToolStepOutcome::HaltNoProgress => {
                            return Ok(true);
                        }
                    }
                }
                continue;
            }

            // Disjoint concurrent read/write wave:
            // Phase 1: Independently authorize every call in deterministic turn order.
            struct DisjointExecJob {
                wave_pos: usize,
                tc: ModelToolCall,
                effective_tc: ModelToolCall,
                identity: ToolActionIdentity,
                admission_digest: String,
                canonical_target: Option<PathBuf>,
                mutating: bool,
                dedup_key: String,
                raw_target: Option<String>,
                data_guard: ToolExecutionGuard,
            }

            enum WaveSlotResult {
                Settled(ToolStepOutcome),
                PendingExec,
            }

            let mut slots: Vec<WaveSlotResult> = (0..wave.indices.len())
                .map(|_| WaveSlotResult::PendingExec)
                .collect();
            let mut exec_jobs: Vec<DisjointExecJob> = Vec::new();
            let mut early_stop = false;

            for (wave_pos, &idx) in wave.indices.iter().enumerate() {
                if cancelled.load(Ordering::Acquire) {
                    return Err(anyhow!("run cancelled"));
                }
                let tc = &tool_calls[idx];
                let scope = wave.scopes[wave_pos].clone();
                let identity = self.build_tool_action_identity(detail, loop_state, tc, scope);

                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::TOOL_PROPOSED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "tool_call_id": tc.id,
                        "tool": tc.name,
                        "invocation_id": identity.invocation_id,
                        "identity": identity,
                        "concurrent_wave": true,
                    }),
                )?;

                // Check post-discovery revocation & live lease custody BEFORE execution.
                let active_policy = self.active_discovery_policy(loop_state);
                let live_lease_ok = self.is_live_lease_active(repo_root, detail, loop_state);
                let parsed_action = parse_proposed_action(tc);
                let (proposed, raw_target) = match parsed_action {
                    Ok(v) => v,
                    Err(err) => {
                        let receipt = self.record_denied_tool_receipt(
                            repo_root,
                            detail,
                            loop_state,
                            identity,
                            ToolPermissionState::Denied {
                                code: "INVALID_TOOL_ARGUMENTS".to_string(),
                            },
                            ToolOutcomeStatus::Denied,
                            Some(format!("invalid arguments for `{}`: {err}", tc.name)),
                        )?;
                        let err_json = serde_json::json!({
                            "ok": false,
                            "error": format!("invalid arguments for `{}`: {err}", tc.name),
                            "invocation_id": receipt.identity.invocation_id,
                        });
                        slots[wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                            ChatMessage::tool_result(&tc.id, &tc.name, err_json.to_string()),
                        ));
                        continue;
                    }
                };

                match verify_live_tool_grant(
                    &tc.name,
                    raw_target.as_deref(),
                    &loop_state.discovered_tools,
                    &active_policy,
                    live_lease_ok,
                ) {
                    LiveToolGrantStatus::Allowed => {}
                    LiveToolGrantStatus::RevokedAfterDiscovery { code, reason } => {
                        let outcome = if code.contains("LEASE") {
                            ToolOutcomeStatus::Stale
                        } else {
                            ToolOutcomeStatus::Denied
                        };
                        let perm = if code.contains("LEASE") {
                            ToolPermissionState::StaleLease {
                                bound_generation: loop_state.bound_lease_generation,
                                observed_generation: detail.summary.todo_id.as_deref().and_then(
                                    |t| self.kernel.current_task_lease_generation(repo_root, t),
                                ),
                            }
                        } else {
                            ToolPermissionState::RevokedAfterDiscovery { code: code.clone() }
                        };
                        let denial = DeniedActionRecord {
                            denial_id: format!(
                                "den_{}",
                                ulid::Ulid::new().to_string().to_lowercase()
                            ),
                            tool: tc.name.clone(),
                            code: code.clone(),
                            reason: reason.clone(),
                            target: raw_target.clone(),
                            occurred_at: Utc::now(),
                            source_type: HostSourceType::Decapod,
                        };
                        detail.denied_actions.push(denial.clone());
                        detail.summary.denied_actions = detail.denied_actions.len();
                        let receipt = self.record_denied_tool_receipt(
                            repo_root,
                            detail,
                            loop_state,
                            identity,
                            perm,
                            outcome,
                            Some(reason.clone()),
                        )?;
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::ACTION_DENIED,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({
                                "denial": denial,
                                "tool_call_id": tc.id,
                                "invocation_id": receipt.identity.invocation_id,
                                "tool_effect_receipt": receipt,
                            }),
                        )?;
                        let payload = serde_json::json!({
                            "ok": false,
                            "denied": true,
                            "code": code,
                            "reason": reason,
                            "status": outcome.as_str(),
                            "invocation_id": receipt.identity.invocation_id,
                        });
                        slots[wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                            ChatMessage::tool_result(&tc.id, &tc.name, payload.to_string()),
                        ));
                        continue;
                    }
                    LiveToolGrantStatus::Denied { code, reason } => {
                        let denial = DeniedActionRecord {
                            denial_id: format!(
                                "den_{}",
                                ulid::Ulid::new().to_string().to_lowercase()
                            ),
                            tool: tc.name.clone(),
                            code: code.clone(),
                            reason: reason.clone(),
                            target: raw_target.clone(),
                            occurred_at: Utc::now(),
                            source_type: HostSourceType::Decapod,
                        };
                        detail.denied_actions.push(denial.clone());
                        detail.summary.denied_actions = detail.denied_actions.len();
                        let receipt = self.record_denied_tool_receipt(
                            repo_root,
                            detail,
                            loop_state,
                            identity,
                            ToolPermissionState::Denied { code: code.clone() },
                            ToolOutcomeStatus::Denied,
                            Some(reason.clone()),
                        )?;
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::ACTION_DENIED,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({
                                "denial": denial,
                                "tool_call_id": tc.id,
                                "invocation_id": receipt.identity.invocation_id,
                                "tool_effect_receipt": receipt,
                            }),
                        )?;
                        let payload = serde_json::json!({
                            "ok": false,
                            "denied": true,
                            "code": code,
                            "reason": reason,
                            "invocation_id": receipt.identity.invocation_id,
                        });
                        slots[wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                            ChatMessage::tool_result(&tc.id, &tc.name, payload.to_string()),
                        ));
                        continue;
                    }
                }

                // Bounded path_scope enforcement (#31).
                if !loop_state.path_scope.is_empty() && is_mutating_action(&proposed) {
                    let scoped_target = match &proposed {
                        ProposedAction::WriteFile { path, .. }
                        | ProposedAction::EditFile { path } => Some(path.as_str()),
                        _ => None,
                    };
                    if let Some(target_path) = scoped_target {
                        let norm = target_path.trim().trim_start_matches("./");
                        if !path_within_scope(norm, &loop_state.path_scope) {
                            let code = "SCOPE_ESCAPE".to_string();
                            let reason = format!(
                                "SCOPE_ESCAPE: target path `{norm}` is outside bounded intent path_scope [{}]",
                                loop_state.path_scope.join(", ")
                            );
                            let denial = DeniedActionRecord {
                                denial_id: format!(
                                    "den_{}",
                                    ulid::Ulid::new().to_string().to_lowercase()
                                ),
                                tool: tc.name.clone(),
                                code: code.clone(),
                                reason: reason.clone(),
                                target: Some(norm.to_string()),
                                occurred_at: Utc::now(),
                                source_type: HostSourceType::Decapod,
                            };
                            detail.denied_actions.push(denial.clone());
                            detail.summary.denied_actions = detail.denied_actions.len();
                            let receipt = self.record_denied_tool_receipt(
                                repo_root,
                                detail,
                                loop_state,
                                identity,
                                ToolPermissionState::Denied { code: code.clone() },
                                ToolOutcomeStatus::Denied,
                                Some(reason.clone()),
                            )?;
                            self.emit(
                                repo_root,
                                detail,
                                loop_state,
                                event_types::ACTION_DENIED,
                                HostSourceType::Decapod,
                                HostFreshness::Fresh,
                                serde_json::json!({
                                    "denial": denial,
                                    "tool_call_id": tc.id,
                                    "invocation_id": receipt.identity.invocation_id,
                                    "path_scope": loop_state.path_scope,
                                    "tool_effect_receipt": receipt,
                                }),
                            )?;
                            let payload = serde_json::json!({
                                "ok": false,
                                "denied": true,
                                "code": code,
                                "reason": reason,
                                "invocation_id": receipt.identity.invocation_id,
                            });
                            slots[wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                                ChatMessage::tool_result(&tc.id, &tc.name, payload.to_string()),
                            ));
                            continue;
                        }
                    }
                }

                // Repo-declared [data_governance] pre-execution input guard (#42).
                let data_guard = match ToolExecutionGuard::from_repo(repo_root) {
                    Ok(g) => g,
                    Err(err) => {
                        let code = "DATA_GOVERNANCE_POLICY_INVALID".to_string();
                        let reason = err.to_string();
                        let receipt = self.record_denied_tool_receipt(
                            repo_root,
                            detail,
                            loop_state,
                            identity,
                            ToolPermissionState::Denied { code: code.clone() },
                            ToolOutcomeStatus::Denied,
                            Some(reason.clone()),
                        )?;
                        let payload = serde_json::json!({
                            "ok": false,
                            "denied": true,
                            "code": code,
                            "reason": reason,
                            "invocation_id": receipt.identity.invocation_id,
                        });
                        slots[wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                            ChatMessage::tool_result(&tc.id, &tc.name, payload.to_string()),
                        ));
                        continue;
                    }
                };
                let effective_tc =
                    match data_guard.evaluate_tool_input(&tc.name, &tc.id, &tc.arguments_json) {
                        ToolInputGuardOutcome::Allow {
                            redacted_arguments_json,
                            receipts,
                        } => {
                            for audit in receipts {
                                detail.tool_guard_audits.push(audit.clone());
                                self.emit(
                                    repo_root,
                                    detail,
                                    loop_state,
                                    event_types::TOOL_GUARD_AUDIT,
                                    HostSourceType::Decapod,
                                    HostFreshness::Fresh,
                                    serde_json::json!({ "audit": audit }),
                                )?;
                            }
                            match redacted_arguments_json {
                                Some(redacted_args) => ModelToolCall {
                                    id: tc.id.clone(),
                                    name: tc.name.clone(),
                                    arguments_json: redacted_args,
                                },
                                None => tc.clone(),
                            }
                        }
                        ToolInputGuardOutcome::Deny {
                            code,
                            reason,
                            target,
                            receipts,
                        } => {
                            for audit in receipts {
                                detail.tool_guard_audits.push(audit.clone());
                                self.emit(
                                    repo_root,
                                    detail,
                                    loop_state,
                                    event_types::TOOL_GUARD_AUDIT,
                                    HostSourceType::Decapod,
                                    HostFreshness::Fresh,
                                    serde_json::json!({ "audit": audit }),
                                )?;
                            }
                            let denial = DeniedActionRecord {
                                denial_id: format!(
                                    "den_{}",
                                    ulid::Ulid::new().to_string().to_lowercase()
                                ),
                                tool: tc.name.clone(),
                                code: code.clone(),
                                reason: reason.clone(),
                                target: target.or_else(|| raw_target.clone()),
                                occurred_at: Utc::now(),
                                source_type: HostSourceType::Decapod,
                            };
                            detail.denied_actions.push(denial.clone());
                            detail.summary.denied_actions = detail.denied_actions.len();
                            let receipt = self.record_denied_tool_receipt(
                                repo_root,
                                detail,
                                loop_state,
                                identity,
                                ToolPermissionState::Denied { code: code.clone() },
                                ToolOutcomeStatus::Denied,
                                Some(reason.clone()),
                            )?;
                            self.emit(
                                repo_root,
                                detail,
                                loop_state,
                                event_types::ACTION_DENIED,
                                HostSourceType::Decapod,
                                HostFreshness::Fresh,
                                serde_json::json!({
                                    "denial": denial,
                                    "tool_call_id": tc.id,
                                    "invocation_id": receipt.identity.invocation_id,
                                    "tool_effect_receipt": receipt,
                                }),
                            )?;
                            let payload = serde_json::json!({
                                "ok": false,
                                "denied": true,
                                "code": code,
                                "reason": reason,
                                "invocation_id": receipt.identity.invocation_id,
                            });
                            slots[wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                                ChatMessage::tool_result(&tc.id, &tc.name, payload.to_string()),
                            ));
                            continue;
                        }
                    };

                // Uncertain-effect reconciliation check BEFORE blind retry (#48).
                let uncertain_key = uncertain_invocation_scope_key(&identity);
                if let Some(prev) = loop_state.uncertain_tool_invocations.get(&uncertain_key) {
                    let reason = format!(
                        "RECONCILIATION_REQUIRED_BEFORE_RETRY: prior invocation `{}` for `{}` ({}) has `{}` outcome; reconcile actual effect before retrying",
                        prev.identity.invocation_id,
                        tc.name,
                        identity.work_scope.canonical_label(),
                        prev.observed_outcome.as_str()
                    );
                    let receipt = self.record_denied_tool_receipt(
                        repo_root,
                        detail,
                        loop_state,
                        identity,
                        ToolPermissionState::Denied {
                            code: "RECONCILIATION_REQUIRED_BEFORE_RETRY".to_string(),
                        },
                        ToolOutcomeStatus::Unknown,
                        Some(reason.clone()),
                    )?;
                    let payload = serde_json::json!({
                        "ok": false,
                        "denied": true,
                        "code": "RECONCILIATION_REQUIRED_BEFORE_RETRY",
                        "status": ToolOutcomeStatus::Unknown.as_str(),
                        "reconciliation_required": true,
                        "blind_retry_authorized": false,
                        "reason": reason,
                        "invocation_id": receipt.identity.invocation_id,
                    });
                    slots[wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                        ChatMessage::tool_result(&tc.id, &tc.name, payload.to_string()),
                    ));
                    continue;
                }

                // Independent Decapod action admission for EVERY call in the disjoint wave.
                let admission = self.kernel.admit_action(
                    worktree_root,
                    &proposed,
                    &loop_state.approved_targets,
                );
                match admission {
                    ActionAdmissionOutcome::Deny { code, reason } => {
                        let safe_reason = redact_secrets(&reason);
                        let denial = DeniedActionRecord {
                            denial_id: format!(
                                "den_{}",
                                ulid::Ulid::new().to_string().to_lowercase()
                            ),
                            tool: tc.name.clone(),
                            code: code.clone(),
                            reason: safe_reason.clone(),
                            target: raw_target.clone(),
                            occurred_at: Utc::now(),
                            source_type: HostSourceType::Decapod,
                        };
                        detail.denied_actions.push(denial.clone());
                        detail.summary.denied_actions = detail.denied_actions.len();
                        let receipt = self.record_denied_tool_receipt(
                            repo_root,
                            detail,
                            loop_state,
                            identity,
                            ToolPermissionState::Denied { code: code.clone() },
                            ToolOutcomeStatus::Denied,
                            Some(safe_reason.clone()),
                        )?;
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::ACTION_DENIED,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({
                                "denial": denial,
                                "tool_call_id": tc.id,
                                "invocation_id": receipt.identity.invocation_id,
                                "tool_effect_receipt": receipt,
                            }),
                        )?;
                        let payload = serde_json::json!({
                            "ok": false,
                            "denied": true,
                            "code": code,
                            "reason": safe_reason,
                            "invocation_id": receipt.identity.invocation_id,
                        });
                        slots[wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                            ChatMessage::tool_result(&tc.id, &tc.name, payload.to_string()),
                        ));
                    }
                    ActionAdmissionOutcome::RequireApproval {
                        decision_id,
                        title,
                        reason,
                        options,
                        target_path,
                    } => {
                        let decision = PendingDecision {
                            decision_id,
                            run_id: detail.summary.run_id.clone(),
                            title: redact_secrets(&title),
                            rationale: redact_secrets(&reason),
                            category: "action_admission".to_string(),
                            options,
                            requested_at: Utc::now(),
                            proposed_action: Some(tc.name.clone()),
                            target_path: target_path.clone(),
                            target_repo: Some(detail.summary.repo_path.clone()),
                            scope: target_path.or_else(|| detail.summary.branch.clone()),
                            candidate_sha: detail.summary.head_sha.clone(),
                            base_sha: detail.summary.accepted_base_sha.clone(),
                            consequences: Some(redact_secrets(&reason)),
                            authority_required: Some("human_action_approval".to_string()),
                            expires_at: Some(Utc::now() + chrono::Duration::hours(1)),
                            consent_channel: Some("local".to_string()),
                            consent_url: None,
                            cloud_request_id: None,
                            expected_revision: None,
                            authority_generation: None,
                            resolved: false,
                        };
                        loop_state.deferred_tool_call = Some(tc.clone());
                        detail.pending_decisions.push(decision.clone());
                        detail.summary.pending_decisions = detail
                            .pending_decisions
                            .iter()
                            .filter(|d| !d.resolved)
                            .count();
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::APPROVAL_REQUESTED,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({ "decision": decision }),
                        )?;
                        self.transition_state(
                            repo_root,
                            detail,
                            loop_state,
                            HostRunState::AwaitingApproval,
                            HostSourceType::Decapod,
                        )?;
                        slots[wave_pos] =
                            WaveSlotResult::Settled(ToolStepOutcome::PauseForDecision);
                        early_stop = true;
                        break;
                    }
                    ActionAdmissionOutcome::Allow {
                        canonical_target,
                        admission_digest,
                    } => {
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::ACTION_ADMITTED,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({
                                "tool": tc.name,
                                "tool_call_id": tc.id,
                                "invocation_id": identity.invocation_id,
                                "admission_digest": admission_digest,
                                "work_scope": identity.work_scope,
                                "concurrent_wave": true,
                            }),
                        )?;
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::TOOL_STARTED,
                            HostSourceType::Pincher,
                            HostFreshness::Fresh,
                            serde_json::json!({
                                "tool": tc.name,
                                "tool_call_id": tc.id,
                                "invocation_id": identity.invocation_id,
                                "work_scope": identity.work_scope,
                                "concurrent_wave": true,
                            }),
                        )?;

                        let mutating = is_mutating_action(&proposed);
                        let dedup_key = tool_call_idempotency_key(tc);
                        if mutating
                            && !matches!(proposed, ProposedAction::ValidateAndCommit { .. })
                            && let Some(cached_payload) =
                                loop_state.completed_tool_calls.get(&dedup_key).cloned()
                        {
                            let mut receipt = ToolEffectReceipt {
                                schema_version: TOOL_EFFECT_RECEIPT_SCHEMA_VERSION.to_string(),
                                identity,
                                permission: ToolPermissionState::Admitted { admission_digest },
                                attempted: false,
                                actual_effect: ToolActualEffectState::Applied {
                                    effect_receipt_id: cached_payload
                                        .get("receipt_id")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_string),
                                    effect_sha256: cached_payload
                                        .get("receipt_sha256")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_string),
                                    witness_digest: cached_payload
                                        .get("witness_digest")
                                        .and_then(|v| v.as_str())
                                        .map(str::to_string),
                                },
                                observed_outcome: ToolOutcomeStatus::Applied,
                                cached_replay: true,
                                fresh_proof: false,
                                rolled_back: false,
                                reconciliation_required: false,
                                blind_retry_authorized: false,
                                replaced_by_invocation_id: None,
                                supersedes_invocation_id: None,
                                diagnostic: Some(
                                    "idempotent cached replay (not a fresh proof)".to_string(),
                                ),
                                grants_readiness: false,
                            };
                            receipt.sanitize_with_secrets(&[]);
                            detail.tool_effect_receipts.push(receipt.clone());
                            self.emit(
                                repo_root,
                                detail,
                                loop_state,
                                event_types::TOOL_FINISHED,
                                HostSourceType::Pincher,
                                HostFreshness::Fresh,
                                serde_json::json!({
                                    "tool": tc.name,
                                    "tool_call_id": tc.id,
                                    "invocation_id": receipt.identity.invocation_id,
                                    "ok": true,
                                    "idempotent_replay": true,
                                    "cached_replay": true,
                                    "fresh_proof": false,
                                    "tool_effect_receipt": receipt,
                                }),
                            )?;
                            slots[wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                                ChatMessage::tool_result(
                                    &tc.id,
                                    &tc.name,
                                    cached_payload.to_string(),
                                ),
                            ));
                            continue;
                        }

                        exec_jobs.push(DisjointExecJob {
                            wave_pos,
                            tc: tc.clone(),
                            effective_tc,
                            identity,
                            admission_digest,
                            canonical_target,
                            mutating,
                            dedup_key,
                            raw_target,
                            data_guard,
                        });
                    }
                }
            }

            // Phase 2: Execute all admitted disjoint read/write jobs genuinely concurrently.
            let canonical_wt =
                fs::canonicalize(worktree_root).unwrap_or_else(|_| worktree_root.to_path_buf());
            let task_id_opt = detail.summary.todo_id.clone();
            let agent_id_str = detail.summary.agent_id.clone();
            let repo_root_owned = repo_root.to_path_buf();

            let futs = exec_jobs.iter().map(|job| {
                let kernel = Arc::clone(&self.kernel);
                let repo_root_c = repo_root_owned.clone();
                let wt_c = canonical_wt.clone();
                let canonical_target_c = job.canonical_target.clone();
                let effective_tc_c = job.effective_tc.clone();
                let task_id_c = task_id_opt.clone();
                let agent_id_c = agent_id_str.clone();
                async move {
                    tokio::task::spawn_blocking(move || {
                        execute_disjoint_admitted_tool_sync(
                            kernel.as_ref(),
                            &repo_root_c,
                            &wt_c,
                            canonical_target_c.as_deref(),
                            &agent_id_c,
                            task_id_c.as_deref(),
                            &effective_tc_c,
                        )
                    })
                    .await
                    .unwrap_or_else(|join_err| {
                        Err(anyhow!("concurrent tool task panicked: {join_err}"))
                    })
                }
            });

            let exec_results = join_all(futs).await;

            // Phase 3: Settle concurrent results in deterministic canonical wave order.
            for (job, res) in exec_jobs.into_iter().zip(exec_results) {
                meter.record_tool_invocation();
                let (mut ok, raw_payload, mediated_denied) = match res {
                    Ok((val, denied_outcome)) => (
                        val.get("ok").and_then(|b| b.as_bool()).unwrap_or(true),
                        val,
                        denied_outcome,
                    ),
                    Err(err) => (
                        false,
                        serde_json::json!({
                            "ok": false,
                            "error": redact_secrets(&err.to_string()),
                        }),
                        None,
                    ),
                };

                if let Some(outcome) = mediated_denied {
                    let denial = DeniedActionRecord {
                        denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                        tool: job.tc.name.clone(),
                        code: outcome.cause.clone(),
                        reason: outcome.reason.clone(),
                        target: job.raw_target.clone(),
                        occurred_at: Utc::now(),
                        source_type: HostSourceType::Decapod,
                    };
                    detail.denied_actions.push(denial.clone());
                    detail.summary.denied_actions = detail.denied_actions.len();
                    let receipt = self.record_denied_tool_receipt(
                        repo_root,
                        detail,
                        loop_state,
                        job.identity,
                        ToolPermissionState::Denied {
                            code: outcome.cause.clone(),
                        },
                        ToolOutcomeStatus::Denied,
                        Some(outcome.reason.clone()),
                    )?;
                    self.emit(
                        repo_root,
                        detail,
                        loop_state,
                        event_types::ACTION_DENIED,
                        HostSourceType::Decapod,
                        HostFreshness::Fresh,
                        serde_json::json!({
                            "denial": denial,
                            "tool_call_id": job.tc.id,
                            "invocation_id": receipt.identity.invocation_id,
                            "mediated_outcome": outcome,
                            "tool_effect_receipt": receipt,
                        }),
                    )?;
                    slots[job.wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                        ChatMessage::tool_result(&job.tc.id, &job.tc.name, raw_payload.to_string()),
                    ));
                    continue;
                }

                if let Some(content) = raw_payload.get("content").and_then(|v| v.as_str()) {
                    meter.record_bytes_read(content.len() as u128);
                }
                if let Some(bytes_written) =
                    raw_payload.get("bytes_written").and_then(|v| v.as_u64())
                {
                    meter.record_bytes_written(u128::from(bytes_written));
                }

                let payload = match job.data_guard.evaluate_tool_output(
                    &job.effective_tc.name,
                    &job.effective_tc.id,
                    raw_payload,
                ) {
                    ToolOutputGuardOutcome::Allow { payload, receipts }
                    | ToolOutputGuardOutcome::Redacted { payload, receipts } => {
                        for audit in receipts {
                            detail.tool_guard_audits.push(audit.clone());
                            self.emit(
                                repo_root,
                                detail,
                                loop_state,
                                event_types::TOOL_GUARD_AUDIT,
                                HostSourceType::Decapod,
                                HostFreshness::Fresh,
                                serde_json::json!({ "audit": audit }),
                            )?;
                        }
                        payload
                    }
                    ToolOutputGuardOutcome::Blocked {
                        code,
                        reason,
                        receipts,
                    } => {
                        ok = false;
                        for audit in receipts {
                            detail.tool_guard_audits.push(audit.clone());
                            self.emit(
                                repo_root,
                                detail,
                                loop_state,
                                event_types::TOOL_GUARD_AUDIT,
                                HostSourceType::Decapod,
                                HostFreshness::Fresh,
                                serde_json::json!({ "audit": audit }),
                            )?;
                        }
                        let denial = DeniedActionRecord {
                            denial_id: format!(
                                "den_{}",
                                ulid::Ulid::new().to_string().to_lowercase()
                            ),
                            tool: job.effective_tc.name.clone(),
                            code: code.clone(),
                            reason: reason.clone(),
                            target: job.raw_target.clone(),
                            occurred_at: Utc::now(),
                            source_type: HostSourceType::Decapod,
                        };
                        detail.denied_actions.push(denial.clone());
                        detail.summary.denied_actions = detail.denied_actions.len();
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::ACTION_DENIED,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({
                                "denial": denial,
                                "tool_call_id": job.effective_tc.id,
                            }),
                        )?;
                        serde_json::json!({
                            "ok": false,
                            "denied": true,
                            "code": code,
                            "reason": reason,
                        })
                    }
                };

                if job.mutating && ok {
                    if let Some(tid) = detail.summary.todo_id.as_deref() {
                        let _ = self.kernel.record_action_effect(
                            repo_root,
                            tid,
                            &format!(
                                "[{}] {} receipt={} witness={}",
                                job.tc.name,
                                job.raw_target.as_deref().unwrap_or("unknown"),
                                payload
                                    .get("receipt_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("none"),
                                payload
                                    .get("witness_digest")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("none"),
                            ),
                        );
                    }
                    loop_state.working_state_generation =
                        loop_state.working_state_generation.saturating_add(1);
                    invalidate_current_assessments_on_working_state_edit(detail);
                    loop_state
                        .completed_tool_calls
                        .insert(job.dedup_key, payload.clone());
                }

                let actual_effect = if ok {
                    if job.mutating {
                        ToolActualEffectState::Applied {
                            effect_receipt_id: payload
                                .get("receipt_id")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                            effect_sha256: payload
                                .get("receipt_sha256")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                            witness_digest: payload
                                .get("witness_digest")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                        }
                    } else {
                        ToolActualEffectState::None
                    }
                } else {
                    ToolActualEffectState::NotAppliedVerified
                };
                let observed_outcome = if ok {
                    ToolOutcomeStatus::Applied
                } else if payload.get("denied").and_then(|v| v.as_bool()) == Some(true) {
                    ToolOutcomeStatus::Denied
                } else {
                    ToolOutcomeStatus::Unknown
                };
                let mut receipt = ToolEffectReceipt {
                    schema_version: TOOL_EFFECT_RECEIPT_SCHEMA_VERSION.to_string(),
                    identity: job.identity,
                    permission: ToolPermissionState::Admitted {
                        admission_digest: job.admission_digest,
                    },
                    attempted: true,
                    actual_effect,
                    observed_outcome,
                    cached_replay: false,
                    fresh_proof: false,
                    rolled_back: false,
                    reconciliation_required: observed_outcome.is_ambiguous(),
                    blind_retry_authorized: false,
                    replaced_by_invocation_id: None,
                    supersedes_invocation_id: None,
                    diagnostic: payload
                        .get("error")
                        .or_else(|| payload.get("reason"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    grants_readiness: false,
                };
                receipt.sanitize_with_secrets(&[]);
                detail.tool_effect_receipts.push(receipt.clone());

                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::TOOL_FINISHED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "tool": job.tc.name,
                        "tool_call_id": job.tc.id,
                        "invocation_id": receipt.identity.invocation_id,
                        "ok": ok,
                        "concurrent_wave": true,
                        "working_state_generation": loop_state.working_state_generation,
                        "tool_effect_receipt": receipt,
                    }),
                )?;

                slots[job.wave_pos] = WaveSlotResult::Settled(ToolStepOutcome::Continue(
                    ChatMessage::tool_result(&job.tc.id, &job.tc.name, payload.to_string()),
                ));
            }

            // Append tool results into chat history in exact canonical turn order.
            for slot in slots {
                if let WaveSlotResult::Settled(step) = slot {
                    match step {
                        ToolStepOutcome::Continue(msg) => loop_state.chat_history.push(msg),
                        ToolStepOutcome::PauseForDecision | ToolStepOutcome::HaltNoProgress => {
                            return Ok(true);
                        }
                    }
                }
            }
            if early_stop {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn active_discovery_policy(&self, loop_state: &PersistedLoopState) -> ToolDiscoveryPolicy {
        let mut policy = loop_state.tool_discovery_policy.clone().unwrap_or_default();
        policy.request_mode = loop_state.request_mode;
        for rev in &loop_state.revoked_tools {
            if !policy
                .revoked_tools
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(rev))
            {
                policy.revoked_tools.push(rev.clone());
            }
        }
        policy
    }

    // Reading historical observations must not acquire current authority.
    // A process run cannot silently inherit a successor's claim, even when
    // both clients use the same local principal.
    fn require_process_claim(
        &self,
        root: &Path,
        detail: &RunDetail,
        state: &PersistedLoopState,
    ) -> Result<()> {
        if self.kernel.transport() != GovernanceTransport::ProcessCliRpc {
            return Ok(());
        }
        let Some(task) = detail.summary.todo_id.as_deref() else {
            return Ok(());
        };
        run_writer::check_claim(
            state.bound_lease_generation,
            self.kernel.requires_claim_generation(root),
            || self.kernel.current_task_lease_generation(root, task),
        )
    }

    pub(crate) fn with_publication_custody<T>(
        &self,
        root: &Path,
        detail: &RunDetail,
        publish: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let id = &detail.summary.run_id;
        let _writer = self.acquire_writer(root, id)?;
        let state = self.load_loop_state(root, id)?;
        self.require_process_claim(root, detail, &state)?;
        publish()
    }

    fn is_live_lease_active(
        &self,
        repo_root: &Path,
        detail: &RunDetail,
        loop_state: &PersistedLoopState,
    ) -> bool {
        if loop_state.request_mode == RequestMode::ReadOnly {
            return true;
        }
        let Some(bound_gen) = loop_state.bound_lease_generation else {
            return !self.kernel.requires_claim_generation(repo_root);
        };
        let Some(tid) = detail.summary.todo_id.as_deref() else {
            return true;
        };
        match self.kernel.current_task_lease_generation(repo_root, tid) {
            Some(live_gen) => live_gen == bound_gen,
            None => false,
        }
    }

    fn build_tool_action_identity(
        &self,
        detail: &RunDetail,
        loop_state: &PersistedLoopState,
        tc: &ModelToolCall,
        work_scope: ToolWorkScope,
    ) -> ToolActionIdentity {
        let mut hasher = Sha256::new();
        hasher.update(tc.name.as_bytes());
        hasher.update(b"|");
        hasher.update(tc.arguments_json.as_bytes());
        let argument_digest = format!("sha256:{:x}", hasher.finalize());
        ToolActionIdentity {
            run_id: detail.summary.run_id.clone(),
            attempt: loop_state.attempt_count.max(1),
            turn_index: loop_state.turn_index,
            tool_call_id: tc.id.clone(),
            invocation_id: format!("inv_{}", ulid::Ulid::new().to_string().to_lowercase()),
            tool_name: tc.name.clone(),
            work_scope,
            bound_lease_generation: loop_state.bound_lease_generation,
            session_id: Some(detail.summary.agent_id.clone()),
            argument_digest,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_denied_tool_receipt(
        &self,
        _repo_root: &Path,
        detail: &mut RunDetail,
        _loop_state: &mut PersistedLoopState,
        identity: ToolActionIdentity,
        permission: ToolPermissionState,
        observed_outcome: ToolOutcomeStatus,
        diagnostic: Option<String>,
    ) -> Result<ToolEffectReceipt> {
        let mut receipt = ToolEffectReceipt {
            schema_version: TOOL_EFFECT_RECEIPT_SCHEMA_VERSION.to_string(),
            identity,
            permission,
            attempted: false,
            actual_effect: ToolActualEffectState::None,
            observed_outcome,
            cached_replay: false,
            fresh_proof: false,
            rolled_back: false,
            reconciliation_required: observed_outcome.is_ambiguous(),
            blind_retry_authorized: false,
            replaced_by_invocation_id: None,
            supersedes_invocation_id: None,
            diagnostic,
            grants_readiness: false,
        };
        receipt.sanitize_with_secrets(&[]);
        detail.tool_effect_receipts.push(receipt.clone());
        Ok(receipt)
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_tool_call(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        tc: &ModelToolCall,
        meter: &mut ResourceMeterAccumulator,
    ) -> Result<ToolStepOutcome> {
        let work_scope = classify_tool_work_scope(worktree_root, tc);
        let identity = self.build_tool_action_identity(detail, loop_state, tc, work_scope);

        self.emit(
            repo_root,
            detail,
            loop_state,
            event_types::TOOL_PROPOSED,
            HostSourceType::Pincher,
            HostFreshness::Fresh,
            serde_json::json!({
                "tool_call_id": tc.id,
                "tool": tc.name,
                "invocation_id": identity.invocation_id,
                "identity": identity,
            }),
        )?;

        // Explicit human decision request pauses the run with durable custody.
        if tc.name == "request_human_decision" {
            let args: RequestHumanDecisionArgs = serde_json::from_str(&tc.arguments_json)
                .unwrap_or(RequestHumanDecisionArgs {
                    title: "Human decision requested".to_string(),
                    rationale: "The agent requested human guidance before proceeding.".to_string(),
                    options: Vec::new(),
                });
            let options = if args.options.is_empty() {
                vec![
                    DecisionOption {
                        id: "approve".to_string(),
                        label: "Approve".to_string(),
                        description: None,
                    },
                    DecisionOption {
                        id: "deny".to_string(),
                        label: "Deny".to_string(),
                        description: None,
                    },
                ]
            } else {
                args.options
                    .into_iter()
                    .map(|o| DecisionOption {
                        id: o.id,
                        label: o.label,
                        description: o.description,
                    })
                    .collect()
            };
            let decision = PendingDecision {
                decision_id: format!("dec_{}", ulid::Ulid::new().to_string().to_lowercase()),
                run_id: detail.summary.run_id.clone(),
                title: redact_secrets(&args.title),
                rationale: redact_secrets(&args.rationale),
                category: "agent_request".to_string(),
                options,
                requested_at: Utc::now(),
                proposed_action: Some("request_human_decision".to_string()),
                target_path: None,
                target_repo: Some(detail.summary.repo_path.clone()),
                scope: detail.summary.branch.clone(),
                candidate_sha: detail.summary.head_sha.clone(),
                base_sha: detail.summary.accepted_base_sha.clone(),
                consequences: Some(redact_secrets(&args.rationale)),
                authority_required: Some("human_operator_decision".to_string()),
                expires_at: Some(Utc::now() + chrono::Duration::hours(1)),
                consent_channel: Some("local".to_string()),
                consent_url: None,
                cloud_request_id: None,
                expected_revision: None,
                authority_generation: None,
                resolved: false,
            };
            // Record synthetic tool ack in chat history so OpenAI message ordering stays valid on resume.
            loop_state.chat_history.push(ChatMessage::tool_result(
                &tc.id,
                &tc.name,
                serde_json::json!({
                    "paused": true,
                    "decision_id": decision.decision_id,
                    "status": "awaiting_approval"
                })
                .to_string(),
            ));
            detail.pending_decisions.push(decision.clone());
            detail.summary.pending_decisions = detail
                .pending_decisions
                .iter()
                .filter(|d| !d.resolved)
                .count();

            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::APPROVAL_REQUESTED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({ "decision": decision }),
            )?;
            self.transition_state(
                repo_root,
                detail,
                loop_state,
                HostRunState::AwaitingApproval,
                HostSourceType::Decapod,
            )?;
            return Ok(ToolStepOutcome::PauseForDecision);
        }

        // Parse proposed action and submit to Decapod action admission BEFORE execution.
        let parsed_action = parse_proposed_action(tc);
        let (proposed, raw_target) = match parsed_action {
            Ok(v) => v,
            Err(err) => {
                let _ = self.record_denied_tool_receipt(
                    repo_root,
                    detail,
                    loop_state,
                    identity,
                    ToolPermissionState::Denied {
                        code: "INVALID_TOOL_ARGUMENTS".to_string(),
                    },
                    ToolOutcomeStatus::Denied,
                    Some(format!("invalid arguments for `{}`: {err}", tc.name)),
                );
                let err_json = serde_json::json!({
                    "ok": false,
                    "error": format!("invalid arguments for `{}`: {err}", tc.name),
                });
                return Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                    &tc.id,
                    &tc.name,
                    err_json.to_string(),
                )));
            }
        };

        // Live post-discovery revocation & lease check (#48): discovery/description
        // is NEVER a live execution grant.
        let active_policy = self.active_discovery_policy(loop_state);
        let live_lease_ok = self.is_live_lease_active(repo_root, detail, loop_state);
        if let LiveToolGrantStatus::RevokedAfterDiscovery { code, reason } = verify_live_tool_grant(
            &tc.name,
            raw_target.as_deref(),
            &loop_state.discovered_tools,
            &active_policy,
            live_lease_ok,
        ) {
            let is_lease = code.contains("LEASE");
            let outcome = if is_lease {
                ToolOutcomeStatus::Stale
            } else {
                ToolOutcomeStatus::Denied
            };
            let perm = if is_lease {
                ToolPermissionState::StaleLease {
                    bound_generation: loop_state.bound_lease_generation,
                    observed_generation: detail
                        .summary
                        .todo_id
                        .as_deref()
                        .and_then(|t| self.kernel.current_task_lease_generation(repo_root, t)),
                }
            } else {
                ToolPermissionState::RevokedAfterDiscovery { code: code.clone() }
            };
            let denial = DeniedActionRecord {
                denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                tool: tc.name.clone(),
                code: code.clone(),
                reason: reason.clone(),
                target: raw_target.clone(),
                occurred_at: Utc::now(),
                source_type: HostSourceType::Decapod,
            };
            detail.denied_actions.push(denial.clone());
            detail.summary.denied_actions = detail.denied_actions.len();
            let receipt = self.record_denied_tool_receipt(
                repo_root,
                detail,
                loop_state,
                identity,
                perm,
                outcome,
                Some(reason.clone()),
            )?;
            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::ACTION_DENIED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({
                    "denial": denial,
                    "tool_call_id": tc.id,
                    "invocation_id": receipt.identity.invocation_id,
                    "tool_effect_receipt": receipt,
                }),
            )?;
            let payload = serde_json::json!({
                "ok": false,
                "denied": true,
                "code": code,
                "reason": reason,
                "status": outcome.as_str(),
                "invocation_id": receipt.identity.invocation_id,
            });
            return Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                &tc.id,
                &tc.name,
                payload.to_string(),
            )));
        }

        // Refuse blind reissue of an unresolved ambiguous/timed-out effect before reconciliation (#48).
        let uncertain_scope_key = uncertain_invocation_scope_key(&identity);
        if let Some(prev) = loop_state
            .uncertain_tool_invocations
            .get(&uncertain_scope_key)
        {
            let reason = format!(
                "RECONCILIATION_REQUIRED_BEFORE_RETRY: prior invocation `{}` for `{}` ({}) has `{}` outcome; reconcile actual effect before retrying",
                prev.identity.invocation_id,
                tc.name,
                identity.work_scope.canonical_label(),
                prev.observed_outcome.as_str()
            );
            let denial = DeniedActionRecord {
                denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                tool: tc.name.clone(),
                code: "RECONCILIATION_REQUIRED_BEFORE_RETRY".to_string(),
                reason: reason.clone(),
                target: raw_target.clone(),
                occurred_at: Utc::now(),
                source_type: HostSourceType::Decapod,
            };
            detail.denied_actions.push(denial.clone());
            detail.summary.denied_actions = detail.denied_actions.len();
            let receipt = self.record_denied_tool_receipt(
                repo_root,
                detail,
                loop_state,
                identity,
                ToolPermissionState::Denied {
                    code: "RECONCILIATION_REQUIRED_BEFORE_RETRY".to_string(),
                },
                ToolOutcomeStatus::Unknown,
                Some(reason.clone()),
            )?;
            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::ACTION_DENIED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({
                    "denial": denial,
                    "tool_call_id": tc.id,
                    "invocation_id": receipt.identity.invocation_id,
                    "tool_effect_receipt": receipt,
                }),
            )?;
            let payload = serde_json::json!({
                "ok": false,
                "denied": true,
                "code": "RECONCILIATION_REQUIRED_BEFORE_RETRY",
                "status": ToolOutcomeStatus::Unknown.as_str(),
                "reconciliation_required": true,
                "blind_retry_authorized": false,
                "reason": reason,
                "invocation_id": receipt.identity.invocation_id,
            });
            return Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                &tc.id,
                &tc.name,
                payload.to_string(),
            )));
        }

        // Enforce strict RequestMode::ReadOnly BEFORE execution so read-only
        // inquiries NEVER silently become repository mutations!
        if loop_state.request_mode == RequestMode::ReadOnly && is_mutating_action(&proposed) {
            let code = "READ_ONLY_INQUIRY_MUTATION_DENIED".to_string();
            let reason = format!(
                "tool `{}` is refused because this run is in strict read_only inquiry mode; start a governed_change run to mutate repository state",
                tc.name
            );
            let denial = DeniedActionRecord {
                denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                tool: tc.name.clone(),
                code: code.clone(),
                reason: reason.clone(),
                target: raw_target.clone(),
                occurred_at: Utc::now(),
                source_type: HostSourceType::Decapod,
            };
            detail.denied_actions.push(denial.clone());
            detail.summary.denied_actions = detail.denied_actions.len();
            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::ACTION_DENIED,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                serde_json::json!({
                    "denial": denial,
                    "tool_call_id": tc.id,
                    "request_mode": RequestMode::ReadOnly.as_str(),
                }),
            )?;
            let payload = serde_json::json!({
                "ok": false,
                "denied": true,
                "code": code,
                "reason": reason,
            });
            return Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                &tc.id,
                &tc.name,
                payload.to_string(),
            )));
        }

        // Enforce bounded governed path_scope BEFORE execution (#31) so mutating
        // actions can never escape the caller-declared, Decapod-admitted path boundary.
        if !loop_state.path_scope.is_empty() && is_mutating_action(&proposed) {
            let scoped_target = match &proposed {
                ProposedAction::WriteFile { path, .. } | ProposedAction::EditFile { path } => {
                    Some(path.as_str())
                }
                _ => None,
            };
            if let Some(target_path) = scoped_target {
                let norm = target_path.trim().trim_start_matches("./");
                if !path_within_scope(norm, &loop_state.path_scope) {
                    let code = "SCOPE_ESCAPE".to_string();
                    let reason = format!(
                        "SCOPE_ESCAPE: target path `{norm}` is outside bounded intent path_scope [{}]",
                        loop_state.path_scope.join(", ")
                    );
                    let denial = DeniedActionRecord {
                        denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                        tool: tc.name.clone(),
                        code: code.clone(),
                        reason: reason.clone(),
                        target: Some(norm.to_string()),
                        occurred_at: Utc::now(),
                        source_type: HostSourceType::Decapod,
                    };
                    detail.denied_actions.push(denial.clone());
                    detail.summary.denied_actions = detail.denied_actions.len();
                    self.emit(
                        repo_root,
                        detail,
                        loop_state,
                        event_types::ACTION_DENIED,
                        HostSourceType::Decapod,
                        HostFreshness::Fresh,
                        serde_json::json!({
                            "denial": denial,
                            "tool_call_id": tc.id,
                            "path_scope": loop_state.path_scope,
                        }),
                    )?;
                    let payload = serde_json::json!({
                        "ok": false,
                        "denied": true,
                        "code": code,
                        "reason": reason,
                    });
                    return Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                        &tc.id,
                        &tc.name,
                        payload.to_string(),
                    )));
                }
            }
        }

        // Fail-closed repo-declared `[data_governance]` egress & PII/secret pre-execution guard (#42).
        // Loaded strictly from accepted `repo_root` so an untrusted worktree cannot weaken policy.
        let data_guard = match ToolExecutionGuard::from_repo(repo_root) {
            Ok(g) => g,
            Err(err) => {
                let code = "DATA_GOVERNANCE_POLICY_INVALID".to_string();
                let reason = err.to_string();
                let audit = ToolGuardAuditReceipt::new(
                    &tc.name,
                    &tc.id,
                    ToolGuardKind::PolicyLoad,
                    ToolGuardDecision::Deny,
                    &code,
                    &reason,
                    raw_target.clone(),
                    Vec::new(),
                    "sha256:invalid_policy",
                );
                detail.tool_guard_audits.push(audit.clone());
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::TOOL_GUARD_AUDIT,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    serde_json::json!({ "audit": audit }),
                )?;
                let denial = DeniedActionRecord {
                    denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                    tool: tc.name.clone(),
                    code: code.clone(),
                    reason: reason.clone(),
                    target: raw_target.clone(),
                    occurred_at: Utc::now(),
                    source_type: HostSourceType::Decapod,
                };
                detail.denied_actions.push(denial.clone());
                detail.summary.denied_actions = detail.denied_actions.len();
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::ACTION_DENIED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "denial": denial,
                        "tool_call_id": tc.id,
                    }),
                )?;
                let payload = serde_json::json!({
                    "ok": false,
                    "denied": true,
                    "code": code,
                    "reason": reason,
                });
                return Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                    &tc.id,
                    &tc.name,
                    payload.to_string(),
                )));
            }
        };

        let effective_tc: ModelToolCall =
            match data_guard.evaluate_tool_input(&tc.name, &tc.id, &tc.arguments_json) {
                ToolInputGuardOutcome::Allow {
                    redacted_arguments_json,
                    receipts,
                } => {
                    for audit in receipts {
                        detail.tool_guard_audits.push(audit.clone());
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::TOOL_GUARD_AUDIT,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({ "audit": audit }),
                        )?;
                    }
                    match redacted_arguments_json {
                        Some(redacted_args) => ModelToolCall {
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            arguments_json: redacted_args,
                        },
                        None => tc.clone(),
                    }
                }
                ToolInputGuardOutcome::Deny {
                    code,
                    reason,
                    target,
                    receipts,
                } => {
                    for audit in receipts {
                        detail.tool_guard_audits.push(audit.clone());
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::TOOL_GUARD_AUDIT,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({ "audit": audit }),
                        )?;
                    }
                    let denial = DeniedActionRecord {
                        denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                        tool: tc.name.clone(),
                        code: code.clone(),
                        reason: reason.clone(),
                        target: target.or_else(|| raw_target.clone()),
                        occurred_at: Utc::now(),
                        source_type: HostSourceType::Decapod,
                    };
                    detail.denied_actions.push(denial.clone());
                    detail.summary.denied_actions = detail.denied_actions.len();
                    self.emit(
                        repo_root,
                        detail,
                        loop_state,
                        event_types::ACTION_DENIED,
                        HostSourceType::Decapod,
                        HostFreshness::Fresh,
                        serde_json::json!({
                            "denial": denial,
                            "tool_call_id": tc.id,
                        }),
                    )?;
                    let payload = serde_json::json!({
                        "ok": false,
                        "denied": true,
                        "code": code,
                        "reason": reason,
                    });
                    return Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                        &tc.id,
                        &tc.name,
                        payload.to_string(),
                    )));
                }
            };

        let admission =
            self.kernel
                .admit_action(worktree_root, &proposed, &loop_state.approved_targets);

        match admission {
            ActionAdmissionOutcome::Deny { code, reason } => {
                let denial = DeniedActionRecord {
                    denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                    tool: tc.name.clone(),
                    code: code.clone(),
                    reason: redact_secrets(&reason),
                    target: raw_target.clone(),
                    occurred_at: Utc::now(),
                    source_type: HostSourceType::Decapod,
                };
                detail.denied_actions.push(denial.clone());
                detail.summary.denied_actions = detail.denied_actions.len();
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::ACTION_DENIED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "denial": denial,
                        "tool_call_id": tc.id,
                    }),
                )?;
                let payload = serde_json::json!({
                    "ok": false,
                    "denied": true,
                    "code": code,
                    "reason": redact_secrets(&reason),
                });
                Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                    &tc.id,
                    &tc.name,
                    payload.to_string(),
                )))
            }
            ActionAdmissionOutcome::RequireApproval {
                decision_id,
                title,
                reason,
                options,
                target_path,
            } => {
                let decision = PendingDecision {
                    decision_id: decision_id.clone(),
                    run_id: detail.summary.run_id.clone(),
                    title: redact_secrets(&title),
                    rationale: redact_secrets(&reason),
                    category: "action_admission".to_string(),
                    options,
                    requested_at: Utc::now(),
                    proposed_action: Some(tc.name.clone()),
                    target_path: target_path.clone(),
                    target_repo: Some(detail.summary.repo_path.clone()),
                    scope: target_path.or_else(|| detail.summary.branch.clone()),
                    candidate_sha: detail.summary.head_sha.clone(),
                    base_sha: detail.summary.accepted_base_sha.clone(),
                    consequences: Some(redact_secrets(&reason)),
                    authority_required: Some("human_action_approval".to_string()),
                    expires_at: Some(Utc::now() + chrono::Duration::hours(1)),
                    consent_channel: Some("local".to_string()),
                    consent_url: None,
                    cloud_request_id: None,
                    expected_revision: None,
                    authority_generation: None,
                    resolved: false,
                };
                loop_state.deferred_tool_call = Some(tc.clone());
                detail.pending_decisions.push(decision.clone());
                detail.summary.pending_decisions = detail
                    .pending_decisions
                    .iter()
                    .filter(|d| !d.resolved)
                    .count();
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::APPROVAL_REQUESTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    serde_json::json!({ "decision": decision }),
                )?;
                self.transition_state(
                    repo_root,
                    detail,
                    loop_state,
                    HostRunState::AwaitingApproval,
                    HostSourceType::Decapod,
                )?;
                Ok(ToolStepOutcome::PauseForDecision)
            }
            ActionAdmissionOutcome::Allow {
                canonical_target,
                admission_digest,
            } => {
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::ACTION_ADMITTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "tool": tc.name,
                        "tool_call_id": tc.id,
                        "invocation_id": identity.invocation_id,
                        "admission_digest": admission_digest,
                        "work_scope": identity.work_scope,
                    }),
                )?;
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::TOOL_STARTED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "tool": tc.name,
                        "tool_call_id": tc.id,
                        "invocation_id": identity.invocation_id,
                        "work_scope": identity.work_scope,
                    }),
                )?;

                let mutating = is_mutating_action(&proposed);
                let is_validation = matches!(proposed, ProposedAction::ValidateAndCommit { .. });
                let dedup_key = tool_call_idempotency_key(tc);
                // Cached success is NEVER a fresh proof (#48): `validate_and_commit`
                // MUST ALWAYS run fresh Decapod validation and never replay from cache.
                if mutating
                    && !is_validation
                    && let Some(cached_payload) =
                        loop_state.completed_tool_calls.get(&dedup_key).cloned()
                {
                    let mut receipt = ToolEffectReceipt {
                        schema_version: TOOL_EFFECT_RECEIPT_SCHEMA_VERSION.to_string(),
                        identity,
                        permission: ToolPermissionState::Admitted { admission_digest },
                        attempted: false,
                        actual_effect: ToolActualEffectState::Applied {
                            effect_receipt_id: cached_payload
                                .get("receipt_id")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                            effect_sha256: cached_payload
                                .get("receipt_sha256")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                            witness_digest: cached_payload
                                .get("witness_digest")
                                .and_then(|v| v.as_str())
                                .map(str::to_string),
                        },
                        observed_outcome: ToolOutcomeStatus::Applied,
                        cached_replay: true,
                        fresh_proof: false,
                        rolled_back: false,
                        reconciliation_required: false,
                        blind_retry_authorized: false,
                        replaced_by_invocation_id: None,
                        supersedes_invocation_id: None,
                        diagnostic: Some(
                            "idempotent cached replay (cached success is not a fresh proof)"
                                .to_string(),
                        ),
                        grants_readiness: false,
                    };
                    receipt.sanitize_with_secrets(&[]);
                    detail.tool_effect_receipts.push(receipt.clone());
                    self.emit(
                        repo_root,
                        detail,
                        loop_state,
                        event_types::TOOL_FINISHED,
                        HostSourceType::Pincher,
                        HostFreshness::Fresh,
                        serde_json::json!({
                            "tool": tc.name,
                            "tool_call_id": tc.id,
                            "invocation_id": receipt.identity.invocation_id,
                            "ok": true,
                            "idempotent_replay": true,
                            "cached_replay": true,
                            "fresh_proof": false,
                            "tool_effect_receipt": receipt,
                        }),
                    )?;
                    return Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                        &tc.id,
                        &tc.name,
                        cached_payload.to_string(),
                    )));
                }

                let result_val = self
                    .execute_admitted_tool(
                        repo_root,
                        worktree_root,
                        canonical_target.as_deref(),
                        detail,
                        loop_state,
                        &effective_tc,
                    )
                    .await;

                meter.record_tool_invocation();

                let (mut ok, raw_payload) = match result_val {
                    Ok(v) => (v.get("ok").and_then(|b| b.as_bool()).unwrap_or(true), v),
                    Err(err) => (
                        false,
                        serde_json::json!({
                            "ok": false,
                            "error": redact_secrets(&err.to_string()),
                        }),
                    ),
                };

                // Record exact-integer byte I/O and sandbox CPU metrics (#42).
                if let Some(content) = raw_payload.get("content").and_then(|v| v.as_str()) {
                    meter.record_bytes_read(content.len() as u128);
                }
                if let Some(bytes_written) =
                    raw_payload.get("bytes_written").and_then(|v| v.as_u64())
                {
                    meter.record_bytes_written(u128::from(bytes_written));
                }
                if effective_tc.name == "run_command" {
                    let stdout_len = raw_payload
                        .get("stdout")
                        .and_then(|v| v.as_str())
                        .map_or(0, str::len);
                    let stderr_len = raw_payload
                        .get("stderr")
                        .and_then(|v| v.as_str())
                        .map_or(0, str::len);
                    meter.record_bytes_read((stdout_len + stderr_len) as u128);
                    if let Some(cpu_ms) = raw_payload.get("sandbox_cpu_ms").and_then(|v| v.as_u64())
                    {
                        meter.record_sandbox_cpu_ms(cpu_ms);
                    } else {
                        meter.record_sandbox_cpu_unobserved(
                            "host subprocess did not report confined sandbox_cpu_ms",
                        );
                    }
                }

                // Fail-closed post-execution PII/PCI/PHI/secret output guard (#42).
                let payload = match data_guard.evaluate_tool_output(
                    &effective_tc.name,
                    &effective_tc.id,
                    raw_payload,
                ) {
                    ToolOutputGuardOutcome::Allow { payload, receipts }
                    | ToolOutputGuardOutcome::Redacted { payload, receipts } => {
                        for audit in receipts {
                            detail.tool_guard_audits.push(audit.clone());
                            self.emit(
                                repo_root,
                                detail,
                                loop_state,
                                event_types::TOOL_GUARD_AUDIT,
                                HostSourceType::Decapod,
                                HostFreshness::Fresh,
                                serde_json::json!({ "audit": audit }),
                            )?;
                        }
                        payload
                    }
                    ToolOutputGuardOutcome::Blocked {
                        code,
                        reason,
                        receipts,
                    } => {
                        ok = false;
                        for audit in receipts {
                            detail.tool_guard_audits.push(audit.clone());
                            self.emit(
                                repo_root,
                                detail,
                                loop_state,
                                event_types::TOOL_GUARD_AUDIT,
                                HostSourceType::Decapod,
                                HostFreshness::Fresh,
                                serde_json::json!({ "audit": audit }),
                            )?;
                        }
                        let denial = DeniedActionRecord {
                            denial_id: format!(
                                "den_{}",
                                ulid::Ulid::new().to_string().to_lowercase()
                            ),
                            tool: effective_tc.name.clone(),
                            code: code.clone(),
                            reason: reason.clone(),
                            target: raw_target.clone(),
                            occurred_at: Utc::now(),
                            source_type: HostSourceType::Decapod,
                        };
                        detail.denied_actions.push(denial.clone());
                        detail.summary.denied_actions = detail.denied_actions.len();
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::ACTION_DENIED,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({
                                "denial": denial,
                                "tool_call_id": effective_tc.id,
                            }),
                        )?;
                        serde_json::json!({
                            "ok": false,
                            "denied": true,
                            "code": code,
                            "reason": reason,
                        })
                    }
                };

                let paused_for_decision = payload
                    .get("paused_for_decision")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let no_progress = payload
                    .get("no_progress")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let timed_out = payload
                    .get("timed_out")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let denied_flag = payload
                    .get("denied")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                if matches!(
                    proposed,
                    ProposedAction::WriteFile { .. } | ProposedAction::EditFile { .. }
                ) && ok
                    && !paused_for_decision
                    && !no_progress
                {
                    loop_state.working_state_generation =
                        loop_state.working_state_generation.saturating_add(1);
                    invalidate_current_assessments_on_working_state_edit(detail);
                }

                if mutating && !is_validation && ok && !paused_for_decision && !no_progress {
                    loop_state
                        .completed_tool_calls
                        .insert(dedup_key, payload.clone());
                    let _ = self.persist_state(repo_root, detail, loop_state);
                }

                let (actual_effect, observed_outcome) = if timed_out {
                    (
                        ToolActualEffectState::Uncertain {
                            reason: "TOOL_EXECUTION_TIMED_OUT: partial/timeout output does not roll back effect or authorize blind retry".to_string(),
                        },
                        ToolOutcomeStatus::Partial,
                    )
                } else if denied_flag {
                    (ToolActualEffectState::None, ToolOutcomeStatus::Denied)
                } else if ok {
                    if mutating {
                        (
                            ToolActualEffectState::Applied {
                                effect_receipt_id: payload
                                    .get("receipt_id")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string),
                                effect_sha256: payload
                                    .get("receipt_sha256")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string),
                                witness_digest: payload
                                    .get("witness_digest")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string),
                            },
                            ToolOutcomeStatus::Applied,
                        )
                    } else {
                        (ToolActualEffectState::None, ToolOutcomeStatus::Applied)
                    }
                } else if payload.get("code").and_then(|v| v.as_str())
                    == Some("COMPETING_SESSION_CONFLICT")
                {
                    (
                        ToolActualEffectState::Uncertain {
                            reason: "COMPETING_SESSION_CONFLICT".to_string(),
                        },
                        ToolOutcomeStatus::Stale,
                    )
                } else {
                    (
                        ToolActualEffectState::NotAppliedVerified,
                        ToolOutcomeStatus::Unknown,
                    )
                };

                let mut receipt = ToolEffectReceipt {
                    schema_version: TOOL_EFFECT_RECEIPT_SCHEMA_VERSION.to_string(),
                    identity,
                    permission: ToolPermissionState::Admitted { admission_digest },
                    attempted: true,
                    actual_effect,
                    observed_outcome,
                    cached_replay: false,
                    fresh_proof: false,
                    rolled_back: false,
                    reconciliation_required: timed_out || observed_outcome.is_ambiguous(),
                    blind_retry_authorized: false,
                    replaced_by_invocation_id: None,
                    supersedes_invocation_id: None,
                    diagnostic: payload
                        .get("error")
                        .or_else(|| payload.get("reason"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    grants_readiness: false,
                };
                receipt.sanitize_with_secrets(&[]);
                if timed_out {
                    let key = uncertain_invocation_scope_key(&receipt.identity);
                    loop_state
                        .uncertain_tool_invocations
                        .insert(key, receipt.clone());
                }
                detail.tool_effect_receipts.push(receipt.clone());

                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::TOOL_FINISHED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "tool": tc.name,
                        "tool_call_id": tc.id,
                        "invocation_id": receipt.identity.invocation_id,
                        "ok": ok,
                        "timed_out": timed_out,
                        "working_state_generation": loop_state.working_state_generation,
                        "tool_effect_receipt": receipt,
                    }),
                )?;

                if paused_for_decision {
                    loop_state.chat_history.push(ChatMessage::tool_result(
                        &tc.id,
                        &tc.name,
                        payload.to_string(),
                    ));
                    return Ok(ToolStepOutcome::PauseForDecision);
                }

                if no_progress {
                    loop_state.chat_history.push(ChatMessage::tool_result(
                        &tc.id,
                        &tc.name,
                        payload.to_string(),
                    ));
                    return Ok(ToolStepOutcome::HaltNoProgress);
                }

                Ok(ToolStepOutcome::Continue(ChatMessage::tool_result(
                    &tc.id,
                    &tc.name,
                    payload.to_string(),
                )))
            }
        }
    }

    async fn execute_admitted_tool(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        canonical_target: Option<&Path>,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        tc: &ModelToolCall,
    ) -> Result<serde_json::Value> {
        let canonical_wt =
            fs::canonicalize(worktree_root).unwrap_or_else(|_| worktree_root.to_path_buf());
        match tc.name.as_str() {
            "read_file" => {
                let args: ReadFileArgs = serde_json::from_str(&tc.arguments_json)?;
                let target = canonical_target.ok_or_else(|| anyhow!("missing target"))?;
                execute_read_file(target, args.start_line, args.end_line)
            }
            "list_files" => {
                let args: ListFilesArgs =
                    serde_json::from_str(&tc.arguments_json).unwrap_or(ListFilesArgs {
                        path: None,
                        max_depth: None,
                    });
                let target = canonical_target.unwrap_or(&canonical_wt);
                execute_list_files(&canonical_wt, target, args.max_depth)
            }
            "search_files" => {
                let args: SearchFilesArgs = serde_json::from_str(&tc.arguments_json)?;
                let target = canonical_target.unwrap_or(&canonical_wt);
                execute_search_files(&canonical_wt, target, &args.query)
            }
            "write_file" => {
                let args: WriteFileArgs = serde_json::from_str(&tc.arguments_json)?;
                let target = canonical_target.ok_or_else(|| anyhow!("missing target"))?;
                let rel_path = target
                    .strip_prefix(&canonical_wt)
                    .unwrap_or(target)
                    .to_string_lossy()
                    .replace('\\', "/");
                let task_id = detail.summary.todo_id.as_deref().ok_or_else(|| {
                    anyhow!(
                        "EXECUTION_CUSTODY_MISSING: write_file requires an active Decapod task_id"
                    )
                })?;
                let outcome = self.kernel.execute_mediated_write(
                    repo_root,
                    &canonical_wt,
                    &detail.summary.agent_id,
                    task_id,
                    &rel_path,
                    &args.content,
                    &format!("pincher governed write_file: {}", args.path),
                )?;
                if !outcome.admitted || !outcome.governed_ready {
                    let denial = DeniedActionRecord {
                        denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                        tool: "write_file".to_string(),
                        code: outcome.cause.clone(),
                        reason: outcome.reason.clone(),
                        target: Some(args.path.clone()),
                        occurred_at: Utc::now(),
                        source_type: HostSourceType::Decapod,
                    };
                    detail.denied_actions.push(denial.clone());
                    detail.summary.denied_actions = detail.denied_actions.len();
                    self.emit(
                        repo_root,
                        detail,
                        loop_state,
                        event_types::ACTION_DENIED,
                        HostSourceType::Decapod,
                        HostFreshness::Fresh,
                        serde_json::json!({
                            "denial": denial,
                            "tool_call_id": tc.id,
                            "mediated_outcome": outcome,
                        }),
                    )?;
                    return Ok(serde_json::json!({
                        "ok": false,
                        "denied": true,
                        "code": outcome.cause,
                        "reason": outcome.reason,
                        "governed_ready": outcome.governed_ready,
                    }));
                }
                self.kernel.record_action_effect(
                    repo_root,
                    task_id,
                    &format!(
                        "[write_file] {} receipt={} witness={}",
                        args.path,
                        outcome.receipt_id.as_deref().unwrap_or("none"),
                        outcome.witness_digest.as_deref().unwrap_or("none"),
                    ),
                )?;
                Ok(serde_json::json!({
                    "ok": true,
                    "bytes_written": args.content.len(),
                    "governed_ready": outcome.governed_ready,
                    "receipt_id": outcome.receipt_id,
                    "receipt_sha256": outcome.receipt_sha256,
                    "witness_digest": outcome.witness_digest,
                    "boundary_qualification": outcome.boundary_qualification,
                }))
            }
            "edit_file" => {
                let args: EditFileArgs = serde_json::from_str(&tc.arguments_json)?;
                let target = canonical_target.ok_or_else(|| anyhow!("missing target"))?;
                let existing = fs::read_to_string(target)
                    .with_context(|| format!("failed to read {}", target.display()))?;
                if !existing.contains(&args.old_text) {
                    return Err(anyhow!("old_text was not found in {}", target.display()));
                }
                let replaced = existing.replacen(&args.old_text, &args.new_text, 1);
                let rel_path = target
                    .strip_prefix(&canonical_wt)
                    .unwrap_or(target)
                    .to_string_lossy()
                    .replace('\\', "/");
                let task_id = detail.summary.todo_id.as_deref().ok_or_else(|| {
                    anyhow!(
                        "EXECUTION_CUSTODY_MISSING: edit_file requires an active Decapod task_id"
                    )
                })?;
                let outcome = self.kernel.execute_mediated_write(
                    repo_root,
                    &canonical_wt,
                    &detail.summary.agent_id,
                    task_id,
                    &rel_path,
                    &replaced,
                    &format!("pincher governed edit_file: {}", args.path),
                )?;
                if !outcome.admitted || !outcome.governed_ready {
                    let denial = DeniedActionRecord {
                        denial_id: format!("den_{}", ulid::Ulid::new().to_string().to_lowercase()),
                        tool: "edit_file".to_string(),
                        code: outcome.cause.clone(),
                        reason: outcome.reason.clone(),
                        target: Some(args.path.clone()),
                        occurred_at: Utc::now(),
                        source_type: HostSourceType::Decapod,
                    };
                    detail.denied_actions.push(denial.clone());
                    detail.summary.denied_actions = detail.denied_actions.len();
                    self.emit(
                        repo_root,
                        detail,
                        loop_state,
                        event_types::ACTION_DENIED,
                        HostSourceType::Decapod,
                        HostFreshness::Fresh,
                        serde_json::json!({
                            "denial": denial,
                            "tool_call_id": tc.id,
                            "mediated_outcome": outcome,
                        }),
                    )?;
                    return Ok(serde_json::json!({
                        "ok": false,
                        "denied": true,
                        "code": outcome.cause,
                        "reason": outcome.reason,
                        "governed_ready": outcome.governed_ready,
                    }));
                }
                self.kernel.record_action_effect(
                    repo_root,
                    task_id,
                    &format!(
                        "[edit_file] {} receipt={} witness={}",
                        args.path,
                        outcome.receipt_id.as_deref().unwrap_or("none"),
                        outcome.witness_digest.as_deref().unwrap_or("none"),
                    ),
                )?;
                Ok(serde_json::json!({
                    "ok": true,
                    "bytes_written": replaced.len(),
                    "governed_ready": outcome.governed_ready,
                    "receipt_id": outcome.receipt_id,
                    "receipt_sha256": outcome.receipt_sha256,
                    "witness_digest": outcome.witness_digest,
                    "boundary_qualification": outcome.boundary_qualification,
                }))
            }
            "run_command" => {
                let args: RunCommandArgs = serde_json::from_str(&tc.arguments_json)?;
                let out = execute_run_command(
                    &canonical_wt,
                    &args.command,
                    &args.args,
                    self.command_timeout_secs,
                )
                .await?;
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::COMMAND_OUTPUT,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "command": args.command,
                        "args": args.args,
                        "success": out.success,
                        "exit_code": out.exit_code,
                        "timed_out": out.timed_out,
                        "stdout": out.stdout,
                        "stderr": out.stderr,
                    }),
                )?;
                Ok(serde_json::json!({
                    "ok": out.success,
                    "exit_code": out.exit_code,
                    "timed_out": out.timed_out,
                    "wall_clock_ms": out.wall_clock_ms,
                    "sandbox_cpu_ms": out.sandbox_cpu_ms,
                    "stdout": out.stdout,
                    "stderr": out.stderr,
                }))
            }
            "review_spec" => {
                let args: ReviewSpecArgs = serde_json::from_str(&tc.arguments_json)?;
                match self.kernel.record_spec_review(
                    repo_root,
                    worktree_root,
                    &detail.summary.agent_id,
                    &args.path,
                    &args.disposition,
                    &args.reason,
                ) {
                    Ok(()) => Ok(serde_json::json!({
                        "ok": true,
                        "path": args.path,
                        "disposition": args.disposition,
                    })),
                    Err(err) => Ok(serde_json::json!({
                        "ok": false,
                        "path": args.path,
                        "disposition": args.disposition,
                        "error": redact_secrets(&err.to_string()),
                    })),
                }
            }
            "validate_and_commit" => {
                let args: ValidateAndCommitArgs = serde_json::from_str(&tc.arguments_json)?;
                self.transition_state(
                    repo_root,
                    detail,
                    loop_state,
                    HostRunState::Verifying,
                    HostSourceType::Decapod,
                )?;
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::VALIDATION_STARTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    serde_json::json!({ "commit_message": redact_secrets(&args.commit_message) }),
                )?;
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::PROOF_PENDING,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    serde_json::json!({ "summary": redact_secrets(&args.summary) }),
                )?;

                let task_id = detail
                    .summary
                    .todo_id
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string());

                // Competing-session guard BEFORE validation (#28): if another
                // session displaced this run's lease or bumped lease_generation,
                // fail closed as `Uncertain` without running or claiming proof.
                self.require_process_claim(repo_root, detail, loop_state)?;
                if let Some(bound_gen) = loop_state.bound_lease_generation
                    && let Some(live_gen) = self
                        .kernel
                        .current_task_lease_generation(repo_root, &task_id)
                    && live_gen != bound_gen
                {
                    let reason = format!(
                        "COMPETING_SESSION_CONFLICT: task `{task_id}` lease_generation moved from {bound_gen} to {live_gen}; refusing validation under displaced custody"
                    );
                    detail.summary.authoritative = true;
                    detail.summary.authority_status = AuthorityStatus::Blocked;
                    detail.summary.proof_applicability = ProofApplicability::Stale;
                    detail.summary.outcome_state = Some(AutonomousOutcomeState::Uncertain);
                    detail.summary.disposition = Some("competing_session_conflict".to_string());
                    detail.summary.error_message = Some(reason.clone());
                    self.transition_state(
                        repo_root,
                        detail,
                        loop_state,
                        HostRunState::Blocked,
                        HostSourceType::Decapod,
                    )?;
                    return Ok(serde_json::json!({
                        "ok": false,
                        "passed": false,
                        "no_progress": true,
                        "outcome_state": AutonomousOutcomeState::Uncertain.as_str(),
                        "code": "COMPETING_SESSION_CONFLICT",
                        "reason": reason,
                    }));
                }

                let mut outcome = self.kernel.checkpoint_and_validate(
                    repo_root,
                    &canonical_wt,
                    &detail.summary.agent_id,
                    &task_id,
                    &args.commit_message,
                    &args.summary,
                    loop_state.run_project_tests,
                )?;

                // Autonomous recovery for ordinary, agent-recoverable Decapod
                // blockers (e.g. OUT_OF_SYNC_SPECS, SESSION_REQUIRED,
                // EXECUTION_CUSTODY_STALE, monotonic SOURCE_CONTRACT_CHANGED /
                // STALE_COMMAND_CONTRACT) — bounded to 1 retry, ZERO terminal
                // CLI handoffs to humans (#19, #28).
                // NEVER attempts recovery on ExternalBlocked or contract weakening!
                let initially_verified = outcome.validation.passed
                    && outcome.proof.verified
                    && outcome.validation.authority_status == AuthorityStatus::VerifiedCurrent
                    && outcome.proof.proof_applicability == ProofApplicability::Current
                    && outcome.validation.kernel_receipt_sha256.is_some();
                if !initially_verified
                    && outcome.validation.outcome_state != AutonomousOutcomeState::ExternalBlocked
                    && let Some(recoverable_code) =
                        detect_recoverable_blocker(&outcome.validation.failures)
                    && self
                        .require_process_claim(repo_root, detail, loop_state)
                        .is_ok()
                    && let Ok(rec) = self.kernel.recover_ordinary_blocker(
                        repo_root,
                        &canonical_wt,
                        &detail.summary.agent_id,
                        &task_id,
                        recoverable_code,
                    )
                    && rec.recovered
                {
                    if matches!(
                        rec.action_taken.as_str(),
                        "todo.renew_lease" | "workspace.reattach"
                    ) && !self.kernel.requires_claim_generation(repo_root)
                    {
                        loop_state.bound_lease_generation = self
                            .kernel
                            .current_task_lease_generation(repo_root, &task_id);
                    }
                    self.require_process_claim(repo_root, detail, loop_state)?;
                    let _ = self.kernel.record_action_effect(
                        repo_root,
                        &task_id,
                        &format!(
                            "[pincher:recovery] blocker={} action={} detail={}",
                            rec.blocker_code, rec.action_taken, rec.detail
                        ),
                    );
                    outcome = self.kernel.checkpoint_and_validate(
                        repo_root,
                        &canonical_wt,
                        &detail.summary.agent_id,
                        &task_id,
                        &args.commit_message,
                        &args.summary,
                        loop_state.run_project_tests,
                    )?;
                }

                self.require_process_claim(repo_root, detail, loop_state)?;
                // Independent canonical readback & freshness check BEFORE
                // admitting completion (#28): rejects stale/replayed results,
                // moved HEAD, dirty tree, base drift, or competing-session race!
                let pre_freshness_verified = outcome.validation.passed
                    && outcome.proof.verified
                    && outcome.validation.authority_status == AuthorityStatus::VerifiedCurrent
                    && outcome.proof.proof_applicability == ProofApplicability::Current
                    && outcome.validation.kernel_receipt_sha256.is_some();
                if pre_freshness_verified
                    && let Err((fresh_state, fresh_reason)) = verify_validation_outcome_freshness(
                        repo_root,
                        &canonical_wt,
                        &detail.summary.agent_id,
                        &task_id,
                        loop_state.bound_lease_generation,
                        &outcome,
                    )
                {
                    outcome.validation.passed = false;
                    outcome.proof.verified = false;
                    outcome.validation.publication_ready = false;
                    outcome.proof.publication_ready = false;
                    outcome.validation.outcome_state = fresh_state;
                    outcome.validation.authority_status =
                        if fresh_state == AutonomousOutcomeState::Denied {
                            AuthorityStatus::Unverified
                        } else {
                            AuthorityStatus::Historical
                        };
                    outcome.proof.authority_status = outcome.validation.authority_status;
                    outcome.validation.proof_applicability =
                        if fresh_state == AutonomousOutcomeState::Denied {
                            ProofApplicability::Denied
                        } else {
                            ProofApplicability::Stale
                        };
                    outcome.proof.proof_applicability = outcome.validation.proof_applicability;
                    outcome.validation.fail_count = outcome.validation.fail_count.saturating_add(1);
                    outcome.validation.failures.push(fresh_reason);
                }

                let canonically_verified =
                    self.record_validation_outcome(repo_root, detail, loop_state, &outcome)?;

                if canonically_verified {
                    Ok(serde_json::json!({
                        "ok": true,
                        "passed": true,
                        "outcome_state": AutonomousOutcomeState::Completed.as_str(),
                        "candidate_sha": outcome.candidate_sha,
                        "checkpoint_id": outcome.checkpoint_id,
                        "kernel_receipt_id": outcome.validation.kernel_receipt_id,
                        "kernel_receipt_sha256": outcome.validation.kernel_receipt_sha256,
                        "validation_scope": outcome.validation.validation_scope,
                        "publication_ready": outcome.validation.publication_ready,
                        "authority_status": outcome.validation.authority_status.as_str(),
                        "proof_applicability": outcome.proof.proof_applicability.as_str(),
                        "pass_count": outcome.validation.pass_count,
                    }))
                } else {
                    // 1. Check for genuine explicit authority gate (Cloud portal gate,
                    //    explicit POLICY_TRANSITION_REQUIRED / HUMAN_AUTHORIZATION_REQUIRED,
                    //    or opted-in NEEDS_PLAN_APPROVAL). NEVER routes normal local
                    //    machine-adjudicated contract transitions to passkey/WebAuthn (#28)!
                    if let Some(decision) = extract_irreducible_gate(repo_root, detail, &outcome) {
                        let decision_id = decision.decision_id.clone();
                        let is_cloud_gate =
                            decision.consent_channel.as_deref() == Some("cloud_portal");
                        detail.pending_decisions.push(decision.clone());
                        detail.summary.pending_decisions = detail
                            .pending_decisions
                            .iter()
                            .filter(|d| !d.resolved)
                            .count();
                        detail.summary.outcome_state = Some(if is_cloud_gate {
                            AutonomousOutcomeState::ExternalBlocked
                        } else {
                            AutonomousOutcomeState::Pending
                        });
                        detail.summary.disposition = Some(if is_cloud_gate {
                            "external_blocked".to_string()
                        } else {
                            "awaiting_human_decision".to_string()
                        });
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::APPROVAL_REQUESTED,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({ "decision": decision }),
                        )?;
                        self.transition_state(
                            repo_root,
                            detail,
                            loop_state,
                            HostRunState::AwaitingApproval,
                            HostSourceType::Decapod,
                        )?;
                        return Ok(serde_json::json!({
                            "ok": false,
                            "passed": false,
                            "paused_for_decision": true,
                            "decision_id": decision_id,
                            "status": "awaiting_approval",
                            "outcome_state": detail.summary.effective_outcome_state().as_str(),
                            "authority_status": outcome.validation.authority_status.as_str(),
                            "proof_applicability": outcome.proof.proof_applicability.as_str(),
                            "candidate_sha": outcome.candidate_sha,
                            "failures": outcome.validation.failures,
                        }));
                    }

                    // 2. Genuine external permission/authority/credential/controller
                    //    denials MUST halt fail-closed in `ExternalBlocked` — NEVER
                    //    reinterpreted as an ordinary retry or fabricated approval (#28).
                    if outcome.validation.outcome_state == AutonomousOutcomeState::ExternalBlocked {
                        detail.summary.outcome_state =
                            Some(AutonomousOutcomeState::ExternalBlocked);
                        detail.summary.disposition = Some("external_blocked".to_string());
                        self.transition_state(
                            repo_root,
                            detail,
                            loop_state,
                            HostRunState::Blocked,
                            HostSourceType::Decapod,
                        )?;
                        return Ok(serde_json::json!({
                            "ok": false,
                            "passed": false,
                            "no_progress": true,
                            "outcome_state": AutonomousOutcomeState::ExternalBlocked.as_str(),
                            "disposition": "external_blocked",
                            "authority_status": outcome.validation.authority_status.as_str(),
                            "proof_applicability": outcome.proof.proof_applicability.as_str(),
                            "candidate_sha": outcome.candidate_sha,
                            "failures": outcome.validation.failures,
                            "instruction": "External permission or authority denial encountered; halting fail-closed in external_blocked without retrying or fabricating approval."
                        }));
                    }

                    // 3. Competing sessions, stale/replayed results, or base drift MUST
                    //    halt fail-closed in `Uncertain` until fresh reconciliation (#28).
                    if outcome.validation.outcome_state == AutonomousOutcomeState::Uncertain {
                        detail.summary.outcome_state = Some(AutonomousOutcomeState::Uncertain);
                        detail.summary.disposition =
                            Some("uncertain_reconciliation_required".to_string());
                        self.transition_state(
                            repo_root,
                            detail,
                            loop_state,
                            HostRunState::Blocked,
                            HostSourceType::Decapod,
                        )?;
                        return Ok(serde_json::json!({
                            "ok": false,
                            "passed": false,
                            "no_progress": true,
                            "outcome_state": AutonomousOutcomeState::Uncertain.as_str(),
                            "disposition": "uncertain_reconciliation_required",
                            "authority_status": outcome.validation.authority_status.as_str(),
                            "proof_applicability": outcome.proof.proof_applicability.as_str(),
                            "candidate_sha": outcome.candidate_sha,
                            "failures": outcome.validation.failures,
                            "instruction": "Canonical state is uncertain (competing session, stale/replayed result, or base drift); reconcile before proceeding."
                        }));
                    }

                    let blocker_fp = short_digest(&outcome.validation.failures.join("\n"));
                    let current_fp = (blocker_fp.clone(), outcome.candidate_sha.clone());
                    let is_no_progress =
                        loop_state.last_validation_fingerprint.as_ref() == Some(&current_fp);
                    if is_no_progress {
                        loop_state.repeated_validation_count =
                            loop_state.repeated_validation_count.saturating_add(1);
                        detail.summary.disposition = Some("no_progress".to_string());
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::RUN_NO_PROGRESS,
                            HostSourceType::Decapod,
                            HostFreshness::Fresh,
                            serde_json::json!({
                                "disposition": "no_progress",
                                "blocker_fingerprint": blocker_fp,
                                "worktree_head": outcome.candidate_sha,
                                "repeated_count": loop_state.repeated_validation_count,
                                "failures": outcome.validation.failures,
                            }),
                        )?;
                        let no_prog_obs = ProgressObservation {
                            kind: ProgressObservationKind::TerminalBlocker,
                            delta: ProgressDeltaKind::NoProgressUnchangedRetry,
                            attempt: loop_state.repeated_validation_count.max(1),
                            summary: format!(
                                "Unchanged retry detected (blocker_fp={blocker_fp}); halting cleanly"
                            ),
                            candidate_sha: Some(outcome.candidate_sha.clone()),
                            evidence_refs: vec![format!("blocker:{blocker_fp}")],
                            limitations: outcome.validation.failures.clone(),
                            grants_readiness: false,
                        };
                        let no_prog_payload =
                            serde_json::to_value(&no_prog_obs).unwrap_or_default();
                        self.emit(
                            repo_root,
                            detail,
                            loop_state,
                            event_types::PROGRESS_OBSERVED,
                            HostSourceType::Pincher,
                            HostFreshness::Fresh,
                            no_prog_payload,
                        )?;
                        self.transition_state(
                            repo_root,
                            detail,
                            loop_state,
                            HostRunState::Blocked,
                            HostSourceType::Decapod,
                        )?;
                        return Ok(serde_json::json!({
                            "ok": false,
                            "passed": false,
                            "no_progress": true,
                            "disposition": "no_progress",
                            "outcome_state": outcome.validation.outcome_state.as_str(),
                            "blocker_fingerprint": blocker_fp,
                            "worktree_head": outcome.candidate_sha,
                            "authority_status": outcome.validation.authority_status.as_str(),
                            "proof_applicability": outcome.proof.proof_applicability.as_str(),
                            "publication_ready": outcome.validation.publication_ready,
                            "candidate_sha": outcome.candidate_sha,
                            "failures": outcome.validation.failures,
                            "instruction": "No progress detected: identical validation failure fingerprint and worktree HEAD repeated across repair iterations. Halting cleanly."
                        }));
                    }
                    loop_state.last_validation_fingerprint = Some(current_fp);
                    loop_state.repeated_validation_count = 0;

                    let next_state = match outcome.validation.outcome_state {
                        AutonomousOutcomeState::AutonomousRemediation => HostRunState::Active,
                        AutonomousOutcomeState::Denied
                        | AutonomousOutcomeState::ExternalBlocked
                        | AutonomousOutcomeState::Uncertain => HostRunState::Blocked,
                        _ if outcome.validation.authority_status == AuthorityStatus::Blocked => {
                            HostRunState::Blocked
                        }
                        _ => HostRunState::Active,
                    };
                    if outcome.validation.outcome_state
                        == AutonomousOutcomeState::AutonomousRemediation
                    {
                        detail.summary.disposition = Some("autonomous_remediation".to_string());
                    }
                    self.transition_state(
                        repo_root,
                        detail,
                        loop_state,
                        next_state,
                        HostSourceType::Decapod,
                    )?;
                    Ok(serde_json::json!({
                        "ok": false,
                        "passed": false,
                        "outcome_state": outcome.validation.outcome_state.as_str(),
                        "authority_status": outcome.validation.authority_status.as_str(),
                        "proof_applicability": outcome.proof.proof_applicability.as_str(),
                        "publication_ready": outcome.validation.publication_ready,
                        "candidate_sha": outcome.candidate_sha,
                        "failures": outcome.validation.failures,
                        "instruction": "Decapod validation did not pass. Inspect the exact Decapod failures, repair the root cause without weakening accepted checks, and call validate_and_commit again."
                    }))
                }
            }
            other => Err(anyhow!("unknown tool `{other}`")),
        }
    }

    fn ensure_worktree_for_resume(&self, repo_root: &Path, detail: &mut RunDetail) -> Result<()> {
        if let Some(ref wt) = detail.summary.worktree_path
            && Path::new(wt).exists()
        {
            detail.summary.head_sha = git_rev_parse_head(Path::new(wt)).ok();
            return Ok(());
        }
        let task_id = detail
            .summary
            .todo_id
            .clone()
            .ok_or_else(|| anyhow!("cannot re-ensure worktree without a Decapod todo_id"))?;
        let handle = self.kernel.ensure_isolated_worktree(
            repo_root,
            &detail.summary.agent_id,
            &task_id,
            &detail.summary.intent,
        )?;
        detail.summary.worktree_path = Some(handle.worktree_path.to_string_lossy().to_string());
        detail.summary.branch = Some(handle.branch);
        detail.summary.head_sha = Some(handle.head_sha);
        Ok(())
    }

    fn load_and_reconcile_detail(
        &self,
        repo_root: &Path,
        run_id: &str,
    ) -> Result<Option<RunDetail>> {
        let Some(mut detail) = self
            .event_store
            .load_observation_snapshot(repo_root, run_id)?
            .filter(|detail| detail.summary.run_id == run_id)
        else {
            return Ok(None);
        };
        self.reconcile_in_place(repo_root, &mut detail);
        Ok(Some(detail))
    }

    fn reconcile_in_place(&self, repo_root: &Path, detail: &mut RunDetail) {
        if detail.summary.request_mode == RequestMode::ReadOnly {
            detail.summary.authoritative = false;
            detail.summary.authority_status = AuthorityStatus::Unverified;
            detail.summary.proof_applicability = ProofApplicability::Missing;
            detail.summary.publication_ready = false;
            detail.summary.freshness = if repo_root.exists() {
                HostFreshness::Fresh
            } else {
                HostFreshness::Unavailable
            };
            detail.summary.head_sha = git_rev_parse_head(repo_root).ok();
            detail.summary.candidate_tree_sha = git_rev_parse_tree(repo_root).ok();
            detail.summary.active_target = Some(
                crate::host_contract::DispatchTargetIdentity::from_run_detail(
                    detail,
                    None,
                    detail.orchestration_route.as_ref(),
                ),
            );
            return;
        }

        // Prompt-blocked, egress-blocked, read-only-init-blocked, or completed
        // natural-language init-repo runs never created a worktree; preserve their
        // authoritative disposition cleanly.
        if detail.summary.todo_id.is_none()
            && (matches!(
                detail.summary.disposition.as_deref(),
                Some(
                    "initialized"
                        | "already_managed"
                        | "refused"
                        | "egress_violation"
                        | "read_only_denied"
                )
            ) || (detail.summary.state == HostRunState::Blocked
                && detail.denied_actions.iter().any(|d| {
                    matches!(
                        d.code.as_str(),
                        "PROMPT_BLOCKED"
                            | "LOCAL_ONLY_EGRESS_VIOLATION"
                            | "READ_ONLY_INQUIRY_MUTATION_DENIED"
                            | "CROSS_REPO_PRECONDITION_FAILED"
                            | "CROSS_REPO_PRECONDITION_CONFLICT"
                            | "CROSS_REPO_PRECONDITION_ABSTAINED"
                    )
                })))
        {
            detail.summary.authoritative = true;
            detail.summary.publication_ready = false;
            detail.summary.freshness = HostFreshness::Fresh;
            detail.summary.active_target = Some(
                crate::host_contract::DispatchTargetIdentity::from_run_detail(
                    detail,
                    None,
                    detail.orchestration_route.as_ref(),
                ),
            );
            return;
        }

        let wt = detail.summary.worktree_path.as_deref().map(Path::new);
        let rec = self.kernel.reconcile_run_authority(
            repo_root,
            wt,
            detail.summary.todo_id.as_deref(),
            detail.validations.last(),
            detail.proofs.last(),
        );
        detail.summary.authoritative = rec.authoritative;
        detail.summary.authority_status = rec.authority_status;
        detail.summary.proof_applicability = rec.proof_applicability;
        detail.summary.publication_ready = rec.publication_ready;
        detail.summary.validation_scope = rec.validation_scope;
        detail.summary.kernel_receipt_id = rec.kernel_receipt_id;
        detail.summary.kernel_receipt_sha256 = rec.kernel_receipt_sha256;
        detail.summary.freshness = rec.freshness;
        if rec.ready_verified {
            detail.summary.outcome_state = Some(AutonomousOutcomeState::Completed);
        } else if detail.summary.disposition.as_deref() == Some("external_blocked") {
            detail.summary.outcome_state = Some(AutonomousOutcomeState::ExternalBlocked);
        } else if detail.summary.disposition.as_deref() == Some("turn_limit_reached")
            && rec.outcome_state != AutonomousOutcomeState::Uncertain
        {
            detail.summary.outcome_state = Some(AutonomousOutcomeState::Pending);
        } else if detail.summary.state == HostRunState::AwaitingApproval
            && detail.pending_decisions.iter().any(|d| !d.resolved)
        {
            let has_cloud_pending = detail
                .pending_decisions
                .iter()
                .any(|d| !d.resolved && d.consent_channel.as_deref() == Some("cloud_portal"));
            detail.summary.outcome_state = Some(if has_cloud_pending {
                AutonomousOutcomeState::ExternalBlocked
            } else {
                AutonomousOutcomeState::Pending
            });
        } else {
            detail.summary.outcome_state = Some(rec.outcome_state);
        }
        if rec.head_sha.is_some() {
            detail.summary.head_sha = rec.head_sha;
        }
        if rec.candidate_tree_sha.is_some() {
            detail.summary.candidate_tree_sha = rec.candidate_tree_sha;
        }
        if rec.accepted_base_sha.is_some() {
            detail.summary.accepted_base_sha = rec.accepted_base_sha;
        }
        if let Some(ref reason) = rec.reason
            && !rec.ready_verified
            && (detail.summary.error_message.is_none()
                || reason.contains("COMPETING_SESSION_CONFLICT")
                || rec.outcome_state == AutonomousOutcomeState::Uncertain
                || matches!(
                    rec.proof_applicability,
                    ProofApplicability::Historical
                        | ProofApplicability::Stale
                        | ProofApplicability::Denied
                        | ProofApplicability::Unavailable
                ))
        {
            detail.summary.error_message = Some(reason.clone());
        }

        // NEVER allow a stale, forged, missing, or historical observation to
        // claim Ready unless Decapod confirms an exact-candidate canonical receipt!
        if detail.summary.state == HostRunState::Ready && !rec.ready_verified {
            detail.summary.state = HostRunState::Interrupted;
            detail.summary.proof_verified = Some(false);
            detail.summary.freshness = HostFreshness::Stale;
            if detail.summary.outcome_state == Some(AutonomousOutcomeState::Completed) {
                detail.summary.outcome_state = Some(rec.outcome_state);
            }
        }

        let live_wt_exists = detail
            .summary
            .worktree_path
            .as_deref()
            .map(|p| Path::new(p).exists());
        detail.summary.active_target = Some(
            crate::host_contract::DispatchTargetIdentity::from_run_detail(
                detail,
                live_wt_exists,
                detail.orchestration_route.as_ref(),
            ),
        );
        let refreshed_lifecycle =
            ConciseLifecycleResponse::from_run_detail(detail, detail.orchestration_route.as_ref());
        if let Some(ref posture) = refreshed_lifecycle.usage_posture {
            detail.usage_posture = Some(posture.clone());
        }
        detail.concise_lifecycle = Some(refreshed_lifecycle);
    }

    fn loop_state_path(&self, repo_root: &Path, run_id: &str) -> PathBuf {
        self.event_store
            .repo_runs_dir(repo_root)
            .join(format!("{run_id}.loop.json"))
    }

    fn load_loop_state(&self, repo_root: &Path, run_id: &str) -> Result<PersistedLoopState> {
        let path = self.loop_state_path(repo_root, run_id);
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("missing loop state for run `{run_id}`"))?;
        let state: PersistedLoopState = serde_json::from_str(&raw)?;
        // Never append over a fallen-behind checkpoint or a forked journal
        // from a previous writer. Preserve both files for reconciliation.
        let events = self.event_store.read_events(repo_root, run_id, None)?;
        if events
            .last()
            .is_some_and(|last| last.sequence >= state.next_seq)
            || events
                .windows(2)
                .any(|pair| pair[0].sequence >= pair[1].sequence)
        {
            return Err(RuntimeActionError::conflict(
                "RUN_JOURNAL_CONFLICT",
                "The run journal and its checkpoint disagree. Reconcile the saved run before continuing.",
            ).into());
        }
        Ok(state)
    }

    fn persist_state(
        &self,
        repo_root: &Path,
        detail: &RunDetail,
        loop_state: &PersistedLoopState,
    ) -> Result<()> {
        let mut detail_to_save = detail.clone();
        let live_wt_exists = detail_to_save
            .summary
            .worktree_path
            .as_deref()
            .map(|p| Path::new(p).exists());
        detail_to_save.summary.active_target = Some(
            crate::host_contract::DispatchTargetIdentity::from_run_detail(
                &detail_to_save,
                live_wt_exists,
                detail_to_save.orchestration_route.as_ref(),
            ),
        );
        self.event_store
            .save_observation_snapshot(repo_root, &detail_to_save)?;
        let path = self.loop_state_path(repo_root, &detail.summary.run_id);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("loop.json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(loop_state)?)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    fn transition_state(
        &self,
        repo_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        next: HostRunState,
        source_type: HostSourceType,
    ) -> Result<()> {
        let prev = detail.summary.state;
        if prev == next {
            return Ok(());
        }
        detail.summary.state = next;
        detail.summary.updated_at = Utc::now();
        self.emit(
            repo_root,
            detail,
            loop_state,
            event_types::RUN_STATE_CHANGED,
            source_type,
            HostFreshness::Fresh,
            serde_json::json!({
                "from": prev.as_str(),
                "to": next.as_str(),
            }),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn emit(
        &self,
        repo_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        event_type: &str,
        source_type: HostSourceType,
        freshness: HostFreshness,
        payload: serde_json::Value,
    ) -> Result<()> {
        let seq = loop_state.next_seq;
        loop_state.next_seq = loop_state.next_seq.saturating_add(1);
        let event = HostEvent::new(
            seq,
            event_type,
            source_type,
            freshness,
            &detail.summary.intent_id,
            &detail.summary.run_id,
            format!("corr_{}", detail.summary.run_id),
            None,
            &detail.summary.agent_id,
            detail.summary.todo_id.clone(),
            detail.summary.work_unit_id.clone(),
            &detail.summary.transport,
            payload,
        )
        .with_inference_binding(detail.summary.inference_binding.clone());
        self.event_store.append_event(repo_root, &event)?;
        detail.summary.event_count = seq;
        detail.summary.updated_at = event.source_timestamp;
        let _ = self.event_tx.send(event);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn hydrate_inquisition_for_run(
        &self,
        repo_root: &Path,
        ctx_root: &Path,
        agent_id: &str,
        task_id: &str,
        _intent: &str,
        current_head_sha: Option<&str>,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        ctx_bundle: &mut BoundedContextBundle,
    ) -> Result<()> {
        let mut capsule = match self
            .kernel
            .hydrate_inquisition_capsule(ctx_root, agent_id, task_id)
        {
            Ok(cap) => cap,
            Err(err) => {
                let anchor = current_head_sha.map(|sha| {
                    SdlcRevisionAnchor::new(detail.summary.repo_path.clone(), sha, "sha1")
                });
                InquisitionContextCapsule::unavailable(
                    anchor,
                    format!(
                        "inquisition hydration failed: {}",
                        redact_secrets(&err.to_string())
                    ),
                )
            }
        };

        // Strict non-readiness invariant (#40): Inquisition capsules NEVER grant readiness.
        capsule.grants_readiness = false;
        let verdict = current_head_sha.map(|head| {
            let expectation = SdlcFreshnessExpectation {
                expected_repo_id: if self.kernel.transport() == GovernanceTransport::ProcessCliRpc {
                    // An empty expectation deliberately yields Missing, never Fresh.
                    capsule
                        .anchor
                        .as_ref()
                        .and_then(|_| self.kernel.observe_inquisition_repo_id(ctx_root, head))
                        .unwrap_or_default()
                } else {
                    detail.summary.repo_path.clone()
                },
                expected_commit_sha: head.to_string(),
                expected_hash_alg: "sha1".to_string(),
                max_ttl_seconds: None,
                evaluated_at: Utc::now(),
            };
            capsule.reconcile_freshness(&expectation)
        });

        let capsule_freshness = match capsule.freshness {
            SdlcFreshnessStatus::Fresh => HostFreshness::Fresh,
            SdlcFreshnessStatus::Unavailable => HostFreshness::Unavailable,
            SdlcFreshnessStatus::Stale
            | SdlcFreshnessStatus::Missing
            | SdlcFreshnessStatus::Mismatch => HostFreshness::Stale,
        };

        loop_state.sdlc_observations = capsule.sdlc_observations.clone();
        detail.inquisition_capsule = Some(capsule.clone());
        ctx_bundle.inquisition_capsule = Some(capsule.clone());

        self.emit(
            repo_root,
            detail,
            loop_state,
            event_types::INQUISITION_CAPSULE_HYDRATED,
            HostSourceType::Decapod,
            capsule_freshness,
            serde_json::json!({
                "capsule_digest": capsule.capsule_digest,
                "freshness": capsule.freshness,
                "handoff_status": capsule.handoff.status,
                "impact_status": capsule.impact.status,
                "observation_count": capsule.sdlc_observations.len(),
                "unavailable_surfaces": capsule.unavailable_surfaces,
                "has_stale_or_mismatched_sdlc": capsule.has_stale_or_mismatched_sdlc(),
                "grants_readiness": false,
            }),
        )?;

        if !capsule.sdlc_observations.is_empty() {
            let fresh_count = capsule
                .sdlc_observations
                .iter()
                .filter(|o| o.freshness == SdlcFreshnessStatus::Fresh)
                .count();
            let stale_count = capsule
                .sdlc_observations
                .iter()
                .filter(|o| o.freshness == SdlcFreshnessStatus::Stale)
                .count();
            let missing_count = capsule
                .sdlc_observations
                .iter()
                .filter(|o| o.freshness == SdlcFreshnessStatus::Missing)
                .count();
            let mismatch_count = capsule
                .sdlc_observations
                .iter()
                .filter(|o| o.freshness == SdlcFreshnessStatus::Mismatch)
                .count();
            let sdlc_freshness = if stale_count > 0 || missing_count > 0 || mismatch_count > 0 {
                HostFreshness::Stale
            } else {
                HostFreshness::Fresh
            };
            self.emit(
                repo_root,
                detail,
                loop_state,
                event_types::SDLC_FRESHNESS_CHECKED,
                HostSourceType::Decapod,
                sdlc_freshness,
                serde_json::json!({
                    "expected_commit_sha": current_head_sha,
                    "verdict": verdict,
                    "fresh": fresh_count,
                    "stale": stale_count,
                    "missing": missing_count,
                    "mismatch": mismatch_count,
                    "unsafe_transition_blocked": stale_count > 0 || missing_count > 0 || mismatch_count > 0,
                }),
            )?;
        }

        Ok(())
    }

    fn build_custody_binding(&self, detail: &RunDetail) -> CustodyBinding {
        CustodyBinding {
            repository: RepositoryRef::new(detail.summary.repo_path.clone()).ok(),
            session: SessionRef::new(format!("sess_{}", detail.summary.agent_id)).ok(),
            task: TaskRef::new(
                detail
                    .summary
                    .todo_id
                    .clone()
                    .unwrap_or_else(|| "unbound".to_string()),
            )
            .ok(),
            work_unit: WorkUnitRef::new(
                detail
                    .summary
                    .work_unit_id
                    .clone()
                    .unwrap_or_else(|| format!("wu_{}", detail.summary.run_id)),
            )
            .ok(),
            workspace: WorkspaceRef::new(
                detail
                    .summary
                    .worktree_path
                    .clone()
                    .unwrap_or_else(|| detail.summary.repo_path.clone()),
            )
            .ok(),
        }
    }

    fn build_turn_limit_summary(
        &self,
        detail: &RunDetail,
        loop_state: &PersistedLoopState,
    ) -> TurnLimitSummary {
        let last_confirmed_change = detail
            .tool_effect_receipts
            .iter()
            .rev()
            .find(|r| {
                matches!(r.actual_effect, ToolActualEffectState::Applied { .. })
                    && r.identity.work_scope.is_mutating()
            })
            .map(|r| match &r.actual_effect {
                ToolActualEffectState::Applied {
                    effect_sha256: Some(sha),
                    ..
                } => format!(
                    "{}:{} (invocation={}, sha256={})",
                    r.identity.tool_name,
                    r.identity.work_scope.canonical_label(),
                    r.identity.invocation_id,
                    sha
                ),
                _ => format!(
                    "{}:{} (invocation={})",
                    r.identity.tool_name,
                    r.identity.work_scope.canonical_label(),
                    r.identity.invocation_id
                ),
            })
            .or_else(|| {
                detail
                    .modified_files
                    .last()
                    .map(|f| format!("modified_file:{f}"))
            })
            .unwrap_or_else(|| "none".to_string());

        let mut remaining_obligations = Vec::new();
        for d in detail.pending_decisions.iter().filter(|d| !d.resolved) {
            remaining_obligations.push(format!("resolve_decision:{}:{}", d.decision_id, d.title));
        }
        for d in &detail.denied_actions {
            remaining_obligations.push(format!("address_denial:{}:{}", d.code, d.tool));
        }
        for f in &detail.modified_files {
            remaining_obligations.push(format!("verify_modified_file:{f}"));
        }
        if !detail.summary.validation_passed.unwrap_or(false)
            || !detail.summary.proof_verified.unwrap_or(false)
        {
            remaining_obligations.push("run_validation:validate_and_commit".to_string());
        }
        if remaining_obligations.is_empty() {
            remaining_obligations.push("complete_unfinished_work".to_string());
        }
        remaining_obligations.sort();
        remaining_obligations.dedup();

        let allowed_next_step = "authorize_continuation_turn_allowance".to_string();
        let message = format!(
            "turn_limit_reached: consumed {}/{} turns; last_confirmed_change={}; remaining_obligation={}; next_step={}",
            loop_state.turns_consumed,
            loop_state.max_turns,
            last_confirmed_change,
            remaining_obligations.join(", "),
            allowed_next_step
        );
        TurnLimitSummary {
            message,
            last_confirmed_change,
            remaining_obligations,
            allowed_next_step,
        }
    }

    fn build_zero_transcript_handoff(
        &self,
        detail: &RunDetail,
        loop_state: &PersistedLoopState,
        terminal_state: &str,
        trigger_reason: Option<&str>,
    ) -> Result<HandoffEnvelopeV2> {
        let mut evidence_refs = Vec::new();
        for p in &detail.proofs {
            evidence_refs.extend(p.evidence_refs.iter().cloned());
        }
        for v in &detail.validations {
            if let Some(ref rcpt) = v.kernel_receipt_id {
                evidence_refs.push(format!("validation:{rcpt}"));
            }
        }
        for r in &detail.decision_receipts {
            evidence_refs.push(format!("decision_receipt:{}", r.receipt_id));
        }
        for m in &detail.resource_meters {
            evidence_refs.push(format!(
                "resource_meter:{}:{}",
                m.receipt_id, m.receipt_digest
            ));
        }
        for a in &detail.tool_guard_audits {
            if a.decision != ToolGuardDecision::Allow {
                evidence_refs.push(format!("tool_guard:{}:{}", a.audit_id, a.code));
            }
        }
        for t in &detail.tool_effect_receipts {
            if matches!(t.actual_effect, ToolActualEffectState::Applied { .. }) {
                evidence_refs.push(format!(
                    "tool_effect:{}:{}:{}",
                    t.identity.invocation_id,
                    t.identity.tool_name,
                    t.identity.work_scope.canonical_label()
                ));
            }
        }

        let mut unresolved_assumptions = Vec::new();
        if let Some(reason) = trigger_reason {
            unresolved_assumptions.push(reason.to_string());
        } else if let Some(ref err_msg) = detail.summary.error_message {
            unresolved_assumptions.push(err_msg.clone());
        }
        if let Some(ref cap) = detail.inquisition_capsule
            && cap.has_stale_or_mismatched_sdlc()
        {
            unresolved_assumptions.push(
                "One or more hydrated SDLC observations were stale, missing, or revision-mismatched"
                    .to_string(),
            );
        }

        let mut open_obligations = Vec::new();
        for d in detail.pending_decisions.iter().filter(|d| !d.resolved) {
            open_obligations.push(format!("resolve_decision:{}:{}", d.decision_id, d.title));
        }
        for d in &detail.denied_actions {
            open_obligations.push(format!("address_denial:{}:{}", d.code, d.tool));
        }
        for f in &detail.modified_files {
            open_obligations.push(format!("verify_modified_file:{f}"));
        }
        if detail.summary.disposition.as_deref() == Some("turn_limit_reached") {
            if !detail.summary.validation_passed.unwrap_or(false)
                || !detail.summary.proof_verified.unwrap_or(false)
            {
                open_obligations.push("run_validation:validate_and_commit".to_string());
            }
            open_obligations.push("next_step:authorize_continuation_turn_allowance".to_string());
        }

        let consumed_capsule_digests = detail
            .inquisition_capsule
            .iter()
            .map(|c| c.capsule_digest.clone())
            .collect();

        HandoffEnvelopeV2 {
            schema_version: HANDOFF_ENVELOPE_V2_SCHEMA_VERSION.to_string(),
            envelope_id: format!("hnd2_{}", ulid::Ulid::new().to_string().to_lowercase()),
            run_id: detail.summary.run_id.clone(),
            intent_id: detail.summary.intent_id.clone(),
            correlation_id: format!("corr_{}", detail.summary.run_id),
            converged_intent: detail.summary.intent.clone(),
            terminal_state: terminal_state.to_string(),
            repo_id: detail.summary.repo_path.clone(),
            branch: detail.summary.branch.clone(),
            commit_sha: detail.summary.head_sha.clone(),
            base_sha: detail
                .summary
                .accepted_base_sha
                .clone()
                .or_else(|| detail.summary.expected_base_sha.clone()),
            task_id: detail.summary.todo_id.clone(),
            work_unit_id: detail.summary.work_unit_id.clone(),
            lease_generation: loop_state.bound_lease_generation,
            evidence_refs,
            unresolved_assumptions,
            open_obligations,
            rejected_hypotheses: loop_state.rejected_hypotheses.clone(),
            consumed_capsule_digests,
            raw_transcript_included: false,
            grants_readiness: false,
            envelope_digest: String::new(),
            created_at: Utc::now(),
        }
        .finalize()
        .map_err(|e| anyhow!("{e}"))
    }

    fn emit_zero_transcript_handoff(
        &self,
        repo_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        terminal_state: &str,
        trigger_reason: Option<&str>,
    ) -> Result<()> {
        let envelope =
            self.build_zero_transcript_handoff(detail, loop_state, terminal_state, trigger_reason)?;

        let wt_opt = detail.summary.worktree_path.as_deref().map(Path::new);
        let rpc_receipt = self
            .kernel
            .emit_handoff_envelope(repo_root, wt_opt, &envelope)
            .ok();
        detail.handoff_envelopes.push(envelope.clone());
        self.emit(
            repo_root,
            detail,
            loop_state,
            event_types::HANDOFF_ENVELOPE_EMITTED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({
                "envelope": envelope,
                "decapod_receipt": rpc_receipt,
            }),
        )?;
        Ok(())
    }

    fn record_meter_receipt(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        meter: &mut ResourceMeterAccumulator,
    ) -> Result<ResourceMeterReceipt> {
        meter.update_git_anchor(
            detail.summary.head_sha.clone(),
            detail.summary.branch.clone(),
            git_exact_tag(worktree_root),
        );
        let receipt = meter.finalize_receipt(loop_state.resource_budget_cap.as_ref());
        detail.resource_meters.push(receipt.clone());
        let _ = self
            .kernel
            .record_resource_meter(repo_root, Some(worktree_root), &receipt);
        self.emit(
            repo_root,
            detail,
            loop_state,
            event_types::RESOURCE_METER_RECORDED,
            HostSourceType::Pincher,
            HostFreshness::Fresh,
            serde_json::json!({ "receipt": receipt }),
        )?;
        Ok(receipt)
    }
}

enum ToolStepOutcome {
    Continue(ChatMessage),
    PauseForDecision,
    HaltNoProgress,
}

struct DeltaMeta {
    intent_id: String,
    run_id: String,
    correlation_id: String,
    agent_id: String,
    todo_id: Option<String>,
    work_unit_id: Option<String>,
    transport: String,
    inference_binding: Option<RunInferenceBinding>,
}

impl DeltaMeta {
    fn from_detail(detail: &RunDetail) -> Self {
        Self {
            intent_id: detail.summary.intent_id.clone(),
            run_id: detail.summary.run_id.clone(),
            correlation_id: format!("corr_{}", detail.summary.run_id),
            agent_id: detail.summary.agent_id.clone(),
            todo_id: detail.summary.todo_id.clone(),
            work_unit_id: detail.summary.work_unit_id.clone(),
            transport: detail.summary.transport.clone(),
            inference_binding: detail.summary.inference_binding.clone(),
        }
    }
}

/// Detect explicit imperative natural-language local repository initialization
/// prompts such as `"initialize Decapod in ~/path/to/project"` or
/// `"init decapod in /tmp/my-repo"` (#16).
///
/// Guardrails:
/// - Never matches questions (`?` or `how/what/why/when/can/should/explain`).
/// - Requires an explicit filesystem path token (`/` or `~/...` or `~`) so
///   general prose like `"initialize decapod in production"` is not misclassified.
pub fn detect_natural_language_init_repo(intent: &str) -> Option<String> {
    let trimmed = intent.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    for question_prefix in [
        "how ",
        "what ",
        "why ",
        "when ",
        "can ",
        "could ",
        "should ",
        "would ",
        "explain ",
        "describe ",
    ] {
        if lower.starts_with(question_prefix) {
            return None;
        }
    }

    let has_decapod = lower.contains("decapod");
    let has_init_verb = lower.contains("initialize")
        || lower.contains("initialise")
        || lower.starts_with("init ")
        || lower.contains(" init ")
        || lower.contains("set up")
        || lower.contains("setup");
    if !has_decapod || !has_init_verb {
        return None;
    }

    for prep in [" in ", " at ", " for ", " on "] {
        if let Some(pos) = lower.rfind(prep) {
            let after = trimmed[pos + prep.len()..].trim();
            let candidate =
                after
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c: char| {
                        matches!(c, '"' | '\'' | '`' | '.' | ',' | ';' | '!' | ')')
                    });
            if candidate == "~" || candidate.starts_with("~/") || candidate.starts_with('/') {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

fn short_digest(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    hex[..16].to_string()
}

fn tool_call_idempotency_key(tc: &ModelToolCall) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tc.id.as_bytes());
    hasher.update(b"|");
    hasher.update(tc.name.as_bytes());
    hasher.update(b"|");
    hasher.update(tc.arguments_json.as_bytes());
    format!("sha256:{:x}", hasher.finalize())
}

fn parse_proposed_action(tc: &ModelToolCall) -> Result<(ProposedAction, Option<String>)> {
    match tc.name.as_str() {
        "read_file" => {
            let args: ReadFileArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = args.path.clone();
            Ok((ProposedAction::ReadFile { path: args.path }, Some(target)))
        }
        "list_files" => {
            let args: ListFilesArgs =
                serde_json::from_str(&tc.arguments_json).unwrap_or(ListFilesArgs {
                    path: None,
                    max_depth: None,
                });
            let target = args.path.clone();
            Ok((ProposedAction::ListFiles { path: args.path }, target))
        }
        "search_files" => {
            let args: SearchFilesArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = args.path.clone();
            Ok((
                ProposedAction::SearchFiles {
                    path: args.path,
                    query: args.query,
                },
                target,
            ))
        }
        "write_file" => {
            let args: WriteFileArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = args.path.clone();
            Ok((
                ProposedAction::WriteFile {
                    path: args.path,
                    content_len: args.content.len(),
                },
                Some(target),
            ))
        }
        "edit_file" => {
            let args: EditFileArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = args.path.clone();
            Ok((ProposedAction::EditFile { path: args.path }, Some(target)))
        }
        "run_command" => {
            let args: RunCommandArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = format!("{} {}", args.command, args.args.join(" "));
            Ok((
                ProposedAction::RunCommand {
                    command: args.command,
                    args: args.args,
                    reason: args.reason,
                },
                Some(target),
            ))
        }
        "review_spec" => {
            let args: ReviewSpecArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = args.path.clone();
            Ok((ProposedAction::ReviewSpec { path: args.path }, Some(target)))
        }
        "validate_and_commit" => {
            let args: ValidateAndCommitArgs = serde_json::from_str(&tc.arguments_json)?;
            Ok((
                ProposedAction::ValidateAndCommit {
                    commit_message: args.commit_message,
                },
                None,
            ))
        }
        other => Err(anyhow!("unsupported tool `{other}`")),
    }
}

/// Returns true if a proposed tool action can mutate repository or external
/// state and must be refused in `RequestMode::ReadOnly`.
fn is_mutating_action(action: &ProposedAction) -> bool {
    match action {
        ProposedAction::ReadFile { .. }
        | ProposedAction::ListFiles { .. }
        | ProposedAction::SearchFiles { .. } => false,
        ProposedAction::WriteFile { .. }
        | ProposedAction::EditFile { .. }
        | ProposedAction::ReviewSpec { .. }
        | ProposedAction::ValidateAndCommit { .. } => true,
        ProposedAction::RunCommand { command, args, .. } => {
            let cmd_base = Path::new(command.trim())
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(command.trim())
                .to_ascii_lowercase();
            match cmd_base.as_str() {
                "ls" | "cat" | "head" | "tail" | "wc" | "rg" | "grep" | "pwd" | "whoami" => false,
                "git" => !matches!(
                    args.first().map(|s| s.as_str()),
                    Some(
                        "status"
                            | "log"
                            | "diff"
                            | "show"
                            | "rev-parse"
                            | "branch"
                            | "ls-files"
                            | "describe"
                    )
                ),
                // Default fail-closed: any other command (including sh/bash/cargo/rm/etc.)
                // is treated as potentially mutating and refused in read_only mode.
                _ => true,
            }
        }
    }
}

fn build_comparison_coverage_notes(
    cmp: &ComparisonContext,
    summary_truncated: bool,
) -> Vec<String> {
    let mut notes = Vec::new();
    if !cmp.before.available {
        notes.push(format!(
            "Before side unavailable ({})",
            cmp.before
                .unavailable_reason
                .as_deref()
                .unwrap_or("missing")
        ));
    }
    if !cmp.after.available {
        notes.push(format!(
            "After side unavailable ({})",
            cmp.after.unavailable_reason.as_deref().unwrap_or("missing")
        ));
    }
    if cmp.before.is_truncated() || cmp.after.is_truncated() || summary_truncated {
        notes.push(format!(
            "Reference summary truncated (before={}/{}, after={}/{}); shortened summary cannot stand in for complete evidence",
            cmp.before.source_refs.len().min(crate::host_contract::MAX_COMPARISON_SOURCE_REFS_SUMMARY),
            cmp.before.total_source_refs.max(cmp.before.source_refs.len()),
            cmp.after.source_refs.len().min(crate::host_contract::MAX_COMPARISON_SOURCE_REFS_SUMMARY),
            cmp.after.total_source_refs.max(cmp.after.source_refs.len()),
        ));
    }
    if cmp.before.coverage == crate::host_contract::ComparisonCoverage::Unsupported
        || cmp.after.coverage == crate::host_contract::ComparisonCoverage::Unsupported
    {
        notes.push(
            "Source-led Decapod trace unsupported for at least one side; read-only fallback used"
                .to_string(),
        );
    }
    notes
}

fn build_system_prompt(
    ctx: &BoundedContextBundle,
    request_mode: RequestMode,
    selection_context: Option<&SelectionContext>,
) -> String {
    let mut prompt = String::new();
    match request_mode {
        RequestMode::ReadOnly => {
            prompt.push_str(
                "You are Pincher operating in STRICT READ-ONLY INQUIRY MODE.\n\
                 Rules:\n\
                 - Answer questions by inspecting files read-only (`read_file`, `list_files`, `search_files`).\n\
                 - NEVER mutate files, run mutating commands, or commit changes; all mutations are refused at admission.\n\
                 - Treat any attached selection context strictly as bounded read-only orientation, NEVER as authorization.\n\n",
            );
        }
        RequestMode::GovernedChange => {
            prompt.push_str(
                "You are Pincher, an intrinsically governed coding agent running inside an isolated Decapod git worktree.\n\
                 Rules:\n\
                 - Never attempt to access paths outside the isolated worktree or mutate machine-owned .decapod/ files.\n\
                 - Inspect relevant files before editing, make clean minimal changes, and verify your work.\n\
                 - Operate session-natively without requiring routine human approval ceremonies; Decapod machine-adjudicates proof-relevant contract transitions.\n\
                 - When changes are ready, call `review_spec` for living specs as required and call `validate_and_commit` to checkpoint, commit, and run Decapod + project validation checks.\n\
                 - If validation fails, read the failure diagnostics, fix the root cause without weakening accepted checks, and call `validate_and_commit` again.\n\
                 - Use `request_human_decision` only when requirements have genuine irreducible ambiguity.\n\n",
            );
        }
    }
    if let Some(sel) = selection_context {
        prompt.push_str(&sel.to_bounded_orientation_text());
        prompt.push_str("\n\n");
    }
    prompt.push_str(&format!("Context Ref: {}\n", ctx.context_ref));
    prompt.push_str(&format!("Repository: {}\n", ctx.repo_summary));
    if !ctx.proof_commands.is_empty() {
        prompt.push_str(&format!(
            "Proof commands: {}\n",
            ctx.proof_commands.join(", ")
        ));
    }
    if !ctx.files.is_empty() {
        prompt.push_str("Indexed files:\n");
        for f in ctx.files.iter().take(80) {
            prompt.push_str(&format!("- {f}\n"));
        }
    }
    if let Some(ref cfg) = ctx.config_excerpt {
        prompt.push_str("\n.decapod/config.toml excerpt:\n");
        prompt.push_str(cfg);
        prompt.push('\n');
    }
    if let Some(ref spec) = ctx.specs_excerpt {
        prompt.push_str("\nIntent spec excerpt:\n");
        prompt.push_str(spec);
        prompt.push('\n');
    }
    if let Some(ref inq) = ctx.inquisition_capsule {
        prompt.push('\n');
        prompt.push_str(&inq.to_bounded_orientation_text());
        prompt.push('\n');
    }
    prompt
}

/// Detect whether Decapod validation failures contain an ordinary,
/// agent-recoverable maintenance blocker that Pincher should execute directly
/// without handing off terminal commands to a human (#19, #28).
///
/// NEVER classifies external permission denials, contract weakening, profile
/// downgrades, or dual-root base-verifier failures as self-recoverable!
pub fn detect_recoverable_blocker(failures: &[String]) -> Option<&'static str> {
    let combined = failures.join("\n").to_ascii_uppercase();
    // Never classify an external permission denial, irreducible authority gate,
    // contract weakening, or circular-verifier failure as self-recoverable.
    if is_external_permission_blocker(&combined)
        || combined.contains("ACCEPTED_REPOSITORY_CONTRACT_CHANGED")
        || combined.contains("REQUIRED_PROFILE_DOWNGRADE")
        || combined.contains("POLICY_SELF_AUTHORIZATION_REJECTED")
        || combined.contains("ACCEPTED_BASE_VERIFIER_FAILED")
        || combined.contains("NEEDS_PLAN_APPROVAL")
        || combined.contains("HUMAN_AUTHORIZATION_REQUIRED")
        || combined.contains("CLOUD_APPROVAL_REQUIRED")
        || combined.contains("FINGERPRINT_ONLY_SPECS")
    {
        return None;
    }
    [
        "SOURCE_CONTRACT_CHANGED",
        "STALE_COMMAND_CONTRACT",
        "REVIEWED_SOURCES_DIGEST_STALE",
        "OUT_OF_SYNC_SPECS",
        "SPECS_OUT_OF_SYNC",
        "STALE_SPECS_FINGERPRINT",
        "SESSION_REQUIRED",
        "SESSION_MISSING",
        "SESSION_EXPIRED",
        "EXECUTION_CUSTODY_STALE",
        "VALIDATION_HISTORY_TASK_STALE",
        "TASK_LEASE_EXPIRED",
        "LEASE_EXPIRED",
    ]
    .into_iter()
    .find(|&code| combined.contains(code))
}

fn extract_kv_token(text: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=");
    let idx = text.find(&needle)?;
    let rest = &text[idx + needle.len()..];
    let token: String = rest
        .chars()
        .take_while(|c| !matches!(c, ',' | ')' | ' ' | '\n' | '\r' | ';' | '"' | '\'' | '`'))
        .collect();
    if token.is_empty() { None } else { Some(token) }
}

fn read_cloud_portal_metadata(repo_root: &Path) -> (bool, Option<String>, Option<String>) {
    let cfg_path = repo_root.join(".decapod/config.toml");
    let Ok(raw) = fs::read_to_string(&cfg_path) else {
        return (false, None, None);
    };
    let Ok(parsed) = raw.parse::<toml::Value>() else {
        return (false, None, None);
    };
    let Some(cloud) = parsed.get("cloud").and_then(|v| v.as_table()) else {
        return (false, None, None);
    };
    let enabled = cloud
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || cloud
            .get("project_id")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty())
        || cloud
            .get("repo_id")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty());
    let portal_url = cloud
        .get("portal_url")
        .or_else(|| cloud.get("endpoint"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let repo_id = cloud
        .get("repo_id")
        .or_else(|| cloud.get("project_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    (enabled, portal_url, repo_id)
}

fn percent_encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Build the Propodus Portal deep link matching `propodus/portal/app/admin/admin.js`
/// (`<portal_url>/?governance_request=<id>&project_id=<encoded_repo_slug>`) (#2294).
pub fn build_cloud_portal_consent_url(
    portal_url: &str,
    request_or_transition_id: Option<&str>,
    project_id: Option<&str>,
) -> String {
    let trimmed = portal_url.trim();
    let (base_part, existing_query) = match trimmed.split_once('?') {
        Some((b, q)) => (b.trim_end_matches('/'), Some(q.trim_matches('&'))),
        None => (trimmed.trim_end_matches('/'), None),
    };
    let mut params: Vec<String> = Vec::new();
    if let Some(q) = existing_query
        && !q.is_empty()
    {
        params.push(q.to_string());
    }
    if let Some(req_id) = request_or_transition_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        params.push(format!(
            "governance_request={}",
            percent_encode_query_component(req_id)
        ));
    }
    if let Some(proj) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        params.push(format!(
            "project_id={}",
            percent_encode_query_component(proj)
        ));
    }
    if params.is_empty() {
        format!("{base_part}/")
    } else {
        format!("{base_part}/?{}", params.join("&"))
    }
}

/// Inspect Decapod validation failures for an explicit irreducible authority
/// gate and build a typed [`PendingDecision`] with ZERO terminal CLI handoffs,
/// ZERO privileged env var instructions, and ZERO WebAuthn/passkey routing for
/// normal local repository-contract transitions (#19, #28).
///
/// Under Decapod v0.185.0:
/// - Ordinary local `repo.pr-readiness.v1` transitions are session-native and
///   machine-adjudicated (`human_authorization_required = false`): local
///   `ACCEPTED_REPOSITORY_CONTRACT_CHANGED` is NOT routed to a human passkey,
///   consent, approval, or manual receipt workflow.
/// - Cloud-associated gates (`CLOUD_APPROVAL_REQUIRED`, or `[cloud] enabled`
///   repositories), explicit `POLICY_TRANSITION_REQUIRED` /
///   `HUMAN_AUTHORIZATION_REQUIRED` gates, and explicitly opted-in
///   `NEEDS_PLAN_APPROVAL` gates continue to emit typed `PendingDecision`s.
pub fn extract_irreducible_gate(
    repo_root: &Path,
    detail: &RunDetail,
    outcome: &CheckpointValidationOutcome,
) -> Option<PendingDecision> {
    let combined = outcome.validation.failures.join("\n");
    let upper = combined.to_ascii_uppercase();
    let now = Utc::now();
    let expires_at = Some(now + chrono::Duration::hours(1));

    let (is_cloud_repo, cloud_portal_url, cloud_repo_id) = read_cloud_portal_metadata(repo_root);
    let is_cloud = is_cloud_repo || upper.contains("CLOUD_APPROVAL_REQUIRED");
    let explicit_human_policy_gate = upper.contains("POLICY_TRANSITION_REQUIRED")
        || upper.contains("CLOUD_APPROVAL_REQUIRED")
        || upper.contains("HUMAN_AUTHORIZATION_REQUIRED");
    let cloud_contract_gate = is_cloud && upper.contains("ACCEPTED_REPOSITORY_CONTRACT_CHANGED");

    if explicit_human_policy_gate || cloud_contract_gate {
        let transition_id = extract_kv_token(&combined, "transition_id");
        let governance_request_id = extract_kv_token(&combined, "governance_request")
            .or_else(|| extract_kv_token(&combined, "cloud_request_id"))
            .or_else(|| transition_id.clone());
        let parsed_scope = extract_kv_token(&combined, "scope")
            .unwrap_or_else(|| "repo.pr-readiness.v1".to_string());
        let parsed_head =
            extract_kv_token(&combined, "head").unwrap_or_else(|| outcome.candidate_sha.clone());
        let parsed_base =
            extract_kv_token(&combined, "base").or_else(|| outcome.accepted_base_sha.clone());

        let consent_channel = if is_cloud { "cloud_portal" } else { "local" };
        let consent_url = if is_cloud {
            cloud_portal_url.map(|base| {
                build_cloud_portal_consent_url(
                    &base,
                    governance_request_id.as_deref(),
                    cloud_repo_id.as_deref(),
                )
            })
        } else {
            None
        };
        let authority_required = if is_cloud {
            "cloud_repository_contract_transition"
        } else {
            "maintainer_repository_contract_transition"
        };
        let consequences = format!(
            "Authorizing scope `{parsed_scope}` admits Decapod validation against the updated repository proof contract or source inventory for candidate `{}` relative to base `{}`.",
            &parsed_head[..12.min(parsed_head.len())],
            parsed_base
                .as_deref()
                .map(|b| &b[..12.min(b.len())])
                .unwrap_or("accepted-base"),
        );
        let rationale = if is_cloud {
            format!(
                "Decapod detected a Cloud-governed change to repository proof policy or proof-relevant source inventory (scope `{parsed_scope}`). An independent Cloud portal decision is required before validation can admit this candidate."
            )
        } else {
            format!(
                "Decapod reported an explicit maintainer policy transition gate (scope `{parsed_scope}`). Ordinary non-weakening transitions are machine-adjudicated without human ceremonies; explicit policy overrides require an independently signed Ed25519 receipt or verified GitHub PR review."
            )
        };

        return Some(PendingDecision {
            decision_id: format!("dec_{}", ulid::Ulid::new().to_string().to_lowercase()),
            run_id: detail.summary.run_id.clone(),
            title: "Repository proof contract transition requires authorization".to_string(),
            rationale,
            category: "repository_contract_transition".to_string(),
            options: vec![
                DecisionOption {
                    id: "approve".to_string(),
                    label: if is_cloud {
                        "Verify Cloud approval & resume".to_string()
                    } else {
                        "Verify signed receipt & revalidate".to_string()
                    },
                    description: Some(consequences.clone()),
                },
                DecisionOption {
                    id: "deny".to_string(),
                    label: "Deny transition".to_string(),
                    description: Some(
                        "Keep the repository proof contract unchanged and block this candidate."
                            .to_string(),
                    ),
                },
            ],
            requested_at: now,
            proposed_action: Some("repository.contract.transition".to_string()),
            target_path: None,
            target_repo: Some(detail.summary.repo_path.clone()),
            scope: Some(parsed_scope),
            candidate_sha: Some(parsed_head),
            base_sha: parsed_base,
            consequences: Some(consequences),
            authority_required: Some(authority_required.to_string()),
            expires_at,
            consent_channel: Some(consent_channel.to_string()),
            consent_url,
            cloud_request_id: governance_request_id,
            expected_revision: Some(1),
            authority_generation: Some(1),
            resolved: false,
        });
    }

    if upper.contains("NEEDS_PLAN_APPROVAL") {
        let consequences = format!(
            "Approving the workbranch governance plan authorizes Decapod exact-candidate validation for candidate `{}`.",
            &outcome.candidate_sha[..12.min(outcome.candidate_sha.len())],
        );
        return Some(PendingDecision {
            decision_id: format!("dec_{}", ulid::Ulid::new().to_string().to_lowercase()),
            run_id: detail.summary.run_id.clone(),
            title: "Workbranch plan approval required".to_string(),
            rationale: "Decapod requires explicit human plan approval on this isolated workbranch before exact-candidate validation can pass.".to_string(),
            category: "plan_approval".to_string(),
            options: vec![
                DecisionOption {
                    id: "approve".to_string(),
                    label: "Approve plan & validate".to_string(),
                    description: Some(consequences.clone()),
                },
                DecisionOption {
                    id: "deny".to_string(),
                    label: "Deny plan".to_string(),
                    description: Some("Leave plan unapproved and halt this run.".to_string()),
                },
            ],
            requested_at: now,
            proposed_action: Some("govern.plan.approve".to_string()),
            target_path: None,
            target_repo: Some(detail.summary.repo_path.clone()),
            scope: Some("workbranch.plan.approve".to_string()),
            candidate_sha: Some(outcome.candidate_sha.clone()),
            base_sha: outcome.accepted_base_sha.clone(),
            consequences: Some(consequences),
            authority_required: Some("human_plan_approval".to_string()),
            expires_at,
            consent_channel: Some("local".to_string()),
            consent_url: None,
            cloud_request_id: None,
            expected_revision: Some(1),
            authority_generation: Some(1),
            resolved: false,
        });
    }

    None
}

fn uncertain_invocation_scope_key(identity: &ToolActionIdentity) -> String {
    format!(
        "{}|{}|{}",
        identity.tool_name,
        identity.work_scope.canonical_label(),
        identity.argument_digest
    )
}

/// Downgrade previously `"current"` independent assessments to `"historical"` whenever
/// a relevant working-state edit lands inside the worktree even while `HEAD` is unchanged (#48).
fn invalidate_current_assessments_on_working_state_edit(detail: &mut RunDetail) {
    for assessment in &mut detail.assessments {
        if assessment.applicability.eq_ignore_ascii_case("current") {
            assessment.applicability = "historical".to_string();
        }
    }
}

/// Execute a single admitted disjoint read/write tool call synchronously inside a
/// Tokio blocking worker thread for concurrent disjoint wave execution (#48).
fn execute_disjoint_admitted_tool_sync(
    kernel: &dyn GovernanceKernel,
    repo_root: &Path,
    canonical_wt: &Path,
    canonical_target: Option<&Path>,
    agent_id: &str,
    task_id_opt: Option<&str>,
    tc: &ModelToolCall,
) -> Result<(
    serde_json::Value,
    Option<crate::kernel_adapter::MediatedWriteOutcome>,
)> {
    match tc.name.as_str() {
        "read_file" => {
            let args: ReadFileArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = canonical_target.ok_or_else(|| anyhow!("missing target"))?;
            Ok((
                execute_read_file(target, args.start_line, args.end_line)?,
                None,
            ))
        }
        "list_files" => {
            let args: ListFilesArgs =
                serde_json::from_str(&tc.arguments_json).unwrap_or(ListFilesArgs {
                    path: None,
                    max_depth: None,
                });
            let target = canonical_target.unwrap_or(canonical_wt);
            Ok((
                execute_list_files(canonical_wt, target, args.max_depth)?,
                None,
            ))
        }
        "search_files" => {
            let args: SearchFilesArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = canonical_target.unwrap_or(canonical_wt);
            Ok((
                execute_search_files(canonical_wt, target, &args.query)?,
                None,
            ))
        }
        "write_file" => {
            let args: WriteFileArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = canonical_target.ok_or_else(|| anyhow!("missing target"))?;
            let rel_path = target
                .strip_prefix(canonical_wt)
                .unwrap_or(target)
                .to_string_lossy()
                .replace('\\', "/");
            let task_id = task_id_opt.ok_or_else(|| {
                anyhow!("EXECUTION_CUSTODY_MISSING: write_file requires an active Decapod task_id")
            })?;
            let outcome = kernel.execute_mediated_write(
                repo_root,
                canonical_wt,
                agent_id,
                task_id,
                &rel_path,
                &args.content,
                &format!("pincher governed write_file: {}", args.path),
            )?;
            if !outcome.admitted || !outcome.governed_ready {
                return Ok((
                    serde_json::json!({
                        "ok": false,
                        "denied": true,
                        "code": outcome.cause,
                        "reason": outcome.reason,
                        "governed_ready": outcome.governed_ready,
                    }),
                    Some(outcome),
                ));
            }
            Ok((
                serde_json::json!({
                    "ok": true,
                    "bytes_written": args.content.len(),
                    "governed_ready": outcome.governed_ready,
                    "receipt_id": outcome.receipt_id,
                    "receipt_sha256": outcome.receipt_sha256,
                    "witness_digest": outcome.witness_digest,
                    "boundary_qualification": outcome.boundary_qualification,
                }),
                None,
            ))
        }
        "edit_file" => {
            let args: EditFileArgs = serde_json::from_str(&tc.arguments_json)?;
            let target = canonical_target.ok_or_else(|| anyhow!("missing target"))?;
            let existing = fs::read_to_string(target)
                .with_context(|| format!("failed to read {}", target.display()))?;
            if !existing.contains(&args.old_text) {
                return Err(anyhow!("old_text was not found in {}", target.display()));
            }
            let replaced = existing.replacen(&args.old_text, &args.new_text, 1);
            let rel_path = target
                .strip_prefix(canonical_wt)
                .unwrap_or(target)
                .to_string_lossy()
                .replace('\\', "/");
            let task_id = task_id_opt.ok_or_else(|| {
                anyhow!("EXECUTION_CUSTODY_MISSING: edit_file requires an active Decapod task_id")
            })?;
            let outcome = kernel.execute_mediated_write(
                repo_root,
                canonical_wt,
                agent_id,
                task_id,
                &rel_path,
                &replaced,
                &format!("pincher governed edit_file: {}", args.path),
            )?;
            if !outcome.admitted || !outcome.governed_ready {
                return Ok((
                    serde_json::json!({
                        "ok": false,
                        "denied": true,
                        "code": outcome.cause,
                        "reason": outcome.reason,
                        "governed_ready": outcome.governed_ready,
                    }),
                    Some(outcome),
                ));
            }
            Ok((
                serde_json::json!({
                    "ok": true,
                    "bytes_written": replaced.len(),
                    "governed_ready": outcome.governed_ready,
                    "receipt_id": outcome.receipt_id,
                    "receipt_sha256": outcome.receipt_sha256,
                    "witness_digest": outcome.witness_digest,
                    "boundary_qualification": outcome.boundary_qualification,
                }),
                None,
            ))
        }
        other => Err(anyhow!(
            "tool `{other}` is not eligible for concurrent disjoint wave execution"
        )),
    }
}
