//! Intrinsic Decapod governance adapters (`NativeDecapodAdapter` and
//! `ProcessDecapodAdapter`).
//!
//! - [`NativeDecapodAdapter`] compiles `decapod` directly into Pincher and runs
//!   prompt evaluation, task custody, isolated worktrees, mediated workspace
//!   writes, governance checkpoints, action admission, and validation in-process
//!   with ZERO external `decapod` binary on `PATH`.
//! - [`ProcessDecapodAdapter`] invokes an external `decapod` binary via
//!   `decapod eval --stdin --format json`, `decapod rpc --stdin`,
//!   `decapod action write`, and `decapod validate --format json` without ever
//!   passing secrets in `argv`.
//!
//! Guardrail: Pincher drives the loop and applies local path confinement as
//! defense-in-depth, NEVER as governance authority. Decapod alone adjudicates
//! admission, custody, validation, and canonical proof receipts.

use crate::adapter_envelopes::{
    EnvelopeAuditRecord, GovernPlanEnvelope, GovernPlanStatusEnvelope, parse_json_document,
    translate_approval_envelopes, translate_context_envelope, translate_custody_envelopes,
    translate_interlock_envelope, translate_native_assurance_result,
    translate_native_effective_grant, translate_proof_readback,
};
use crate::governed_run::{
    ApprovalStatus, ContextEvidence, ContextEvidenceRef, CrossRepoPrecondition,
    CrossRepoPreconditionOutcome, CustodyBinding, CustodyEvidence, CustodyFailure,
    CustodyReceiptRef, DecapodControlPlane, DecapodPortError, HandoffEmissionReceipt, IntentId,
    InterlockDecision, ProofEvidence, ProviderProposal, ResourceMeterReceipt, ValidationEvidence,
    ValidationEvidenceRef,
};
use crate::host_contract::{
    AdmittedBoundaryVerification, AuthorityStatus, AutonomousOutcomeState, CommandCheckResult,
    DecisionOption, DecisionReceipt, ExternalAgentHandoff, HandoffEnvelopeV2, HostFreshness,
    HostSourceType, INIT_REPO_RECEIPT_SCHEMA_VERSION, InitRepoReceipt, InquisitionContextCapsule,
    PendingDecision, ProofApplicability, ProofRecord, RepoBackendClassification,
    RepoDirectoryState, SdlcRevisionAnchor, ValidationRecord, redact_secrets,
    redact_secrets_with_extra,
};
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use decapod_kernel::{
    core::{
        action_admission::{self, KernelCustodyContext},
        agent_eval::EvalStatus,
        assurance::{
            AssuranceEngine, AssuranceEvaluateInput, AssurancePhase, INTERLOCK_WORKSPACE_REQUIRED,
        },
        effective_grant::{GrantEvaluationRequest, evaluate_effective_grant},
        governance_document::{self, BranchWorkContext},
        init_reconciliation::discover_source_inventory,
        project_specs,
        proof::ProofDef,
        readiness_profile::{self, ProfileDeclaration},
        repository_profile::{
            REQUIRED_PROFILE as REPOSITORY_LOCAL_PROFILE, RepositoryContract,
            command_contract_digest,
        },
        rpc::{
            AgentInitParams, AllowedOp, AssuranceEvaluateParams, ContextResolveParams,
            PolicyGrantExplainParams, Receipt as KernelRpcReceipt, RpcRequest, TodoAddParams,
            TodoClaimParams, WorkspaceEnsureParams, WorkspaceStatusParams,
        },
        scaffold::{DiagramStyle, ScaffoldOptions, scaffold_project_entrypoints},
        sidecar_state::SidecarStateRepo,
        state_backend::StateBackendKind,
        state_runtime,
        store::{Store, StoreKind},
        todo::{self, ClaimMode, TodoCommand},
        trajectory,
        validate::{self as decapod_validate, ValidationReceipt},
        workspace::{self, WorkspaceConfig},
    },
    plugins::{federation, health, policy},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Per-repository `.decapod/data` SQLite critical-section lock ensuring that
/// Decapod's 3-step mediated write (`admit -> execute -> reconcile`) never collides
/// mid-transaction on `decapod.db` across concurrent disjoint waves, preventing
/// orphaned `SECURITY_UNRECONCILED_EXECUTION` claims while preserving concurrency
/// for disjoint reads and independent repositories (#48).
fn with_mediated_store_lock<T>(store_root: &Path, f: impl FnOnce() -> T) -> T {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let canonical = fs::canonicalize(store_root).unwrap_or_else(|_| store_root.to_path_buf());
    let repo_lock = {
        let map_lock = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map_lock.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(canonical)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    };
    let _guard = repo_lock.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// Transport identifier reported on every `pincher.host.v1` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GovernanceTransport {
    NativeLibrary,
    ProcessCliRpc,
}

impl GovernanceTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NativeLibrary => "native-library",
            Self::ProcessCliRpc => "process-cli-rpc",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptAdmission {
    pub allowed: bool,
    pub status: String,
    pub prompt_sha256: String,
    pub findings: Vec<String>,
    pub transport: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHandle {
    pub task_id: String,
    pub title: String,
    pub owner: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeHandle {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub base_branch: String,
    pub head_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundedContextBundle {
    pub context_ref: String,
    pub repo_summary: String,
    pub branch: String,
    pub head_sha: String,
    pub files: Vec<String>,
    pub git_status: String,
    pub config_excerpt: Option<String>,
    pub specs_excerpt: Option<String>,
    pub proof_commands: Vec<String>,
    /// Bounded read-only Inquisition context capsule (`grants_readiness == false`) (#40).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inquisition_capsule: Option<InquisitionContextCapsule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposedAction {
    ReadFile {
        path: String,
    },
    ListFiles {
        path: Option<String>,
    },
    SearchFiles {
        path: Option<String>,
        query: String,
    },
    WriteFile {
        path: String,
        content_len: usize,
    },
    EditFile {
        path: String,
    },
    RunCommand {
        command: String,
        args: Vec<String>,
        reason: String,
    },
    ReviewSpec {
        path: String,
    },
    ValidateAndCommit {
        commit_message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionAdmissionOutcome {
    Allow {
        canonical_target: Option<PathBuf>,
        admission_digest: String,
    },
    Deny {
        code: String,
        reason: String,
    },
    RequireApproval {
        decision_id: String,
        title: String,
        reason: String,
        options: Vec<DecisionOption>,
        target_path: Option<String>,
    },
}

/// Authoritative outcome from Decapod's 3-step mediated workspace write pipeline
/// (`admit_action_authoritative` -> `execute_admitted_action_confined` ->
/// `reconcile_action_effect_authoritative`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediatedWriteOutcome {
    pub admitted: bool,
    pub governed_ready: bool,
    pub verdict: String,
    pub cause: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_sha256: Option<String>,
    pub boundary_qualification: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointValidationOutcome {
    pub candidate_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_tree_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_base_sha: Option<String>,
    pub checkpoint_id: Option<String>,
    pub validation: ValidationRecord,
    pub proof: ProofRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityReconciliation {
    pub authoritative: bool,
    pub authority_status: AuthorityStatus,
    pub proof_applicability: ProofApplicability,
    #[serde(default)]
    pub outcome_state: AutonomousOutcomeState,
    pub publication_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_receipt_sha256: Option<String>,
    pub freshness: HostFreshness,
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_tree_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_base_sha: Option<String>,
    pub worktree_present: bool,
    pub task_status: Option<String>,
    pub custody_valid: bool,
    pub ready_verified: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryOutcome {
    pub recovered: bool,
    pub blocker_code: String,
    pub action_taken: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionExecutionOutcome {
    pub executed: bool,
    pub action_taken: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation: Option<CheckpointValidationOutcome>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyConsumeCarrier {
    /// `--receipt <envelope>` (Ed25519 v1 or WebAuthn v2 signed receipt envelope or file path).
    SignedReceipt,
    /// `--cloud-decision-id <uuid>` (explicit verified Decapod Cloud governance decision UUID).
    CloudDecisionId,
    /// `--cloud-lookup` (live exact-subject Decapod Cloud governance lookup).
    CloudLookup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyConsumeOutcome {
    pub carrier: PolicyConsumeCarrier,
    pub scope: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CloudDecisionEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_decision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_generation_matches: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudVerificationOutcome {
    pub verified: bool,
    pub status: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_basis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_decision_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
}

/// Pluggable independent Cloud decision verifier callback.
/// Pincher NEVER self-approves Cloud gates; when unset, Cloud verification fails closed.
pub type CloudDecisionVerifier = Arc<
    dyn Fn(&PendingDecision, Option<&CloudDecisionEvidence>) -> CloudVerificationOutcome
        + Send
        + Sync,
>;

/// Typed fail-closed error returned when validating or binding an intent run
/// to an existing Decapod todo ID (#37).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoBindingError {
    InvalidFormat(String),
    NotFound {
        todo_id: String,
        reason: String,
    },
    NotOpen {
        todo_id: String,
        status: String,
    },
    AlreadyClaimed {
        todo_id: String,
        owner: String,
    },
    BackendMismatch {
        code: String,
        reason: String,
    },
    BackendUnavailable {
        reason: String,
        operation_id: Option<String>,
    },
}

impl fmt::Display for TodoBindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat(msg) => write!(f, "INVALID_TODO_ID: {msg}"),
            Self::NotFound { reason, .. } => write!(f, "TODO_NOT_FOUND: {reason}"),
            Self::NotOpen { todo_id, status } => write!(
                f,
                "TODO_NOT_OPEN: Decapod todo `{todo_id}` has status `{status}` and cannot be bound to a new governed run"
            ),
            Self::AlreadyClaimed { todo_id, owner } => write!(
                f,
                "TODO_ALREADY_CLAIMED: Decapod todo `{todo_id}` is already exclusively claimed by `{owner}`"
            ),
            Self::BackendMismatch { code, reason } => write!(f, "{code}: {reason}"),
            Self::BackendUnavailable {
                reason,
                operation_id: Some(op),
            } => write!(f, "TODO_BACKEND_UNAVAILABLE: {reason} [operation_id={op}]"),
            Self::BackendUnavailable {
                reason,
                operation_id: None,
            } => write!(f, "TODO_BACKEND_UNAVAILABLE: {reason}"),
        }
    }
}

impl std::error::Error for TodoBindingError {}

/// Strictly validate a caller-supplied Decapod todo ID before any backend lookup (#37).
///
/// Rejects empty, whitespace-containing, control-character, flag-like (`-...`),
/// path-traversal, or malformed identifiers fail-closed.
pub fn validate_decapod_todo_id(raw: &str) -> std::result::Result<String, TodoBindingError> {
    if raw.is_empty() {
        return Err(TodoBindingError::InvalidFormat(
            "todo_id must not be empty".to_string(),
        ));
    }
    if raw.len() < 3 || raw.len() > 128 {
        return Err(TodoBindingError::InvalidFormat(
            "todo_id length must be between 3 and 128 characters".to_string(),
        ));
    }
    if raw.starts_with('-') || raw.starts_with('.') || raw.starts_with('_') {
        return Err(TodoBindingError::InvalidFormat(
            "todo_id must start with an ASCII letter or digit (flag-like or leading-punctuation IDs are rejected)".to_string(),
        ));
    }
    if raw.contains("..") {
        return Err(TodoBindingError::InvalidFormat(
            "todo_id must not contain path traversal sequences".to_string(),
        ));
    }
    if raw.chars().any(|ch| {
        ch.is_whitespace()
            || ch.is_control()
            || !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    }) {
        return Err(TodoBindingError::InvalidFormat(
            "todo_id may contain only ASCII letters, digits, `_`, and `-` without whitespace"
                .to_string(),
        ));
    }
    Ok(raw.to_string())
}

fn is_closed_todo_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "done" | "completed" | "closed" | "archived"
    )
}

fn extract_operation_id_from_text(text: &str) -> Option<String> {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(text.trim()) {
        for ptr in [
            "/operation_id",
            "/error/operation_id",
            "/result/operation_id",
            "/data/operation_id",
        ] {
            if let Some(op) = val
                .pointer(ptr)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(op.to_string());
            }
        }
    }
    for prefix in ["--operation-id ", "operation_id=", "operation_id: "] {
        if let Some(idx) = text.find(prefix) {
            let rest = text[idx + prefix.len()..].trim_start();
            let op: String = rest
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
                .collect();
            if !op.is_empty() {
                return Some(op);
            }
        }
    }
    None
}

/// Core governance kernel interface consumed by Pincher's autonomous runtime.
pub trait GovernanceKernel: Send + Sync {
    /// Invoke the controller with the existing actor and session, never caller-supplied proof.
    fn publish_reviewed_workspace(&self, _root: &Path) -> Result<serde_json::Value> {
        Err(anyhow!("workspace publication unavailable"))
    }

    fn transport(&self) -> GovernanceTransport;
    fn kernel_version(&self) -> String;
    fn evaluate_prompt(&self, prompt: &str) -> Result<PromptAdmission>;
    fn ensure_local_repo_initialized(&self, repo_root: &Path, auto_init: bool) -> Result<bool>;
    fn initialize_repository_with_specs(&self, repo_root: &Path) -> Result<()>;
    fn create_and_claim_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
    ) -> Result<TaskHandle>;
    fn ensure_isolated_worktree(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
    ) -> Result<WorktreeHandle>;
    fn resolve_bounded_context(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<BoundedContextBundle>;
    fn admit_action(
        &self,
        worktree_root: &Path,
        action: &ProposedAction,
        approved_targets: &[String],
    ) -> ActionAdmissionOutcome;
    #[allow(clippy::too_many_arguments)]
    fn execute_mediated_write(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        rel_path: &str,
        content: &str,
        purpose: &str,
    ) -> Result<MediatedWriteOutcome>;
    fn record_action_effect(&self, repo_root: &Path, task_id: &str, summary: &str) -> Result<()>;
    fn approve_workbranch_plan(&self, worktree_root: &Path) -> Result<()>;
    #[allow(clippy::too_many_arguments)]
    fn checkpoint_and_validate(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        commit_message: &str,
        summary: &str,
        run_project_tests: bool,
    ) -> Result<CheckpointValidationOutcome>;
    fn reconcile_run_authority(
        &self,
        repo_root: &Path,
        worktree_root: Option<&Path>,
        task_id: Option<&str>,
        validation: Option<&ValidationRecord>,
        proof: Option<&ProofRecord>,
    ) -> AuthorityReconciliation;
    /// Autonomously execute ordinary, agent-recoverable Decapod maintenance
    /// (`specs.refresh`, basic-trust `session.acquire`, `todo.renew_lease`,
    /// workspace custody re-verification) without human CLI handoffs (#19).
    /// NEVER self-approves irreducible human-authority gates or impersonates `operator`.
    fn recover_ordinary_blocker(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        blocker_code: &str,
    ) -> Result<RecoveryOutcome>;
    /// Consume an independently authorized human decision receipt, execute the
    /// admitted Decapod operation, and read back canonical proof state (#19).
    #[allow(clippy::too_many_arguments)]
    fn consume_decision_and_execute(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        decision: &PendingDecision,
        receipt: &DecisionReceipt,
        run_project_tests: bool,
    ) -> Result<DecisionExecutionOutcome>;
    /// Independently verify a Cloud-channel decision receipt fail-closed (#19).
    fn verify_cloud_decision(
        &self,
        decision: &PendingDecision,
        evidence: Option<&CloudDecisionEvidence>,
    ) -> CloudVerificationOutcome;
    /// Read the live lease generation for a claimed Decapod task so competing
    /// sessions and stale lease renewals are detected fail-closed (#28).
    fn current_task_lease_generation(&self, _repo_root: &Path, _task_id: &str) -> Option<u64> {
        None
    }
    /// The process adapter can bind sidecar claims to the generation of
    /// the actual RPC response, even when the same actor claims again.
    fn requires_claim_generation(&self, _repo_root: &Path) -> bool {
        false
    }

    fn create_task_with_lease(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
        scope: &[String],
    ) -> Result<(TaskHandle, Option<u64>)> {
        let task =
            self.create_and_claim_task_with_scope(repo_root, agent_id, title, intent, scope)?;
        let generation = self.current_task_lease_generation(repo_root, &task.task_id);
        Ok((task, generation))
    }

    fn bind_task_with_lease(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<(TaskHandle, Option<u64>)> {
        let task = self.bind_existing_task(repo_root, agent_id, task_id, intent)?;
        let generation = self.current_task_lease_generation(repo_root, &task.task_id);
        Ok((task, generation))
    }

    /// Record a content-bound Decapod living-spec review (`ARCHITECTURE.md`,
    /// `INTERFACES.md`, `OPERATIONS.md`, or `SECURITY.md`) via Decapod's
    /// canonical `plan_governance::review_spec` / `govern plan review-spec`
    /// surface (#28).
    fn record_spec_review(
        &self,
        _repo_root: &Path,
        _worktree_root: &Path,
        _agent_id: &str,
        _path: &str,
        _disposition: &str,
        _reason: &str,
    ) -> Result<()> {
        Err(anyhow!(
            "record_spec_review is not supported by this kernel adapter"
        ))
    }

    /// Create and claim a Decapod task with an explicit canonical repository-relative
    /// path scope (#31). When `path_scope` is empty, retains the legacy default scope.
    fn create_and_claim_task_with_scope(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
        path_scope: &[String],
    ) -> Result<TaskHandle> {
        let _ = path_scope;
        self.create_and_claim_task(repo_root, agent_id, title, intent)
    }

    /// Verify that an externally authored Decapod todo exists in the repository's
    /// elected backend without creating a duplicate task or falling back silently
    /// to local SQLite (#37).
    fn verify_existing_task(&self, _repo_root: &Path, task_id: &str) -> Result<TaskHandle> {
        validate_decapod_todo_id(task_id)?;
        Err(TodoBindingError::BackendUnavailable {
            reason: format!(
                "verify_existing_task for `{task_id}` is not supported by this kernel adapter"
            ),
            operation_id: None,
        }
        .into())
    }

    /// Verify and exclusively claim an existing Decapod todo in the repository's
    /// elected backend instead of creating a duplicate task (#37).
    fn bind_existing_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        _intent: &str,
    ) -> Result<TaskHandle> {
        let existing = self.verify_existing_task(repo_root, task_id)?;
        Ok(TaskHandle {
            owner: agent_id.to_string(),
            ..existing
        })
    }

    /// Ensure an isolated Decapod worktree whose governance scope reflects any
    /// caller-supplied bounded path scope (#31).
    fn ensure_isolated_worktree_with_scope(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
        path_scope: &[String],
    ) -> Result<WorktreeHandle> {
        let _ = path_scope;
        self.ensure_isolated_worktree(repo_root, agent_id, task_id, branch_hint)
    }

    /// Resolve the repository's accepted base branch and its current HEAD commit
    /// SHA via supported Decapod/git interfaces (#31).
    fn resolve_accepted_base(&self, repo_root: &Path) -> Result<(String, String)> {
        let canonical = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let base_branch = workspace::resolve_base_branch(&canonical, None);
        let base_ref = resolve_accepted_base_ref(&canonical, &base_branch);
        let base_sha = git_rev_parse_ref(&canonical, &base_ref)
            .or_else(|_| git_rev_parse_ref(&canonical, &base_branch))
            .or_else(|_| git_rev_parse_head(&canonical))
            .with_context(|| {
                format!("PRECONDITION_UNVERIFIABLE: unable to resolve accepted base `{base_ref}`")
            })?;
        Ok((base_branch, base_sha))
    }

    /// Read back the authoritative Decapod task `scope` field for boundary verification (#31).
    fn read_task_scope(&self, _repo_root: &Path, _task_id: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// Verify that the admitted work unit (task scope + worktree base + accepted base)
    /// matches the caller's requested boundary before any inference or edits (#31).
    fn verify_admitted_boundary(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        task_id: &str,
        expected_base: Option<&str>,
        canonical_scope: &[String],
    ) -> std::result::Result<AdmittedBoundaryVerification, (String, String)> {
        let (base_branch, resolved_base_sha) =
            self.resolve_accepted_base(repo_root).map_err(|e| {
                (
                    "PRECONDITION_UNVERIFIABLE".to_string(),
                    format!("PRECONDITION_UNVERIFIABLE: {e}"),
                )
            })?;

        if let Some(expected_raw) = expected_base {
            verify_expected_base_matches(repo_root, expected_raw, &resolved_base_sha)?;
        }

        let worktree_head = git_rev_parse_head(worktree_root).map_err(|e| {
            (
                "PRECONDITION_UNVERIFIABLE".to_string(),
                format!("PRECONDITION_UNVERIFIABLE: failed to read worktree HEAD: {e}"),
            )
        })?;

        // Ensure worktree history actually descends from (or equals) the resolved base commit.
        let worktree_base_sha = git_merge_base(worktree_root, &worktree_head, &resolved_base_sha)
            .map_err(|e| {
            (
                "PRECONDITION_UNVERIFIABLE".to_string(),
                format!("PRECONDITION_UNVERIFIABLE: failed to verify worktree base: {e}"),
            )
        })?;

        if let Some(expected_raw) = expected_base {
            let expected_sha = resolve_expected_base_sha(repo_root, expected_raw)?;
            if worktree_base_sha != expected_sha {
                return Err((
                    "BASE_MISMATCH".to_string(),
                    format!(
                        "BASE_MISMATCH: admitted worktree base `{worktree_base_sha}` does not match expected base `{expected_sha}`"
                    ),
                ));
            }
        }

        let admitted_task_scope = self.read_task_scope(repo_root, task_id).map_err(|e| {
            (
                "PRECONDITION_UNVERIFIABLE".to_string(),
                format!(
                    "PRECONDITION_UNVERIFIABLE: unable to read back task `{task_id}` scope: {e}"
                ),
            )
        })?;

        if !canonical_scope.is_empty() {
            let expected_csv = canonical_scope.join(",");
            match admitted_task_scope.as_deref() {
                Some(actual) if actual == expected_csv => {}
                Some(actual) => {
                    return Err((
                        "PRECONDITION_UNVERIFIABLE".to_string(),
                        format!(
                            "PRECONDITION_UNVERIFIABLE: admitted Decapod task `{task_id}` scope `{actual}` does not match requested canonical scope `{expected_csv}`"
                        ),
                    ));
                }
                None => {
                    return Err((
                        "PRECONDITION_UNVERIFIABLE".to_string(),
                        format!(
                            "PRECONDITION_UNVERIFIABLE: control plane could not read back scope for task `{task_id}`"
                        ),
                    ));
                }
            }
        }

        Ok(AdmittedBoundaryVerification {
            verified: true,
            resolved_base_branch: base_branch,
            resolved_base_sha,
            expected_base: expected_base.map(str::to_string),
            canonical_path_scope: canonical_scope.to_vec(),
            admitted_task_scope,
            worktree_base_sha,
            transport: self.transport().as_str().to_string(),
        })
    }

    /// Query repository identity independently of the handoff being evaluated.
    fn observe_inquisition_repo_id(&self, _root: &Path, _head: &str) -> Option<String> {
        None
    }

    /// Hydrate a bounded, read-only [`InquisitionContextCapsule`] (`grants_readiness == false`)
    /// from Decapod's read-only Inquisition and SDLC observation surfaces (#40).
    ///
    /// Truthfully surfaces `Unavailable` when optional Inquisition RPCs are absent on the
    /// active kernel without fabricating `Fresh`.
    fn hydrate_inquisition_capsule(
        &self,
        worktree_root: &Path,
        _agent_id: &str,
        _task_id: &str,
    ) -> Result<InquisitionContextCapsule> {
        let canonical =
            fs::canonicalize(worktree_root).unwrap_or_else(|_| worktree_root.to_path_buf());
        let anchor = git_rev_parse_head(&canonical).ok().map(|sha| {
            SdlcRevisionAnchor::new(canonical.to_string_lossy().to_string(), sha, "sha1")
        });
        Ok(InquisitionContextCapsule::unavailable(
            anchor,
            format!(
                "optional Decapod Inquisition RPCs unavailable on kernel {}",
                self.kernel_version()
            ),
        ))
    }

    /// Verify an optional [`CrossRepoPrecondition`] before entering execution (#40).
    /// Fail-closed default: returns explicit `Abstained` (NEVER defaults to allow).
    fn verify_cross_repo_precondition(
        &self,
        _repo_root: &Path,
        precondition: &CrossRepoPrecondition,
    ) -> Result<CrossRepoPreconditionOutcome> {
        Ok(CrossRepoPreconditionOutcome::Abstained {
            precondition: precondition.clone(),
            code: "CROSS_REPO_PRECONDITION_UNSUPPORTED".to_string(),
            reason: format!(
                "Decapod kernel {} does not expose federation.verify_precondition",
                self.kernel_version()
            ),
        })
    }

    /// Emit a `decapod.handoff-envelope.v2` zero-transcript custody packet back through
    /// Decapod RPCs on `Blocked`, `Failed`, or `Interrupted` runs (#40).
    fn emit_handoff_envelope(
        &self,
        _repo_root: &Path,
        _worktree_root: Option<&Path>,
        envelope: &HandoffEnvelopeV2,
    ) -> Result<HandoffEmissionReceipt> {
        Ok(HandoffEmissionReceipt {
            envelope_id: envelope.envelope_id.clone(),
            envelope_digest: envelope.envelope_digest.clone(),
            emitted_via_rpc: false,
            rpc_op: "handoff.emit".to_string(),
            note: format!(
                "retained decapod.handoff-envelope.v2 locally; handoff.emit RPC unavailable on kernel {}",
                self.kernel_version()
            ),
        })
    }

    /// Record an exact-integer [`ResourceMeterReceipt`] back through Decapod (#42).
    fn record_resource_meter(
        &self,
        _repo_root: &Path,
        _worktree_root: Option<&Path>,
        _receipt: &ResourceMeterReceipt,
    ) -> Result<bool> {
        Ok(false)
    }
}

/// Native embedded Decapod adapter using the compiled-in `decapod_kernel` crate.
/// Requires ZERO external `decapod` binary on `PATH`.
#[derive(Clone)]
pub struct NativeDecapodAdapter {
    repo_root: Option<PathBuf>,
    agent_id: String,
    session_password: Option<String>,
    dynamic_session_password: Arc<Mutex<Option<String>>>,
    session_token: Option<String>,
    worker_binary: Option<PathBuf>,
    policy_cli_binary: Option<PathBuf>,
    cloud_verifier: Option<CloudDecisionVerifier>,
    envelope_log: Arc<Mutex<Vec<EnvelopeAuditRecord>>>,
}

impl fmt::Debug for NativeDecapodAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeDecapodAdapter")
            .field("repo_root", &self.repo_root)
            .field("agent_id", &self.agent_id)
            .field(
                "session_password",
                &self
                    .current_session_password()
                    .as_ref()
                    .map(|_| "[REDACTED]"),
            )
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("worker_binary", &self.worker_binary)
            .field("policy_cli_binary", &self.policy_cli_binary)
            .field("cloud_verifier_configured", &self.cloud_verifier.is_some())
            .field(
                "envelope_audit_count",
                &self.envelope_log.lock().map(|g| g.len()).unwrap_or(0),
            )
            .finish()
    }
}

impl Default for NativeDecapodAdapter {
    fn default() -> Self {
        Self::new("pincher-runtime")
    }
}

impl NativeDecapodAdapter {
    pub fn new(agent_id: impl Into<String>) -> Self {
        let agent = agent_id.into();
        let env_token = std::env::var("DECAPOD_SESSION_TOKEN")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let auto_worker = std::env::current_exe().ok().filter(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|stem| stem == "pincher")
        });
        Self {
            repo_root: None,
            agent_id: agent,
            session_password: std::env::var("DECAPOD_SESSION_PASSWORD").ok(),
            dynamic_session_password: Arc::new(Mutex::new(None)),
            session_token: env_token.or_else(|| {
                Some(format!(
                    "local_{}",
                    ulid::Ulid::new().to_string().to_uppercase()
                ))
            }),
            worker_binary: auto_worker,
            policy_cli_binary: None,
            cloud_verifier: None,
            envelope_log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn record_envelope(&self, mut record: EnvelopeAuditRecord) {
        let pw = self.current_session_password();
        let tok = self.session_token.clone();
        let mut extra = Vec::new();
        if let Some(ref p) = pw {
            extra.push(p.as_str());
        }
        if let Some(ref t) = tok {
            extra.push(t.as_str());
        }
        record.redact_in_place(&extra);
        if let Ok(mut guard) = self.envelope_log.lock() {
            guard.push(record);
        }
    }

    /// Return all secret-redacted [`EnvelopeAuditRecord`]s captured across
    /// [`DecapodControlPlane`] calls on this adapter.
    pub fn envelope_audit_log(&self) -> Vec<EnvelopeAuditRecord> {
        self.envelope_log
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Clear the in-memory envelope audit log on this adapter.
    pub fn clear_envelope_audit_log(&self) {
        if let Ok(mut guard) = self.envelope_log.lock() {
            guard.clear();
        }
    }

    pub fn for_repo(repo_root: impl Into<PathBuf>, agent_id: impl Into<String>) -> Self {
        let mut s = Self::new(agent_id);
        s.repo_root = Some(repo_root.into());
        s
    }

    pub fn with_session_token(mut self, token: Option<String>) -> Self {
        self.session_token = token;
        self
    }

    pub fn with_session_password(mut self, password: Option<String>) -> Self {
        self.session_password = password;
        self
    }

    /// Configure the linked `pincher` executable path for supervised
    /// `DECAPOD_VALIDATE_WORKER=1` dispatch when validating as an actor other
    /// than the parent process's `DECAPOD_AGENT_ID`.
    pub fn with_worker_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.worker_binary = Some(binary.into());
        self
    }

    /// Override the `decapod` CLI executable invoked for
    /// `decapod govern policy consume` receipt consumption (#2294).
    /// Defaults to `DECAPOD_BIN` or `"decapod"` on `PATH`.
    pub fn with_policy_cli_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.policy_cli_binary = Some(binary.into());
        self
    }

    /// Invoke `decapod govern policy consume` under the adapter's basic-trust
    /// agent identity to verify and persist an independently authenticated
    /// transition receipt (Ed25519 v1, WebAuthn v2, or verified Cloud decision)
    /// before re-running exact-candidate validation (#2294).
    pub fn consume_policy_transition_receipt(
        &self,
        worktree_root: &Path,
        decision: &PendingDecision,
        receipt: &DecisionReceipt,
    ) -> Result<PolicyConsumeOutcome> {
        let bin = self
            .policy_cli_binary
            .clone()
            .or_else(|| {
                std::env::var("DECAPOD_BIN")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| PathBuf::from("decapod"));
        let pw = self.current_session_password();
        execute_policy_consume_cli(
            &bin,
            worktree_root,
            &self.agent_id,
            pw.as_deref(),
            decision,
            receipt,
        )
    }

    /// Attach an independent Cloud decision verifier callback (#19).
    pub fn with_cloud_verifier(mut self, verifier: CloudDecisionVerifier) -> Self {
        self.cloud_verifier = Some(verifier);
        self
    }

    fn current_session_password(&self) -> Option<String> {
        if let Ok(guard) = self.dynamic_session_password.lock()
            && let Some(ref pw) = *guard
            && !pw.trim().is_empty()
        {
            return Some(pw.clone());
        }
        self.session_password.clone()
    }

    pub fn execute_rpc(
        &self,
        cwd: &Path,
        op: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let active_password = self.current_session_password();
        let mut extra_secrets: Vec<&str> = Vec::new();
        if let Some(ref pw) = active_password {
            extra_secrets.push(pw.as_str());
        }
        if let Some(ref tok) = self.session_token {
            extra_secrets.push(tok.as_str());
        }

        // Workaround for Decapod #2236 (v0.178.0): native `workspace.status`
        // reads process-global `DECAPOD_AGENT_ID` via `current_agent_id()`
        // rather than `LibraryRpcRequest.agent_id`. When actors differ, a
        // configured worker must run or report a launch error. Falling back
        // to this process would answer for the wrong actor.
        let env_matches_actor =
            std::env::var("DECAPOD_AGENT_ID").as_deref() == Ok(self.agent_id.as_str());
        if op == "workspace.status"
            && !env_matches_actor
            && let Some(ref worker_bin) = self.worker_binary
        {
            let mut cmd = Command::new(worker_bin);
            cmd.current_dir(cwd)
                .env("DECAPOD_KERNEL_SUBCOMMAND", "1")
                .env("DECAPOD_AGENT_ID", &self.agent_id)
                .args(["rpc", "--op", "workspace.status"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if let Some(ref pw) = active_password {
                cmd.env("DECAPOD_SESSION_PASSWORD", pw);
            }
            let out = cmd
                .output()
                .context("failed to spawn actor-isolated workspace.status worker")?;
            let stdout = String::from_utf8_lossy(&out.stdout);
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(stdout.trim()) {
                return Ok(parsed);
            }
            return Err(anyhow!(
                "actor-isolated decapod rpc `workspace.status` failed: {}",
                redact_secrets_with_extra(&String::from_utf8_lossy(&out.stderr), &extra_secrets)
            ));
        }

        // Note (#2232): NEVER format `LibraryRpcRequest` with `{:?}` because
        // `decapod v0.178.0` derives `Debug` over `session_password`.
        let req = decapod_kernel::LibraryRpcRequest {
            cwd: cwd.to_path_buf(),
            agent_id: self.agent_id.clone(),
            session_password: active_password.clone(),
            op: op.to_string(),
            params,
            request_id: Some(format!(
                "req_{}",
                ulid::Ulid::new().to_string().to_lowercase()
            )),
        };
        let resp = decapod_kernel::execute_library_rpc(req, None).map_err(|e| {
            anyhow!(
                "native decapod rpc `{op}` failed: {}",
                redact_secrets_with_extra(&e.to_string(), &extra_secrets)
            )
        })?;
        Ok(serde_json::to_value(resp)?)
    }

    fn resolve_session_token(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
    ) -> Option<String> {
        // First inspect persisted Decapod session files on disk. If a persisted
        // session exists and is EXPIRED, return None so expired custody fails closed!
        let now = now_epoch_secs();
        if let Some(disk_result) = read_persisted_session_token(worktree_root, repo_root, agent_id)
        {
            return match disk_result {
                DiskSessionState::Active(tok) => Some(tok),
                DiskSessionState::Expired => None,
            };
        }
        self.session_token
            .clone()
            .filter(|s| !s.trim().is_empty() && now > 0)
    }
}

impl GovernanceKernel for NativeDecapodAdapter {
    fn publish_reviewed_workspace(&self, root: &Path) -> Result<serde_json::Value> {
        self.execute_rpc(root, "workspace.publish", serde_json::json!({}))
    }

    fn transport(&self) -> GovernanceTransport {
        GovernanceTransport::NativeLibrary
    }

    fn kernel_version(&self) -> String {
        decapod_kernel::library_version().to_string()
    }

    fn evaluate_prompt(&self, prompt: &str) -> Result<PromptAdmission> {
        let eval = decapod_kernel::evaluate_prompt_library(prompt);
        let allowed = eval.status == EvalStatus::Allow;
        let status = match eval.status {
            EvalStatus::Allow => "allow",
            EvalStatus::Block => "block",
        }
        .to_string();
        let findings = eval
            .findings
            .into_iter()
            .map(|f| format!("{}: {}", f.code, f.message))
            .collect();
        Ok(PromptAdmission {
            allowed,
            status,
            prompt_sha256: eval.prompt_sha256,
            findings,
            transport: self.transport().as_str().to_string(),
        })
    }

    fn ensure_local_repo_initialized(&self, repo_root: &Path, auto_init: bool) -> Result<bool> {
        let decapod_dir = repo_root.join(".decapod");
        let data_dir = decapod_dir.join("data");
        let needs_scaffold = !decapod_dir.exists()
            || !decapod_dir.join("README.md").exists()
            || !repo_root.join("AGENTS.md").exists();

        if !decapod_dir.exists() && !auto_init {
            return Err(anyhow!(
                "repository {} is not initialized with .decapod/ and auto_init is disabled",
                repo_root.display()
            ));
        }

        let mut initialized = false;
        if needs_scaffold && auto_init {
            let opts = ScaffoldOptions {
                target_dir: repo_root.to_path_buf(),
                force: false,
                dry_run: false,
                agent_files: vec![
                    "AGENTS.md".to_string(),
                    "CLAUDE.md".to_string(),
                    "GEMINI.md".to_string(),
                    "CODEX.md".to_string(),
                ],
                created_backups: false,
                all: false,
                preserved_agent_content: Vec::new(),
                generate_specs: false,
                generate_ci: false,
                diagram_style: DiagramStyle::Ascii,
                specs_seed: None,
                capabilities: Vec::new(),
            };
            scaffold_project_entrypoints(&opts)
                .map_err(|e| anyhow!("native decapod scaffold failed: {e}"))?;
            initialized = true;
        }

        fs::create_dir_all(&data_dir)?;
        initialize_all_decapod_stores(&data_dir)?;
        Ok(initialized)
    }

    fn initialize_repository_with_specs(&self, repo_root: &Path) -> Result<()> {
        let Some(ref worker_bin) = self.worker_binary else {
            return Err(anyhow!(
                "KERNEL_INIT_UNAVAILABLE: linked pincher kernel executable is required to run Decapod init lifecycle without hand-fabricating .decapod/ state"
            ));
        };
        let mut cmd = Command::new(worker_bin);
        cmd.current_dir(repo_root)
            .args([
                "init",
                "--proof",
                "--all",
                "--no-ci",
                "--no-container-workspaces",
                "--isolation-mode",
                "worktree",
                "--security-profile",
                "host_mediated",
            ])
            .env("DECAPOD_KERNEL_SUBCOMMAND", "1")
            .env("DECAPOD_AGENT_ID", &self.agent_id)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = cmd.output().with_context(|| {
            format!(
                "failed to invoke linked Decapod init on {}",
                repo_root.display()
            )
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            return Err(anyhow!(
                "decapod kernel init failed (exit {:?}): {}",
                output.status.code(),
                redact_secrets(if !stderr.trim().is_empty() {
                    stderr.trim()
                } else {
                    stdout.trim()
                })
            ));
        }
        initialize_all_decapod_stores(&repo_root.join(".decapod").join("data"))?;
        Ok(())
    }

    fn create_and_claim_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
    ) -> Result<TaskHandle> {
        self.create_and_claim_task_with_scope(repo_root, agent_id, title, intent, &[])
    }

    fn create_and_claim_task_with_scope(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
        path_scope: &[String],
    ) -> Result<TaskHandle> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        let store_root = repo_root.join(".decapod").join("data");
        fs::create_dir_all(&store_root)?;
        todo::initialize_todo_db(&store_root)
            .map_err(|e| anyhow!("failed to ensure todo db: {e}"))?;

        let add_cmd = TodoCommand::Add {
            title: title.chars().take(120).collect(),
            description: redact_secrets(intent).chars().take(1024).collect(),
            priority: "high".to_string(),
            tags: "pincher,governed".to_string(),
            owner: String::new(),
            due: None,
            r#ref: String::new(),
            scope: path_scope.join(","),
            dir: None,
            depends_on: String::new(),
            blocks: String::new(),
            parent: None,
            one_shot: 1,
        };
        let added = todo::add_task(&store_root, &add_cmd)
            .map_err(|e| anyhow!("native todo.add failed: {e}"))?;
        let task_id = added
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("native todo.add did not return a task id"))?
            .to_string();

        todo::claim_task_with_lease(
            &store_root,
            &task_id,
            agent_id,
            ClaimMode::Exclusive,
            Some(3600),
            Some(format!("intent:{}", short_digest(intent))),
        )
        .map_err(|e| anyhow!("native todo.claim failed for {task_id}: {e}"))?;

        Ok(TaskHandle {
            task_id,
            title: title.to_string(),
            owner: agent_id.to_string(),
            status: "open".to_string(),
        })
    }

    fn verify_existing_task(&self, repo_root: &Path, task_id: &str) -> Result<TaskHandle> {
        let valid_id = validate_decapod_todo_id(task_id)?;
        // Enforce elected backend parity BEFORE touching local SQLite (#32, #37).
        if let Err((code, reason)) =
            verify_effective_backend_parity(repo_root, RepoBackendClassification::Local)
        {
            return Err(TodoBindingError::BackendMismatch { code, reason }.into());
        }
        let store_root = repo_root.join(".decapod").join("data");
        // A task lookup must not initialize storage. Decapod's todo.get
        // lazily opens the elected store, so check that store first.
        let initialized = match state_runtime::effective_state_backend_for_project(repo_root) {
            StateBackendKind::Sqlite => todo::todo_db_path(&store_root).is_file(),
            StateBackendKind::Sidecar => {
                let unavailable = |_| TodoBindingError::BackendUnavailable {
                    reason: "Cannot open the repository’s existing Decapod state sidecar".into(),
                    operation_id: None,
                };
                let target =
                    state_runtime::resolve_target_for_project(repo_root).map_err(unavailable)?;
                if target.local_state_dir.exists() {
                    SidecarStateRepo::open(&target.local_state_dir).map_err(unavailable)?;
                    true
                } else {
                    false
                }
            }
            StateBackendKind::Cloud => {
                return Err(TodoBindingError::BackendMismatch {
                    code: "BACKEND_CONFIGURATION_MISMATCH".into(),
                    reason: "The selected repository requires its hosted Decapod backend".into(),
                }
                .into());
            }
        };
        if !initialized {
            return Err(TodoBindingError::NotFound {
                todo_id: valid_id.clone(),
                reason: format!(
                    "Decapod todo `{valid_id}` not found (local Decapod task store is not initialized)"
                ),
            }
            .into());
        }
        let task = todo::get_task(&store_root, &valid_id)
            .map_err(|e| TodoBindingError::BackendUnavailable {
                reason: format!("native todo.get failed for `{valid_id}`: {e}"),
                operation_id: None,
            })?
            .ok_or_else(|| TodoBindingError::NotFound {
                todo_id: valid_id.clone(),
                reason: format!("Decapod todo `{valid_id}` not found in repository"),
            })?;
        Ok(TaskHandle {
            task_id: task.id,
            title: task.title,
            owner: task.assigned_to,
            status: task.status,
        })
    }

    fn bind_existing_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<TaskHandle> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        let existing = self.verify_existing_task(repo_root, task_id)?;
        if is_closed_todo_status(&existing.status) {
            return Err(TodoBindingError::NotOpen {
                todo_id: existing.task_id,
                status: existing.status,
            }
            .into());
        }
        let current_owner = existing.owner.trim();
        if !current_owner.is_empty() && current_owner != agent_id.trim() {
            return Err(TodoBindingError::AlreadyClaimed {
                todo_id: existing.task_id,
                owner: current_owner.to_string(),
            }
            .into());
        }
        let store_root = repo_root.join(".decapod").join("data");
        let claim = todo::claim_task_with_lease(
            &store_root,
            &existing.task_id,
            agent_id,
            ClaimMode::Exclusive,
            Some(3600),
            Some(format!("intent:{}", short_digest(intent))),
        )
        .map_err(|e| {
            let msg = e.to_string();
            if msg.to_ascii_lowercase().contains("already claimed")
                || msg.to_ascii_lowercase().contains("lease")
            {
                anyhow::Error::new(TodoBindingError::AlreadyClaimed {
                    todo_id: existing.task_id.clone(),
                    owner: if current_owner.is_empty() {
                        "another agent".to_string()
                    } else {
                        current_owner.to_string()
                    },
                })
            } else {
                anyhow!("native todo.claim failed for `{}`: {msg}", existing.task_id)
            }
        })?;

        // A claim can report a denied or provisional result without
        // returning a transport error. Only the kernel can grant custody.
        let result = &claim["result"];
        if claim["status"] != "ok"
            || result["status"] != "ok"
            || result["assigned_to"] != agent_id
            || result["authority_granted"] != true
        {
            return Err(TodoBindingError::BackendUnavailable {
                reason: "Decapod did not confirm exclusive custody for the selected task".into(),
                operation_id: None,
            }
            .into());
        }

        Ok(TaskHandle {
            task_id: existing.task_id,
            title: existing.title,
            owner: agent_id.to_string(),
            status: existing.status,
        })
    }

    fn ensure_isolated_worktree(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
    ) -> Result<WorktreeHandle> {
        self.ensure_isolated_worktree_with_scope(repo_root, agent_id, task_id, branch_hint, &[])
    }

    fn ensure_isolated_worktree_with_scope(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
        path_scope: &[String],
    ) -> Result<WorktreeHandle> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        let canonical_repo =
            fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let base_branch = workspace::resolve_base_branch(&canonical_repo, None);
        if let Some(existing) = refresh_existing_worktree(
            &canonical_repo,
            task_id,
            &base_branch,
            |checkout, branch| {
                let config = WorkspaceConfig {
                    branch: Some(branch.to_owned()),
                    use_container: false,
                    base_image: None,
                    base_branch: Some(base_branch.clone()),
                };
                let status = workspace::ensure_workspace(checkout, Some(config), agent_id)
                    .map_err(|e| anyhow!("native workspace.ensure failed: {e}"))?;
                let path = status
                    .git
                    .worktree_path
                    .ok_or_else(|| anyhow!("native workspace.ensure did not return a worktree"))?;
                Ok((path, status.git.current_branch))
            },
        )? {
            return Ok(existing);
        }

        let slug = sanitize_branch_slug(branch_hint);
        let branch_name = format!("agent/{agent_id}/{task_id}-{slug}");
        let cfg = WorkspaceConfig {
            branch: Some(branch_name.clone()),
            use_container: false,
            base_image: None,
            base_branch: Some(base_branch.clone()),
        };

        let status = workspace::ensure_workspace(&canonical_repo, Some(cfg), agent_id)
            .map_err(|e| anyhow!("native workspace.ensure failed: {e}"))?;
        let wt_path = status
            .git
            .worktree_path
            .or_else(|| workspace::find_workspace_for_task(&canonical_repo, task_id))
            .ok_or_else(|| anyhow!("workspace.ensure succeeded but returned no worktree path"))?;

        let governance_scope = if path_scope.is_empty() {
            vec![".".to_string()]
        } else {
            path_scope.to_vec()
        };

        // Ensure workbranch governance document is initialized in the isolated worktree
        // using the exact base ref resolved by Decapod (e.g. `origin/<base_branch>` when
        // present) so a stale local branch behind `origin/<base_branch>` never triggers
        // `GOVERNANCE_PR_BASE_MISMATCH`.
        let base_ref = resolve_accepted_base_ref(&wt_path, &base_branch);
        governance_document::initialize_workbranch(
            &wt_path,
            &base_ref,
            Some(&BranchWorkContext {
                title: format!("Pincher governed run ({task_id})"),
                intent: branch_hint.to_string(),
                todo_ids: vec![task_id.to_string()],
                scope: governance_scope,
            }),
        )
        .map_err(|e| anyhow!("workbranch governance initialization failed: {e}"))?;

        let head_sha = git_rev_parse_head(&wt_path)?;
        Ok(WorktreeHandle {
            repo_root: canonical_repo,
            worktree_path: wt_path,
            branch: status.git.current_branch,
            base_branch,
            head_sha,
        })
    }

    fn resolve_bounded_context(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<BoundedContextBundle> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        resolve_bounded_context_common(worktree_root, agent_id, task_id, intent, "native")
    }

    fn admit_action(
        &self,
        worktree_root: &Path,
        action: &ProposedAction,
        approved_targets: &[String],
    ) -> ActionAdmissionOutcome {
        // Defense-in-depth confinement; authoritative Decapod admission is
        // enforced in-kernel by `execute_mediated_write` / `admit_action_authoritative`.
        evaluate_action_admission(worktree_root, action, approved_targets)
    }

    fn execute_mediated_write(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        rel_path: &str,
        content: &str,
        purpose: &str,
    ) -> Result<MediatedWriteOutcome> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        // 1. Local defense-in-depth path confinement (NOT governance authority).
        let canonical_wt = fs::canonicalize(worktree_root)
            .with_context(|| format!("worktree missing: {}", worktree_root.display()))?;
        let confined = confine_path(&canonical_wt, rel_path, true)
            .map_err(|(code, reason)| anyhow!("{code}: {reason}"))?;
        let norm_rel = confined
            .strip_prefix(&canonical_wt)
            .unwrap_or(&confined)
            .to_string_lossy()
            .replace('\\', "/");

        // 2. Authoritative Decapod 3-step mediated workspace write:
        //    admit_action_authoritative -> execute_admitted_action_confined ->
        //    reconcile_action_effect_authoritative.
        let store_root = repo_root.join(".decapod").join("data");
        let active_session_token = self.resolve_session_token(repo_root, &canonical_wt, agent_id);
        let kernel_ctx = KernelCustodyContext {
            project_root: canonical_wt,
            store_root: store_root.clone(),
            agent_id: agent_id.to_string(),
            active_session_token,
            task_id: Some(task_id.to_string()),
            now_epoch: now_epoch_secs(),
        };

        let outcome = with_mediated_store_lock(&store_root, || {
            action_admission::execute_mediated_workspace_write(
                &kernel_ctx,
                &norm_rel,
                content,
                purpose,
                None,
            )
        })
        .map_err(|e| {
            anyhow!(
                "decapod mediated workspace write failed: {}",
                redact_secrets(&e.to_string())
            )
        })?;

        Ok(mediated_outcome_from_kernel(outcome))
    }

    fn record_action_effect(&self, repo_root: &Path, task_id: &str, summary: &str) -> Result<()> {
        let store_root = repo_root.join(".decapod").join("data");
        if !store_root.exists() {
            return Err(anyhow!(
                "Decapod data store missing at {}",
                store_root.display()
            ));
        }
        let clean = redact_secrets(summary);
        todo::comment_task(&store_root, task_id, &clean)
            .map_err(|e| anyhow!("failed to record action effect on task {task_id}: {e}"))?;
        Ok(())
    }

    fn approve_workbranch_plan(&self, worktree_root: &Path) -> Result<()> {
        let mut plan = governance_document::read_section(worktree_root, "plan")
            .map_err(|e| anyhow!("failed to read governance plan section: {e}"))?
            .ok_or_else(|| {
                anyhow!("NEEDS_PLAN_APPROVAL: governance.json plan section is missing")
            })?;
        let obj = plan
            .as_object_mut()
            .ok_or_else(|| anyhow!("governance.json plan section is malformed"))?;
        let has_questions = obj
            .get("human_questions")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty());
        let has_contradictions = obj
            .get("unresolved_contradictions")
            .and_then(|v| v.as_array())
            .is_some_and(|a| !a.is_empty());
        if has_questions || has_contradictions {
            return Err(anyhow!(
                "NEEDS_HUMAN_INPUT: cannot approve plan with unresolved questions or contradictions"
            ));
        }
        obj.insert(
            "state".to_string(),
            serde_json::Value::String("APPROVED".to_string()),
        );
        governance_document::write_section(worktree_root, "plan", &plan)
            .map_err(|e| anyhow!("failed to persist approved governance plan: {e}"))?;
        Ok(())
    }

    fn checkpoint_and_validate(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        commit_message: &str,
        summary: &str,
        run_project_tests: bool,
    ) -> Result<CheckpointValidationOutcome> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        let base_branch = workspace::resolve_base_branch(repo_root, None);
        let base_ref = resolve_accepted_base_ref(repo_root, &base_branch);
        let accepted_base_sha = git_rev_parse_ref(repo_root, &base_ref).ok();
        let (candidate_sha, checkpoint_id) = stage_checkpoint_and_commit_native(
            worktree_root,
            &base_ref,
            task_id,
            commit_message,
            summary,
        )?;
        let candidate_tree_sha = git_rev_parse_tree(worktree_root).ok();

        // 1. Run Decapod native validation kernel. NEVER filter or drop any
        //    reported failure! When validating as an actor other than the
        //    parent process's `DECAPOD_AGENT_ID` and a linked `pincher` worker
        //    executable is configured, dispatch to the linked binary's
        //    `DECAPOD_VALIDATE_WORKER=1` entry (`decapod_kernel::run()`) so
        //    multi-actor validation stays isolated without mutating process env.
        let store = Store {
            kind: StoreKind::Repo,
            root: repo_root.join(".decapod").join("data"),
        };
        let env_matches_actor = std::env::var("DECAPOD_AGENT_ID").as_deref() == Ok(agent_id);
        let ambient_ci = std::env::var_os("GITHUB_ACTIONS").is_some()
            || std::env::var_os("BUILDKITE").is_some()
            || std::env::var_os("CI").is_some();
        let decapod_report: std::result::Result<decapod_validate::ValidationReport, String> =
            if (!env_matches_actor || ambient_ci)
                && let Some(ref worker_bin) = self.worker_binary
            {
                let active_pw = self.current_session_password();
                run_linked_validation_worker(
                    worker_bin,
                    &store.root,
                    repo_root,
                    worktree_root,
                    agent_id,
                    active_pw.as_deref(),
                )
            } else {
                decapod_validate::run_validation(
                    &store,
                    repo_root,
                    worktree_root,
                    false,
                    false,
                    false,
                )
                .map_err(|e| e.to_string())
            };

        let mut failures = Vec::new();
        let mut pass_count = 0u32;
        let mut fail_count = 0u32;
        let mut human_auth_required = false;
        let mut validated_report: Option<decapod_validate::ValidationReport> = None;

        match decapod_report {
            Ok(report) => {
                pass_count = pass_count.saturating_add(report.pass_count);
                human_auth_required = report.human_authorization_required;
                for failure in &report.failures {
                    fail_count = fail_count.saturating_add(1);
                    failures.push(redact_secrets(failure));
                }
                if report.fail_count > 0 && failures.is_empty() {
                    fail_count = fail_count.saturating_add(report.fail_count);
                    failures.push(format!(
                        "decapod validation reported {} failed gate(s) with status={}",
                        report.fail_count, report.status
                    ));
                }
                if report.fail_count == 0 && !report.human_authorization_required {
                    validated_report = Some(report);
                }
            }
            Err(err) => {
                fail_count = fail_count.saturating_add(1);
                failures.push(format!(
                    "decapod validation error: {}",
                    redact_secrets(&err)
                ));
            }
        }

        // 2. Run project proof commands from `.decapod/config.toml` `[proof].commands`
        //    or auto-detected project runners. These can ONLY add failures, NEVER
        //    override or promote a failed Decapod validation!
        let mut checks = Vec::new();
        if run_project_tests {
            let commands = discover_proof_commands(worktree_root);
            for cmd_str in commands {
                let check = run_proof_command(worktree_root, &cmd_str);
                if check.passed {
                    pass_count = pass_count.saturating_add(1);
                } else {
                    fail_count = fail_count.saturating_add(1);
                    failures.push(format!(
                        "proof command `{}` failed (exit {:?}): {}",
                        check.command, check.exit_code, check.output_excerpt
                    ));
                }
                checks.push(check);
            }
        }

        // 3. Build or read back canonical Decapod ValidationReceipt ONLY when
        //    Decapod validation AND all required checks passed with zero failures.
        let decapod_passed = validated_report.is_some() && fail_count == 0 && !human_auth_required;
        let canonical_receipt = if let Some(ref report) = validated_report
            && decapod_passed
        {
            let fp = project_specs::repo_signal_fingerprint(worktree_root)
                .unwrap_or_else(|_| "unavailable".to_string());
            let traj = trajectory::load_trajectory_cookie(worktree_root)
                .ok()
                .flatten();
            match decapod_validate::build_validation_receipt(
                report,
                candidate_sha.clone(),
                fp,
                traj.as_ref(),
            ) {
                Ok(receipt) => {
                    if let Err(err) = receipt.validate_integrity() {
                        fail_count = fail_count.saturating_add(1);
                        failures.push(format!("canonical validation receipt invalid: {err}"));
                        None
                    } else {
                        // Persist canonical validation receipt inside `.decapod/governance.json`
                        // through Decapod's `governance_document::write_section` API so
                        // independent reconciliation and restart readback verify it directly.
                        if let Ok(val) = serde_json::to_value(&receipt)
                            && let Err(err) = governance_document::write_section(
                                worktree_root,
                                "validation",
                                &val,
                            )
                        {
                            fail_count = fail_count.saturating_add(1);
                            failures.push(format!(
                                "failed to persist canonical validation receipt: {err}"
                            ));
                            None
                        } else {
                            Some(receipt)
                        }
                    }
                }
                Err(err) => {
                    fail_count = fail_count.saturating_add(1);
                    failures.push(format!(
                        "failed to construct canonical Decapod validation receipt: {err}"
                    ));
                    None
                }
            }
        } else {
            None
        };

        let outcome = finalize_validation_outcome(
            repo_root,
            &candidate_sha,
            candidate_tree_sha,
            accepted_base_sha,
            checkpoint_id,
            canonical_receipt,
            pass_count,
            fail_count,
            failures,
            checks,
            human_auth_required,
            None,
            None,
        );

        // Surface action-effect persistence failure truthfully (do not swallow!).
        self.record_action_effect(
            repo_root,
            task_id,
            &format!(
                "[pincher:{}] candidate={} authority_status={} proof_applicability={} receipt={} agent={}",
                self.transport().as_str(),
                &candidate_sha[..12.min(candidate_sha.len())],
                outcome.validation.authority_status.as_str(),
                outcome.proof.proof_applicability.as_str(),
                outcome
                    .validation
                    .kernel_receipt_sha256
                    .as_deref()
                    .unwrap_or("none"),
                agent_id,
            ),
        )?;

        Ok(outcome)
    }

    fn reconcile_run_authority(
        &self,
        repo_root: &Path,
        worktree_root: Option<&Path>,
        task_id: Option<&str>,
        validation: Option<&ValidationRecord>,
        proof: Option<&ProofRecord>,
    ) -> AuthorityReconciliation {
        reconcile_canonical_authority(
            repo_root,
            worktree_root,
            task_id,
            &self.agent_id,
            validation,
            proof,
        )
    }

    fn recover_ordinary_blocker(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        blocker_code: &str,
    ) -> Result<RecoveryOutcome> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        reject_operator_impersonation(agent_id)?;
        let code = blocker_code.trim().to_ascii_uppercase();
        if is_external_permission_blocker(&code) {
            return Ok(RecoveryOutcome {
                recovered: false,
                blocker_code: code,
                action_taken: "none".to_string(),
                detail: "external permission or authority denial cannot be self-recovered, retried, or fabricated into approval"
                    .to_string(),
            });
        }
        if is_irreducible_human_blocker(&code) {
            return Ok(RecoveryOutcome {
                recovered: false,
                blocker_code: code,
                action_taken: "none".to_string(),
                detail: "irreducible authority or contract-weakening gate cannot be self-recovered by runtime"
                    .to_string(),
            });
        }

        match code.as_str() {
            "SOURCE_CONTRACT_CHANGED"
            | "STALE_COMMAND_CONTRACT"
            | "REVIEWED_SOURCES_DIGEST_STALE" => {
                let base_branch = workspace::resolve_base_branch(repo_root, None);
                let base_ref = resolve_accepted_base_ref(repo_root, &base_branch);
                reconcile_monotonic_contract_digests(
                    repo_root,
                    worktree_root,
                    &base_ref,
                    &code,
                    None,
                )
            }
            "OUT_OF_SYNC_SPECS" | "SPECS_OUT_OF_SYNC" | "STALE_SPECS_FINGERPRINT" => {
                project_specs::refresh_specs_manifest(worktree_root, &[]).map_err(|e| {
                    anyhow!(
                        "native specs.refresh failed during recovery: {}",
                        redact_secrets(&e.to_string())
                    )
                })?;
                Ok(RecoveryOutcome {
                    recovered: true,
                    blocker_code: code,
                    action_taken: "specs.refresh".to_string(),
                    detail: "Refreshed Decapod living-specs manifest via native kernel".to_string(),
                })
            }
            "SESSION_REQUIRED" | "SESSION_MISSING" | "SESSION_EXPIRED" => {
                // Anchor session recovery to the canonical repository root so both
                // `repo_root` and linked worktree invocations resolve the same
                // machine-scoped session record (`read_agent_session_with_governance_fallback`).
                let receipt = decapod_kernel::acquire_session_library(
                    repo_root,
                    agent_id,
                    self.current_session_password().as_deref(),
                    None,
                )
                .map_err(|e| {
                    anyhow!(
                        "native session.acquire failed during recovery: {}",
                        redact_secrets(&e.to_string())
                    )
                })?;
                if !receipt.session_password.trim().is_empty()
                    && let Ok(mut guard) = self.dynamic_session_password.lock()
                {
                    *guard = Some(receipt.session_password);
                }
                Ok(RecoveryOutcome {
                    recovered: true,
                    blocker_code: code,
                    action_taken: "session.acquire".to_string(),
                    detail: format!(
                        "Acquired basic-trust Decapod session for `{agent_id}` (reused={})",
                        receipt.reused
                    ),
                })
            }
            "EXECUTION_CUSTODY_STALE"
            | "VALIDATION_HISTORY_TASK_STALE"
            | "LEASE_EXPIRED"
            | "TASK_LEASE_EXPIRED" => {
                let store_root = repo_root.join(".decapod").join("data");
                todo::renew_claim_lease(&store_root, task_id, agent_id, Some(3600)).map_err(
                    |e| {
                        anyhow!(
                            "native todo.renew_claim_lease failed for {task_id}: {}",
                            redact_secrets(&e.to_string())
                        )
                    },
                )?;
                Ok(RecoveryOutcome {
                    recovered: true,
                    blocker_code: code,
                    action_taken: "todo.renew_lease".to_string(),
                    detail: format!(
                        "Renewed exclusive Decapod task lease on `{task_id}` for `{agent_id}`"
                    ),
                })
            }
            "WORKTREE_DETACHED" | "WORKSPACE_CUSTODY_REATTACH" => {
                let _status = workspace::get_workspace_status(worktree_root).map_err(|e| {
                    anyhow!(
                        "native workspace.status failed during custody re-attachment: {}",
                        redact_secrets(&e.to_string())
                    )
                })?;
                let store_root = repo_root.join(".decapod").join("data");
                todo::renew_claim_lease(&store_root, task_id, agent_id, Some(3600)).map_err(
                    |e| {
                        anyhow!(
                            "native todo.renew_claim_lease failed during custody re-attachment: {}",
                            redact_secrets(&e.to_string())
                        )
                    },
                )?;
                Ok(RecoveryOutcome {
                    recovered: true,
                    blocker_code: code,
                    action_taken: "workspace.reattach".to_string(),
                    detail: format!(
                        "Re-verified worktree status and renewed task custody `{task_id}` for `{agent_id}`"
                    ),
                })
            }
            _ => Ok(RecoveryOutcome {
                recovered: false,
                blocker_code: code,
                action_taken: "none".to_string(),
                detail: "blocker is not an ordinary agent-recoverable Decapod maintenance step"
                    .to_string(),
            }),
        }
    }

    fn consume_decision_and_execute(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        decision: &PendingDecision,
        receipt: &DecisionReceipt,
        run_project_tests: bool,
    ) -> Result<DecisionExecutionOutcome> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        reject_operator_impersonation(agent_id)?;
        let action = receipt.action.trim().to_ascii_lowercase();
        if !matches!(action.as_str(), "approve" | "approved" | "grant") {
            return Ok(DecisionExecutionOutcome {
                executed: false,
                action_taken: "none".to_string(),
                validation: None,
                detail: format!(
                    "decision `{}` action `{}` is non-approval; no Decapod mutation executed",
                    decision.decision_id, action
                ),
            });
        }

        let is_contract_gate = decision.category == "repository_contract_transition"
            || decision.scope.as_deref() == Some("repo.pr-readiness.v1");
        let is_plan_gate = decision.category == "plan_approval"
            || decision.scope.as_deref() == Some("workbranch.plan.approve");

        if is_contract_gate {
            let consume_out =
                self.consume_policy_transition_receipt(worktree_root, decision, receipt)?;
            let outcome = self.checkpoint_and_validate(
                repo_root,
                worktree_root,
                agent_id,
                task_id,
                &format!("Apply authorized decision {}", decision.decision_id),
                &format!(
                    "Consumed policy transition receipt {} ({}, carrier={:?})",
                    decision.decision_id, receipt.receipt_id, consume_out.carrier
                ),
                run_project_tests,
            )?;
            return Ok(DecisionExecutionOutcome {
                executed: true,
                action_taken: "policy.consume_and_validate".to_string(),
                validation: Some(outcome),
                detail: format!(
                    "Consumed independently authenticated policy receipt ({:?}, scope `{}`) via `decapod govern policy consume` and read back canonical Decapod validation receipt",
                    consume_out.carrier, consume_out.scope
                ),
            });
        }

        self.approve_workbranch_plan(worktree_root)?;

        if is_plan_gate {
            let outcome = self.checkpoint_and_validate(
                repo_root,
                worktree_root,
                agent_id,
                task_id,
                &format!("Apply authorized decision {}", decision.decision_id),
                &format!(
                    "Consumed decision {} ({})",
                    decision.decision_id, receipt.receipt_id
                ),
                run_project_tests,
            )?;
            return Ok(DecisionExecutionOutcome {
                executed: true,
                action_taken: "plan.approve_and_validate".to_string(),
                validation: Some(outcome),
                detail: format!(
                    "Consumed authorized decision `{}` and read back canonical Decapod validation receipt",
                    decision.decision_id
                ),
            });
        }

        Ok(DecisionExecutionOutcome {
            executed: true,
            action_taken: "govern.plan.approve".to_string(),
            validation: None,
            detail: format!(
                "Consumed decision `{}` and advanced workbranch governance plan",
                decision.decision_id
            ),
        })
    }

    fn verify_cloud_decision(
        &self,
        decision: &PendingDecision,
        evidence: Option<&CloudDecisionEvidence>,
    ) -> CloudVerificationOutcome {
        verify_cloud_decision_strict(self.cloud_verifier.as_ref(), decision, evidence)
    }

    fn current_task_lease_generation(&self, repo_root: &Path, task_id: &str) -> Option<u64> {
        let store_root = repo_root.join(".decapod").join("data");
        todo::capture_execution_custody(&store_root, task_id, &self.agent_id)
            .ok()
            .and_then(|val| val.get("lease_generation").and_then(|v| v.as_u64()))
    }

    fn read_task_scope(&self, repo_root: &Path, task_id: &str) -> Result<Option<String>> {
        let store_root = repo_root.join(".decapod").join("data");
        let task = todo::get_task(&store_root, task_id)
            .map_err(|e| anyhow!("native todo.get failed for `{task_id}`: {e}"))?;
        Ok(task.map(|t| t.scope))
    }

    fn record_spec_review(
        &self,
        _repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        path: &str,
        disposition: &str,
        reason: &str,
    ) -> Result<()> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        reject_operator_impersonation(agent_id)?;
        let trimmed_path = path.trim();
        let trimmed_disp = disposition.trim();
        if !matches!(
            trimmed_disp,
            "updated" | "unchanged-with-reason" | "requires-decision"
        ) {
            return Err(anyhow!(
                "invalid spec review disposition `{trimmed_disp}`; expected `updated`, `unchanged-with-reason`, or `requires-decision`"
            ));
        }
        let worker_bin = self
            .worker_binary
            .clone()
            .or_else(|| std::env::current_exe().ok())
            .ok_or_else(|| {
                anyhow!("unable to locate linked pincher binary for kernel review-spec")
            })?;
        let mut cmd = Command::new(&worker_bin);
        cmd.current_dir(worktree_root).env_clear();
        for var in ALLOWED_SUBPROCESS_ENV_VARS {
            if let Ok(val) = std::env::var(var) {
                cmd.env(var, val);
            }
        }
        cmd.env("DISABLE_TELEMETRY", "1")
            .env("DO_NOT_TRACK", "1")
            .env("DECAPOD_KERNEL_SUBCOMMAND", "1")
            .env("DECAPOD_AGENT_ID", agent_id)
            .args([
                "govern",
                "plan",
                "review-spec",
                "--path",
                trimmed_path,
                "--disposition",
                trimmed_disp,
                "--reason",
                reason,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(pw) = self.current_session_password() {
            cmd.env("DECAPOD_SESSION_PASSWORD", pw);
        }
        let out = cmd
            .output()
            .context("failed to execute linked decapod `govern plan review-spec`")?;
        if !out.status.success() {
            let detail = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let msg = if !detail.trim().is_empty() {
                detail.trim()
            } else {
                stdout.trim()
            };
            return Err(anyhow!("{}", redact_secrets(msg)));
        }
        Ok(())
    }
}

/// Canonical living-spec paths accepted by Decapod's `govern plan review-spec`
/// surface (`ARCHITECTURE.md`, `INTERFACES.md`, `OPERATIONS.md`, `SECURITY.md`).
pub const REVIEWABLE_LIVING_SPECS: &[&str] = &[
    ".decapod/managed/specs/INTERFACES.md",
    ".decapod/managed/specs/ARCHITECTURE.md",
    ".decapod/managed/specs/SECURITY.md",
    ".decapod/managed/specs/OPERATIONS.md",
];

/// Minimum external `decapod` kernel version compatible with Pincher's
/// typed process RPC contract (`TodoClaimParams`, `TodoAddParams`,
/// `WorkspaceEnsureParams`, `ContextResolveParams`, and `action write`).
pub const MIN_PROCESS_KERNEL_VERSION: (u64, u64, u64) = (0, 180, 0);

/// Capabilities that an external `decapod` binary MUST advertise via
/// `decapod capabilities --format json` before Pincher will admit process-mode
/// mutating or governed RPC operations.
pub const REQUIRED_PROCESS_CAPABILITIES: &[&str] = &[
    "todo.add",
    "todo.claim",
    "workspace.ensure",
    "workspace.status",
    "context.resolve",
    "prompt.eval",
    "action.admit",
    "validate.run",
];

/// Negotiated capability summary for an external `decapod` binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessKernelCapabilities {
    pub version: String,
    pub advertised_capabilities: BTreeSet<String>,
}

fn parse_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let core = raw
        .trim()
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    Some((major, minor, patch))
}

/// Validate that a caller-supplied actor identifier is explicit, non-`unknown`,
/// and matches the adapter's authenticated principal. Never grant authority
/// from an arbitrary actor label that disagrees with the bound session actor.
pub fn validate_actor_principal(authenticated_actor: &str, requested_actor: &str) -> Result<()> {
    let auth = authenticated_actor.trim();
    let req = requested_actor.trim();
    if auth.is_empty() || auth == "unknown" || req.is_empty() || req == "unknown" {
        return Err(anyhow!(
            "AUTHORING_ACTOR_REQUIRED: explicit non-'unknown' actor identity is required"
        ));
    }
    if auth != req {
        return Err(anyhow!(
            "ACTOR_PRINCIPAL_MISMATCH: requested actor `{req}` does not match authenticated adapter principal `{auth}`"
        ));
    }
    Ok(())
}

/// Return `true` when ambient CI variables (`GITHUB_ACTIONS`, `BUILDKITE`)
/// belong to an outer runner whose checkout directory does NOT contain `cwd`
/// (e.g., disposable integration-test repositories in `/tmp`). When `cwd` IS
/// inside the CI checkout, preserve ambient CI variables so Decapod's
/// `scope=ci_local` guard remains intact.
fn should_isolate_ambient_ci(cwd: &Path) -> bool {
    let ambient_ci =
        std::env::var_os("GITHUB_ACTIONS").is_some() || std::env::var_os("BUILDKITE").is_some();
    if !ambient_ci {
        return false;
    }
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for var in ["GITHUB_WORKSPACE", "BUILDKITE_BUILD_CHECKOUT_PATH"] {
        if let Ok(ws) = std::env::var(var)
            && !ws.trim().is_empty()
        {
            let ws_path = PathBuf::from(ws.trim());
            let canon_ws = fs::canonicalize(&ws_path).unwrap_or(ws_path);
            if canon_cwd.starts_with(&canon_ws) {
                return false;
            }
        }
    }
    true
}

/// Process-based Decapod adapter executing an external `decapod` binary via
/// `decapod capabilities --format json`, `decapod eval --stdin --format json`,
/// `decapod rpc --stdin`, `decapod action write`, `decapod govern`, and
/// `decapod validate --format json`.
/// Secrets are NEVER placed in `argv`, and failures NEVER fall back to native.
#[derive(Clone)]
pub struct ProcessDecapodAdapter {
    binary: PathBuf,
    repo_root: Option<PathBuf>,
    agent_id: String,
    session_password: Option<String>,
    dynamic_session_password: Arc<Mutex<Option<String>>>,
    capabilities_cache: Arc<OnceLock<std::result::Result<ProcessKernelCapabilities, String>>>,
    cloud_verifier: Option<CloudDecisionVerifier>,
    envelope_log: Arc<Mutex<Vec<EnvelopeAuditRecord>>>,
}

impl fmt::Debug for ProcessDecapodAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessDecapodAdapter")
            .field("binary", &self.binary)
            .field("repo_root", &self.repo_root)
            .field("agent_id", &self.agent_id)
            .field(
                "session_password",
                &self
                    .current_session_password()
                    .as_ref()
                    .map(|_| "[REDACTED]"),
            )
            .field("cloud_verifier_configured", &self.cloud_verifier.is_some())
            .field(
                "envelope_audit_count",
                &self.envelope_log.lock().map(|g| g.len()).unwrap_or(0),
            )
            .finish()
    }
}

// The 0.208.0 sidecar exposes custody on todo claim-status. Its expiry
// is a Unix timestamp in seconds followed by Z.
fn sidecar_claim_generation(
    value: &serde_json::Value,
    id: &str,
    actor: &str,
    now: i64,
) -> Option<u64> {
    let claim = value.get("claim_status")?;
    let expires = claim["lease_expires_at"]
        .as_str()?
        .strip_suffix('Z')?
        .parse::<i64>()
        .ok()?;
    if value["cmd"] != "todo.claim-status"
        || value["status"] != "ok"
        || value["source"] != "state"
        || value["id"] != id
        || actor.is_empty()
        || claim["assigned_to"] != actor
        || !matches!(claim["task_status"].as_str(), Some("open" | "in_progress"))
        || !matches!(
            claim["lease_authority"].as_str(),
            Some("local_single_host" | "remote_cas_authoritative")
        )
        || expires <= now
    {
        return None;
    }
    claim["lease_generation"]
        .as_u64()
        .filter(|generation| *generation > 0)
}

impl ProcessDecapodAdapter {
    fn confirmed_claim_generation(
        &self,
        root: &Path,
        id: &str,
        response: &serde_json::Value,
    ) -> Result<Option<u64>> {
        let live = self.current_task_lease_generation(root, id);
        if self.requires_claim_generation(root) {
            let outcome = &response["result"];
            let claim = &outcome["result"];
            if outcome["status"] != "ok"
                || outcome["id"] != id
                || claim["status"] != "ok"
                || claim["mode"] != "exclusive"
                || claim["assigned_to"] != self.agent_id
                || claim["authority_granted"] != true
                || live.is_none()
                || claim["lease_generation"].as_u64() != live
            {
                return Err(TodoBindingError::BackendUnavailable {
                    reason: "Decapod did not confirm the current exclusive claim generation".into(),
                    operation_id: None,
                }
                .into());
            }
        }
        Ok(live)
    }

    pub fn new(agent_id: impl Into<String>) -> Self {
        let binary = std::env::var("DECAPOD_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("decapod"));
        Self {
            binary,
            repo_root: None,
            agent_id: agent_id.into(),
            session_password: std::env::var("DECAPOD_SESSION_PASSWORD").ok(),
            dynamic_session_password: Arc::new(Mutex::new(None)),
            capabilities_cache: Arc::new(OnceLock::new()),
            cloud_verifier: None,
            envelope_log: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn record_envelope(&self, mut record: EnvelopeAuditRecord) {
        let pw = self.current_session_password();
        let extra: Vec<&str> = pw.as_deref().into_iter().collect();
        record.redact_in_place(&extra);
        if let Ok(mut guard) = self.envelope_log.lock() {
            guard.push(record);
        }
    }

    /// Return all secret-redacted [`EnvelopeAuditRecord`]s captured across
    /// [`DecapodControlPlane`] calls on this adapter.
    pub fn envelope_audit_log(&self) -> Vec<EnvelopeAuditRecord> {
        self.envelope_log
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Clear the in-memory envelope audit log on this adapter.
    pub fn clear_envelope_audit_log(&self) {
        if let Ok(mut guard) = self.envelope_log.lock() {
            guard.clear();
        }
    }

    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self.capabilities_cache = Arc::new(OnceLock::new());
        self
    }

    pub fn with_session_password(mut self, password: Option<String>) -> Self {
        self.session_password = password;
        self
    }

    /// Attach an independent Cloud decision verifier callback (#19).
    pub fn with_cloud_verifier(mut self, verifier: CloudDecisionVerifier) -> Self {
        self.cloud_verifier = Some(verifier);
        self
    }

    /// Invoke `decapod govern policy consume` under the adapter's basic-trust
    /// agent identity to verify and persist an independently authenticated
    /// transition receipt (Ed25519 v1, WebAuthn v2, or verified Cloud decision)
    /// before re-running exact-candidate validation (#2294).
    pub fn consume_policy_transition_receipt(
        &self,
        worktree_root: &Path,
        decision: &PendingDecision,
        receipt: &DecisionReceipt,
    ) -> Result<PolicyConsumeOutcome> {
        let pw = self.current_session_password();
        execute_policy_consume_cli(
            &self.binary,
            worktree_root,
            &self.agent_id,
            pw.as_deref(),
            decision,
            receipt,
        )
    }

    pub fn for_repo(repo_root: impl Into<PathBuf>, agent_id: impl Into<String>) -> Self {
        let mut s = Self::new(agent_id);
        s.repo_root = Some(repo_root.into());
        s
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    fn current_session_password(&self) -> Option<String> {
        if let Ok(guard) = self.dynamic_session_password.lock()
            && let Some(ref pw) = *guard
            && !pw.trim().is_empty()
        {
            return Some(pw.clone());
        }
        self.session_password.clone()
    }

    fn base_command(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.current_dir(cwd)
            .env("DECAPOD_AGENT_ID", &self.agent_id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(ref pw) = self.current_session_password() {
            // Passed strictly via env, NEVER argv.
            cmd.env("DECAPOD_SESSION_PASSWORD", pw);
        } else {
            // Never inherit another principal's ambient session credentials.
            cmd.env_remove("DECAPOD_SESSION_PASSWORD")
                .env_remove("DECAPOD_SESSION_TOKEN");
        }
        if should_isolate_ambient_ci(cwd) {
            cmd.env_remove("GITHUB_ACTIONS")
                .env_remove("BUILDKITE")
                .env_remove("GITHUB_BASE_REF")
                .env_remove("BUILDKITE_PULL_REQUEST_BASE_BRANCH");
        }
        cmd
    }

    /// Negotiate version and required RPC capabilities from the configured
    /// external `decapod` binary (`decapod capabilities --format json`).
    /// Fails closed on unsupported versions or missing capabilities.
    pub fn negotiate_capabilities(&self) -> Result<ProcessKernelCapabilities> {
        let cached = self.capabilities_cache.get_or_init(|| {
            let output = Command::new(&self.binary)
                .args(["capabilities", "--format", "json"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .map_err(|e| {
                    format!(
                        "PROCESS_KERNEL_UNAVAILABLE: failed to spawn {} capabilities --format json: {e}",
                        self.binary.display()
                    )
                })?;
            let stdout = String::from_utf8_lossy(&output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            if !output.status.success() {
                return Err(format!(
                    "PROCESS_KERNEL_INCOMPATIBLE: {} capabilities --format json exited {:?}: {}",
                    self.binary.display(),
                    output.status.code(),
                    redact_secrets(if !stderr.trim().is_empty() {
                        stderr.trim()
                    } else {
                        stdout.trim()
                    })
                ));
            }
            let parsed: serde_json::Value = serde_json::from_str(&stdout).map_err(|e| {
                format!(
                    "PROCESS_KERNEL_INCOMPATIBLE: {} capabilities --format json returned invalid JSON: {e}",
                    self.binary.display()
                )
            })?;
            let version = parsed
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    format!(
                        "PROCESS_KERNEL_INCOMPATIBLE: {} capabilities output missing `version`",
                        self.binary.display()
                    )
                })?
                .to_string();
            let triple = parse_semver_triple(&version).ok_or_else(|| {
                format!(
                    "PROCESS_KERNEL_INCOMPATIBLE: unparseable decapod version `{version}`"
                )
            })?;
            if triple < MIN_PROCESS_KERNEL_VERSION {
                return Err(format!(
                    "PROCESS_KERNEL_INCOMPATIBLE: external decapod `{version}` is older than minimum required `{}.{}.{}`",
                    MIN_PROCESS_KERNEL_VERSION.0,
                    MIN_PROCESS_KERNEL_VERSION.1,
                    MIN_PROCESS_KERNEL_VERSION.2
                ));
            }
            let advertised_capabilities: BTreeSet<String> = parsed
                .get("capabilities")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            item.get("name")
                                .and_then(|n| n.as_str())
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let missing: Vec<&str> = REQUIRED_PROCESS_CAPABILITIES
                .iter()
                .copied()
                .filter(|req| !advertised_capabilities.contains(*req))
                .collect();
            if !missing.is_empty() {
                return Err(format!(
                    "PROCESS_KERNEL_INCOMPATIBLE: external decapod `{version}` missing required capabilities [{}]",
                    missing.join(", ")
                ));
            }
            Ok(ProcessKernelCapabilities {
                version,
                advertised_capabilities,
            })
        });

        match cached {
            Ok(caps) => Ok(caps.clone()),
            Err(msg) => Err(anyhow!("{msg}")),
        }
    }

    pub fn call_rpc_stdin(
        &self,
        cwd: &Path,
        op: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let request = RpcRequest {
            op: op.to_string(),
            params,
            id: format!("rpc_{}", ulid::Ulid::new().to_string().to_lowercase()),
            session: None,
        };
        let mut child = self
            .base_command(cwd)
            .args(["rpc", "--stdin"])
            .spawn()
            .with_context(|| format!("failed to spawn {} rpc --stdin", self.binary.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(serde_json::to_string(&request)?.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&stdout) {
            return Ok(val);
        }
        if let Ok(val) = parse_json_document::<serde_json::Value>(op, &stdout) {
            return Ok(val);
        }
        if !output.status.success() {
            return Err(anyhow!(
                "decapod rpc --stdin ({op}) failed: {}",
                redact_secrets(if !stderr.trim().is_empty() {
                    stderr.trim()
                } else {
                    stdout.trim()
                })
            ));
        }
        Err(anyhow!(
            "decapod rpc --stdin ({op}) returned non-JSON output: {}",
            redact_secrets(stdout.trim())
        ))
    }

    /// Invoke `decapod rpc --stdin` with typed parameters and return the raw
    /// stdout string so [`crate::adapter_envelopes`] can parse the full
    /// [`decapod_kernel::core::rpc::RpcResponse`] (including structured
    /// `error`, `interlock`, `blocked_by`, `allowed_next_ops`, and `receipt`
    /// even when the subprocess exits non-zero).
    pub fn call_rpc_raw_json<P: Serialize>(
        &self,
        cwd: &Path,
        port_method: &str,
        op: &str,
        params: &P,
    ) -> std::result::Result<String, DecapodPortError> {
        let pw = self.current_session_password();
        let extra: Vec<&str> = pw.as_deref().into_iter().collect();
        self.negotiate_capabilities()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: port_method.to_string(),
                reason: redact_secrets_with_extra(&e.to_string(), &extra),
            })?;
        let params_val =
            serde_json::to_value(params).map_err(|e| DecapodPortError::Incomplete {
                operation: port_method.to_string(),
                reason: format!("failed to serialize typed RPC params for `{op}`: {e}"),
            })?;
        let request = RpcRequest {
            op: op.to_string(),
            params: params_val,
            id: format!("rpc_{}", ulid::Ulid::new().to_string().to_lowercase()),
            session: None,
        };
        let mut child = self
            .base_command(cwd)
            .args(["rpc", "--stdin"])
            .spawn()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: port_method.to_string(),
                reason: format!("failed to spawn {} rpc --stdin: {e}", self.binary.display()),
            })?;
        if let Some(mut stdin) = child.stdin.take() {
            let payload =
                serde_json::to_string(&request).map_err(|e| DecapodPortError::Incomplete {
                    operation: port_method.to_string(),
                    reason: format!("failed to encode RpcRequest for `{op}`: {e}"),
                })?;
            stdin
                .write_all(payload.as_bytes())
                .map_err(|e| DecapodPortError::Incomplete {
                    operation: port_method.to_string(),
                    reason: format!("failed to write RpcRequest stdin for `{op}`: {e}"),
                })?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: port_method.to_string(),
                reason: format!(
                    "failed to read output from {} rpc --stdin: {e}",
                    self.binary.display()
                ),
            })?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if !stdout.trim().is_empty() {
            return Ok(stdout);
        }
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        Err(DecapodPortError::Incomplete {
            operation: port_method.to_string(),
            reason: redact_secrets_with_extra(
                if !stderr.trim().is_empty() {
                    stderr.trim()
                } else {
                    "external decapod rpc produced empty output"
                },
                &extra,
            ),
        })
    }

    /// Invoke `decapod rpc --stdin` using a pinned `decapod_kernel::core::rpc`
    /// typed parameter struct and enforce `success == true`.
    pub fn call_rpc_typed<P: Serialize>(
        &self,
        cwd: &Path,
        op: &str,
        params: &P,
    ) -> Result<serde_json::Value> {
        self.negotiate_capabilities()?;
        let params_val = serde_json::to_value(params)
            .with_context(|| format!("failed to serialize typed RPC params for `{op}`"))?;
        let resp = self.call_rpc_stdin(cwd, op, params_val)?;
        if resp.get("success").and_then(|v| v.as_bool()) != Some(true) {
            let code = resp
                .pointer("/error/code")
                .and_then(|v| v.as_str())
                .unwrap_or("rpc_error");
            let msg = resp
                .pointer("/error/message")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| resp.to_string());
            return Err(anyhow!(
                "process rpc `{op}` rejected ({code}): {}",
                redact_secrets(&msg)
            ));
        }
        Ok(resp)
    }

    fn stage_checkpoint_and_commit_process(
        &self,
        worktree_root: &Path,
        commit_message: &str,
        summary: &str,
    ) -> Result<(String, Option<String>)> {
        let status = git_status_porcelain(worktree_root);
        let mut checkpoint_id: Option<String> = None;

        if !status.trim().is_empty() {
            let add_status = Command::new("git")
                .current_dir(worktree_root)
                .args(["add", "-A"])
                .status()
                .context("failed to run git add -A")?;
            if !add_status.success() {
                return Err(anyhow!("git add -A failed in {}", worktree_root.display()));
            }

            // Unstage machine-owned `.decapod/data` and `.decapod/governance.json`
            // so `decapod govern artifacts checkpoint` hashes authored material cleanly.
            let _ = Command::new("git")
                .current_dir(worktree_root)
                .args([
                    "reset",
                    "-q",
                    "HEAD",
                    "--",
                    ".decapod/data",
                    governance_document::GOVERNANCE_PATH,
                ])
                .status();

            let diff_cached = Command::new("git")
                .current_dir(worktree_root)
                .args(["diff", "--cached", "--quiet"])
                .status()?;
            let gov_dirty = !Command::new("git")
                .current_dir(worktree_root)
                .args([
                    "diff",
                    "--quiet",
                    "--",
                    governance_document::GOVERNANCE_PATH,
                ])
                .status()?
                .success();
            if !diff_cached.success() || gov_dirty {
                // Whenever living specs are managed in this worktree and staged material
                // changed (including follow-up repair commits after an earlier spec edit),
                // refresh managed spec attestations/manifest via `specs.refresh` BEFORE
                // checkpointing so `decapod validate` never dirties the committed tree
                // (`UNCOMMITTED_PUBLICATION_CONTENT` / `OUT_OF_SYNC_SPECS`).
                let has_managed_specs = worktree_root.join(".decapod/managed/specs").is_dir();
                if has_managed_specs && !diff_cached.success() {
                    let _ = self.call_rpc_typed(
                        worktree_root,
                        "specs.refresh",
                        &decapod_kernel::core::rpc::SpecsRefreshParams {},
                    );
                    let _ = Command::new("git")
                        .current_dir(worktree_root)
                        .args(["add", "-A"])
                        .status();
                    let _ = Command::new("git")
                        .current_dir(worktree_root)
                        .args([
                            "reset",
                            "-q",
                            "HEAD",
                            "--",
                            ".decapod/data",
                            governance_document::GOVERNANCE_PATH,
                        ])
                        .status();
                }

                let cp_id = format!("cp_{}", ulid::Ulid::new().to_string().to_lowercase());
                let clean_msg = redact_secrets(commit_message);
                let subject = clean_msg.lines().next().unwrap_or(&clean_msg).trim();
                let cp_summary = if !subject.is_empty() {
                    subject.to_string()
                } else {
                    redact_secrets(summary)
                };

                let cp_out = self
                    .base_command(worktree_root)
                    .args([
                        "govern",
                        "artifacts",
                        "checkpoint",
                        "--id",
                        &cp_id,
                        "--summary",
                        &cp_summary,
                    ])
                    .output()
                    .context("failed to spawn decapod govern artifacts checkpoint")?;
                if !cp_out.status.success() {
                    let stderr = String::from_utf8_lossy(&cp_out.stderr);
                    let stdout = String::from_utf8_lossy(&cp_out.stdout);
                    return Err(anyhow!(
                        "process govern artifacts checkpoint failed: {}",
                        redact_secrets(if !stderr.trim().is_empty() {
                            stderr.trim()
                        } else {
                            stdout.trim()
                        })
                    ));
                }
                checkpoint_id = Some(cp_id.clone());

                let stage_gov = Command::new("git")
                    .current_dir(worktree_root)
                    .args(["add", governance_document::GOVERNANCE_PATH])
                    .status()
                    .context("failed to stage governance document")?;
                if !stage_gov.success() {
                    return Err(anyhow!("failed to stage .decapod/governance.json"));
                }

                let trailer = format!("Decapod-Checkpoint: {cp_id}");
                let commit_out = Command::new("git")
                    .current_dir(worktree_root)
                    .args([
                        "-c",
                        "user.name=Pincher Runtime",
                        "-c",
                        "user.email=pincher@decapod.local",
                        "commit",
                        "-m",
                        &clean_msg,
                        "-m",
                        &trailer,
                    ])
                    .output()
                    .context("failed to execute git commit")?;
                if !commit_out.status.success() {
                    return Err(anyhow!(
                        "git commit failed: {}",
                        redact_secrets(&String::from_utf8_lossy(&commit_out.stderr))
                    ));
                }
            }
        }

        let head_sha = git_rev_parse_head(worktree_root)?;
        Ok((head_sha, checkpoint_id))
    }
}

impl GovernanceKernel for ProcessDecapodAdapter {
    fn publish_reviewed_workspace(&self, root: &Path) -> Result<serde_json::Value> {
        // Validation and context resolution do not read the core constitution.
        // Resolve it in the reviewed checkout under the publishing session.
        let section = decapod_kernel::core::assets::active_orientation_id();
        let orientation = self.call_rpc_typed(
            root,
            "constitution.get",
            &decapod_kernel::core::rpc::ConstitutionGetParams {
                section: section.to_owned(),
                subsection: None,
                resolved: Some(true),
            },
        )?;
        anyhow::ensure!(
            orientation["result"]["section"].as_str() == Some(section)
                && orientation["result"]["content"]
                    .as_object()
                    .is_some_and(|doc| !doc.is_empty()),
            "Missing publication orientation for the reviewed workspace"
        );
        self.call_rpc_typed(
            root,
            "workspace.publish",
            &decapod_kernel::core::rpc::WorkspacePublishParams {
                title: None,
                description: None,
                snapshot_resume: None,
                provider_artifacts: None,
            },
        )
    }

    fn transport(&self) -> GovernanceTransport {
        GovernanceTransport::ProcessCliRpc
    }

    fn kernel_version(&self) -> String {
        if let Ok(caps) = self.negotiate_capabilities() {
            return caps.version;
        }
        // Fallback probe for non-standard/older external binaries so callers can
        // observe the reported version string rather than silent failure.
        if let Ok(out) = Command::new(&self.binary)
            .args(["capabilities", "--format", "json"])
            .output()
            && out.status.success()
            && let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&out.stdout)
            && let Some(ver) = parsed.get("version").and_then(|v| v.as_str())
            && !ver.trim().is_empty()
        {
            return ver.trim().to_string();
        }
        "unavailable".to_string()
    }

    fn evaluate_prompt(&self, prompt: &str) -> Result<PromptAdmission> {
        let cwd = self
            .repo_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mut child = self
            .base_command(&cwd)
            .args(["eval", "--stdin", "--format", "json"])
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn {} eval --stdin --format json",
                    self.binary.display()
                )
            })?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(prompt.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let parsed: serde_json::Value = serde_json::from_str(&stdout).with_context(|| {
            format!(
                "decapod eval returned non-JSON output (exit {:?}): {}",
                output.status.code(),
                redact_secrets(&String::from_utf8_lossy(&output.stderr))
            )
        })?;
        let status = parsed
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("error")
            .to_string();
        let allowed = status == "allow" && output.status.success();
        let prompt_sha256 = parsed
            .get("prompt_sha256")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let findings = parsed
            .get("findings")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|f| {
                        format!(
                            "{}: {}",
                            f.get("code").and_then(|c| c.as_str()).unwrap_or("finding"),
                            f.get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("blocked")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(PromptAdmission {
            allowed,
            status,
            prompt_sha256,
            findings,
            transport: self.transport().as_str().to_string(),
        })
    }

    fn ensure_local_repo_initialized(&self, repo_root: &Path, auto_init: bool) -> Result<bool> {
        if repo_root.join(".decapod").exists() {
            return Ok(false);
        }
        if !auto_init {
            return Err(anyhow!(
                "repository {} is not initialized with .decapod/ and auto_init is disabled",
                repo_root.display()
            ));
        }
        let output = self
            .base_command(repo_root)
            .args([
                "init",
                "--proof",
                "--all",
                "--no-specs",
                "--no-ci",
                "--no-container-workspaces",
                "--isolation-mode",
                "worktree",
                "--security-profile",
                "host_mediated",
            ])
            .output()
            .context("failed to run decapod init")?;
        if !output.status.success() {
            return Err(anyhow!(
                "decapod init failed: {}",
                redact_secrets(&String::from_utf8_lossy(&output.stderr))
            ));
        }
        Ok(true)
    }

    fn initialize_repository_with_specs(&self, repo_root: &Path) -> Result<()> {
        let output = self
            .base_command(repo_root)
            .args([
                "init",
                "--proof",
                "--all",
                "--no-ci",
                "--no-container-workspaces",
                "--isolation-mode",
                "worktree",
                "--security-profile",
                "host_mediated",
            ])
            .stdin(Stdio::null())
            .output()
            .context("failed to run decapod init")?;
        if !output.status.success() {
            return Err(anyhow!(
                "decapod init failed: {}",
                redact_secrets(&String::from_utf8_lossy(&output.stderr))
            ));
        }
        Ok(())
    }

    fn create_and_claim_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
    ) -> Result<TaskHandle> {
        self.create_and_claim_task_with_scope(repo_root, agent_id, title, intent, &[])
    }

    fn create_and_claim_task_with_scope(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
        path_scope: &[String],
    ) -> Result<TaskHandle> {
        self.create_task_with_lease(repo_root, agent_id, title, intent, path_scope)
            .map(|(task, _)| task)
    }

    fn create_task_with_lease(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
        path_scope: &[String],
    ) -> Result<(TaskHandle, Option<u64>)> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        let add_params = TodoAddParams {
            title: title.chars().take(120).collect(),
            description: redact_secrets(intent).chars().take(1024).collect(),
            priority: "high".to_string(),
            tags: "pincher,governed".to_string(),
            owner: String::new(),
            due: None,
            ref_id: String::new(),
            scope: path_scope.join(","),
            dir: None,
            depends_on: String::new(),
            blocks: String::new(),
            parent: None,
            one_shot: 1,
            external_intent_uri: None,
            sync_policy: None,
        };
        let added = self.call_rpc_typed(repo_root, "todo.add", &add_params)?;
        let task_id = added
            .pointer("/result/id")
            .or_else(|| added.pointer("/result/result/id"))
            .or_else(|| added.get("id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("process todo.add did not return a task id: {added}"))?
            .to_string();

        let claim_params = TodoClaimParams {
            id: task_id.clone(),
            lease_seconds: Some(3600),
            intent_anchor: Some(format!("intent:{}", short_digest(intent))),
        };
        let claim_resp = self.call_rpc_typed(repo_root, "todo.claim", &claim_params)?;
        if let Some(assigned) = claim_resp
            .pointer("/result/result/assigned_to")
            .or_else(|| claim_resp.pointer("/result/assigned_to"))
            .and_then(|v| v.as_str())
            && assigned.trim() != self.agent_id.trim()
        {
            return Err(anyhow!(
                "ACTOR_PRINCIPAL_MISMATCH: todo.claim assigned `{task_id}` to `{assigned}`, expected authenticated principal `{}`",
                self.agent_id
            ));
        }

        let generation = self.confirmed_claim_generation(repo_root, &task_id, &claim_resp)?;
        Ok((
            TaskHandle {
                task_id,
                title: title.to_string(),
                owner: self.agent_id.clone(),
                status: "open".to_string(),
            },
            generation,
        ))
    }

    fn verify_existing_task(&self, repo_root: &Path, task_id: &str) -> Result<TaskHandle> {
        let valid_id = validate_decapod_todo_id(task_id)?;
        let out = self
            .base_command(repo_root)
            .args([
                "todo",
                "get",
                "--format",
                "json",
                "--headless",
                "--id",
                &valid_id,
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| TodoBindingError::BackendUnavailable {
                reason: format!("failed to run `decapod todo get --id {valid_id}`: {e}"),
                operation_id: None,
            })?;
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if !out.status.success() {
            let combined = redact_secrets(&format!("{stdout}\n{stderr}"));
            let lower = combined.to_ascii_lowercase();
            let op_id = extract_operation_id_from_text(&combined);
            if lower.contains("not found")
                || lower.contains("no such task")
                || lower.contains("does not exist")
                || lower.contains("todo_not_found")
            {
                return Err(TodoBindingError::NotFound {
                    todo_id: valid_id,
                    reason: combined.trim().to_string(),
                }
                .into());
            }
            return Err(TodoBindingError::BackendUnavailable {
                reason: if combined.trim().is_empty() {
                    format!(
                        "process todo.get failed for `{valid_id}` (exit {:?})",
                        out.status.code()
                    )
                } else {
                    combined.trim().to_string()
                },
                operation_id: op_id,
            }
            .into());
        }
        let val: serde_json::Value =
            serde_json::from_str(&stdout).map_err(|e| TodoBindingError::BackendUnavailable {
                reason: format!("invalid JSON from `decapod todo get --id {valid_id}`: {e}"),
                operation_id: extract_operation_id_from_text(&stdout),
            })?;
        if val.get("status").and_then(|v| v.as_str()) == Some("not_found") {
            return Err(TodoBindingError::NotFound {
                todo_id: valid_id.clone(),
                reason: format!("Decapod todo `{valid_id}` not found in repository"),
            }
            .into());
        }
        if val.get("status").and_then(|v| v.as_str()) == Some("error")
            || val.get("success").and_then(|v| v.as_bool()) == Some(false)
        {
            let msg = val
                .pointer("/error/message")
                .or_else(|| val.get("message"))
                .and_then(|v| v.as_str())
                .unwrap_or("decapod todo get returned error");
            let op_id = extract_operation_id_from_text(&stdout);
            if msg.to_ascii_lowercase().contains("not found") {
                return Err(TodoBindingError::NotFound {
                    todo_id: valid_id,
                    reason: redact_secrets(msg),
                }
                .into());
            }
            return Err(TodoBindingError::BackendUnavailable {
                reason: redact_secrets(msg),
                operation_id: op_id,
            }
            .into());
        }
        let task_obj = val.get("item").or_else(|| val.get("task")).unwrap_or(&val);
        let returned_id = task_obj
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| TodoBindingError::NotFound {
                todo_id: valid_id.clone(),
                reason: format!(
                    "`decapod todo get` response missing task payload for `{valid_id}`"
                ),
            })?;
        if returned_id != valid_id {
            return Err(TodoBindingError::BackendUnavailable {
                reason: format!(
                    "`decapod todo get` returned mismatched task id `{returned_id}` for requested `{valid_id}`"
                ),
                operation_id: None,
            }
            .into());
        }
        let title = task_obj
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let owner = task_obj
            .get("assigned_to")
            .or_else(|| task_obj.get("owner"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let status = task_obj
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("open")
            .to_string();
        Ok(TaskHandle {
            task_id: returned_id.to_string(),
            title,
            owner,
            status,
        })
    }

    fn bind_existing_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<TaskHandle> {
        self.bind_task_with_lease(repo_root, agent_id, task_id, intent)
            .map(|(task, _)| task)
    }

    fn bind_task_with_lease(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<(TaskHandle, Option<u64>)> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        let existing = self.verify_existing_task(repo_root, task_id)?;
        if is_closed_todo_status(&existing.status) {
            return Err(TodoBindingError::NotOpen {
                todo_id: existing.task_id,
                status: existing.status,
            }
            .into());
        }
        let current_owner = existing.owner.trim();
        if !current_owner.is_empty() && current_owner != self.agent_id.trim() {
            return Err(TodoBindingError::AlreadyClaimed {
                todo_id: existing.task_id,
                owner: current_owner.to_string(),
            }
            .into());
        }
        let claim_params = TodoClaimParams {
            id: existing.task_id.clone(),
            lease_seconds: Some(3600),
            intent_anchor: Some(format!("intent:{}", short_digest(intent))),
        };
        let claim_resp = self
            .call_rpc_typed(repo_root, "todo.claim", &claim_params)
            .map_err(|e| {
                let msg = redact_secrets(&e.to_string());
                let lower = msg.to_ascii_lowercase();
                if lower.contains("already claimed") || lower.contains("lease") {
                    anyhow::Error::new(TodoBindingError::AlreadyClaimed {
                        todo_id: existing.task_id.clone(),
                        owner: if current_owner.is_empty() {
                            "another agent".to_string()
                        } else {
                            current_owner.to_string()
                        },
                    })
                } else {
                    anyhow::Error::new(TodoBindingError::BackendUnavailable {
                        operation_id: extract_operation_id_from_text(&msg),
                        reason: format!(
                            "process todo.claim failed for `{}`: {msg}",
                            existing.task_id
                        ),
                    })
                }
            })?;
        if let Some(assigned) = claim_resp
            .pointer("/result/result/assigned_to")
            .or_else(|| claim_resp.pointer("/result/assigned_to"))
            .and_then(|v| v.as_str())
            && assigned.trim() != self.agent_id.trim()
        {
            return Err(TodoBindingError::AlreadyClaimed {
                todo_id: existing.task_id,
                owner: assigned.trim().to_string(),
            }
            .into());
        }
        let generation =
            self.confirmed_claim_generation(repo_root, &existing.task_id, &claim_resp)?;
        Ok((
            TaskHandle {
                task_id: existing.task_id,
                title: existing.title,
                owner: self.agent_id.clone(),
                status: existing.status,
            },
            generation,
        ))
    }

    fn ensure_isolated_worktree(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
    ) -> Result<WorktreeHandle> {
        self.ensure_isolated_worktree_with_scope(repo_root, agent_id, task_id, branch_hint, &[])
    }

    fn ensure_isolated_worktree_with_scope(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
        path_scope: &[String],
    ) -> Result<WorktreeHandle> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        let canonical_repo =
            fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let base_branch = workspace::resolve_base_branch(&canonical_repo, None);

        if let Some(existing) = refresh_existing_worktree(
            &canonical_repo,
            task_id,
            &base_branch,
            |checkout, branch| {
                let response = self.call_rpc_typed(
                    checkout,
                    "workspace.ensure",
                    &WorkspaceEnsureParams {
                        branch: Some(branch.to_owned()),
                    },
                )?;
                let result = response
                    .get("result")
                    .ok_or_else(|| anyhow!("missing process workspace.ensure result"))?;
                let path = result["worktree_path"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing process workspace.ensure worktree"))?;
                let returned_branch = result["branch"]
                    .as_str()
                    .ok_or_else(|| anyhow!("missing process workspace.ensure branch"))?;
                Ok((PathBuf::from(path), returned_branch.to_owned()))
            },
        )? {
            return Ok(existing);
        }

        let slug = sanitize_branch_slug(branch_hint);
        let branch_name = format!("agent/{}/{task_id}-{slug}", self.agent_id);

        let resp = self.call_rpc_typed(
            &canonical_repo,
            "workspace.ensure",
            &WorkspaceEnsureParams {
                branch: Some(branch_name.clone()),
            },
        )?;

        let wt_path = resp
            .pointer("/result/worktree_path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .or_else(|| workspace::find_workspace_for_task(&canonical_repo, task_id))
            .ok_or_else(|| anyhow!("process workspace.ensure did not materialize a worktree"))?;
        let returned_branch = resp
            .pointer("/result/branch")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or(branch_name);

        if !path_scope.is_empty() {
            let base_ref = resolve_accepted_base_ref(&wt_path, &base_branch);
            let _ = governance_document::initialize_workbranch(
                &wt_path,
                &base_ref,
                Some(&BranchWorkContext {
                    title: format!("Pincher governed run ({task_id})"),
                    intent: branch_hint.to_string(),
                    todo_ids: vec![task_id.to_string()],
                    scope: path_scope.to_vec(),
                }),
            );
        }

        let head_sha = git_rev_parse_head(&wt_path)?;
        Ok(WorktreeHandle {
            repo_root: canonical_repo,
            worktree_path: wt_path,
            branch: returned_branch,
            base_branch,
            head_sha,
        })
    }

    fn resolve_bounded_context(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<BoundedContextBundle> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        let params = ContextResolveParams {
            task_id: Some(task_id.to_string()),
            op: None,
            touched_paths: None,
            intent_tags: None,
            query: Some(redact_secrets(intent)),
            limit: Some(5),
            advisory_token_budget: None,
            as_of: None,
            evidence_plan: None,
            inquisition_queries: None,
            tier: None,
            host_administered_duties: None,
            display_mode: None,
        };
        let _resp = self.call_rpc_typed(worktree_root, "context.resolve", &params)?;
        resolve_bounded_context_common(worktree_root, &self.agent_id, task_id, intent, "process")
    }

    fn observe_inquisition_repo_id(&self, root: &Path, head: &str) -> Option<String> {
        let reply = self
            .call_rpc_typed(root, "observe.workspace", &serde_json::json!({}))
            .ok()?;
        let result = reply.get("result")?;
        let snapshot = result.get("snapshot")?;
        let consistency = snapshot.get("consistency")?;
        if result.get("schema_version")? != "decapod.observe.v1"
            || result.get("read_only")? != true
            || snapshot.get("schema_version")? != "decapod.observe.v1"
            || snapshot.get("read_only")? != true
            || snapshot.get("implicit_fallback_occurred")? != false
            || consistency.get("consistent")? != true
            || consistency.get("partial_read")? != false
            || consistency.get("git_head_moved")? != false
            || snapshot.pointer("/worktree/head_commit")?.as_str()? != head
        {
            return None;
        }
        let id = snapshot.pointer("/repository/repo_id")?.as_str()?.trim();
        (!id.is_empty()).then(|| id.to_owned())
    }

    fn hydrate_inquisition_capsule(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
    ) -> Result<InquisitionContextCapsule> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        if task_id == "read_only_inquiry" {
            return Ok(InquisitionContextCapsule::unavailable(
                None,
                "No task bound to inquiry",
            ));
        }
        let op = "inquisition.handoff";
        let raw = self.call_rpc_raw_json(
            worktree_root,
            "hydrate_inquisition_capsule",
            op,
            &serde_json::json!({ "task_id": task_id }),
        )?;
        let response = crate::adapter_envelopes::parse_rpc_envelope(op, &raw)?;
        let anchor = response
            .result
            .as_ref()
            .and_then(|r| r.pointer("/result/bundle/revision_anchor"))
            .and_then(|value| SdlcRevisionAnchor::deserialize(value).ok());
        let password = self.current_session_password();
        let extra: Vec<_> = password.as_deref().into_iter().collect();
        let (handoff, _) = crate::adapter_envelopes::translate_handoff_response(
            response,
            None,
            "process-cli-rpc",
            &self.kernel_version(),
            &extra,
        )?;
        let mut capsule =
            InquisitionContextCapsule::unavailable(anchor, "Only task handoff requested");
        if handoff.status != crate::host_contract::InquisitionSurfaceStatus::Unavailable {
            capsule.unavailable_surfaces.retain(|surface| surface != op);
            capsule.freshness = crate::host_contract::SdlcFreshnessStatus::Missing;
        }
        capsule.handoff = handoff;
        capsule.capsule_digest = capsule.compute_digest();
        Ok(capsule)
    }

    fn admit_action(
        &self,
        worktree_root: &Path,
        action: &ProposedAction,
        approved_targets: &[String],
    ) -> ActionAdmissionOutcome {
        evaluate_action_admission(worktree_root, action, approved_targets)
    }

    fn execute_mediated_write(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        rel_path: &str,
        content: &str,
        purpose: &str,
    ) -> Result<MediatedWriteOutcome> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        self.negotiate_capabilities()?;
        // 1. Defense-in-depth confinement before invoking Decapod CLI.
        let canonical_wt = fs::canonicalize(worktree_root)
            .with_context(|| format!("worktree missing: {}", worktree_root.display()))?;
        let confined = confine_path(&canonical_wt, rel_path, true)
            .map_err(|(code, reason)| anyhow!("{code}: {reason}"))?;
        let norm_rel = confined
            .strip_prefix(&canonical_wt)
            .unwrap_or(&confined)
            .to_string_lossy()
            .replace('\\', "/");

        // Write content to a private temporary file so content is NEVER passed via argv.
        let mut tmp = tempfile::NamedTempFile::new()
            .context("failed to create temp file for mediated action write")?;
        tmp.write_all(content.as_bytes())?;
        tmp.flush()?;
        let tmp_path = tmp.path().to_path_buf();

        // Strictly use `base_command` (`DECAPOD_AGENT_ID = &self.agent_id`);
        // never override child identity with an unauthenticated label.
        // Serialize the 3-step mediated write per repository `.decapod/data` SQLite
        // store so concurrent disjoint waves never strand unreconciled claims (#48).
        let store_root = repo_root.join(".decapod").join("data");
        let output = with_mediated_store_lock(&store_root, || {
            self.base_command(&canonical_wt)
                .args([
                    "action",
                    "write",
                    "--task-id",
                    task_id,
                    "--path",
                    &norm_rel,
                    "--from-file",
                    tmp_path.to_str().unwrap_or_default(),
                    "--purpose",
                    purpose,
                    "--format",
                    "json",
                ])
                .output()
        })
        .context("failed to spawn decapod action write")?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&stdout) {
            return Ok(mediated_outcome_from_json(&parsed));
        }

        if !output.status.success() {
            return Err(anyhow!(
                "process decapod action write failed: {}",
                redact_secrets(&stderr)
            ));
        }

        Err(anyhow!(
            "process decapod action write returned unexpected non-JSON output: {}",
            redact_secrets(&stdout)
        ))
    }

    fn record_action_effect(&self, repo_root: &Path, task_id: &str, summary: &str) -> Result<()> {
        let out = self
            .base_command(repo_root)
            .args([
                "todo",
                "comment",
                "--id",
                task_id,
                "--comment",
                &redact_secrets(summary),
            ])
            .output()
            .context("failed to spawn decapod todo comment")?;
        if !out.status.success() {
            return Err(anyhow!(
                "process todo comment failed for {task_id}: {}",
                redact_secrets(&String::from_utf8_lossy(&out.stderr))
            ));
        }
        Ok(())
    }

    fn approve_workbranch_plan(&self, worktree_root: &Path) -> Result<()> {
        let out = self
            .base_command(worktree_root)
            .args(["govern", "plan", "approve"])
            .output()
            .context("failed to spawn decapod govern plan approve")?;
        if !out.status.success() {
            return Err(anyhow!(
                "process plan approval failed: {}",
                redact_secrets(&String::from_utf8_lossy(&out.stderr))
            ));
        }
        Ok(())
    }

    fn checkpoint_and_validate(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        commit_message: &str,
        summary: &str,
        run_project_tests: bool,
    ) -> Result<CheckpointValidationOutcome> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        self.negotiate_capabilities()?;
        let base_branch = workspace::resolve_base_branch(repo_root, None);
        let base_ref = resolve_accepted_base_ref(repo_root, &base_branch);
        let accepted_base_sha = git_rev_parse_ref(repo_root, &base_ref).ok();
        let (candidate_sha, checkpoint_id) =
            self.stage_checkpoint_and_commit_process(worktree_root, commit_message, summary)?;
        let candidate_tree_sha = git_rev_parse_tree(worktree_root).ok();

        let mut failures = Vec::new();
        let mut pass_count = 0u32;
        let mut fail_count = 0u32;
        let mut human_auth_required = false;
        let mut reported_scope: Option<String> = None;
        let mut reported_pub_ready: Option<bool> = None;
        let mut cli_succeeded = false;
        let mut validated_report: Option<decapod_validate::ValidationReport> = None;

        let out = self
            .base_command(worktree_root)
            .args(["validate", "--format", "json"])
            .output();
        match out {
            Ok(output) => {
                cli_succeeded = output.status.success();
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&stdout) {
                    let report = parsed.get("report").unwrap_or(&parsed);
                    let envelope_ok = parsed
                        .get("status")
                        .and_then(|v| v.as_str())
                        .is_none_or(|s| s == "ok");
                    pass_count = report
                        .get("pass_count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    human_auth_required = report
                        .get("human_authorization_required")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    reported_scope = parsed
                        .get("scope")
                        .or_else(|| parsed.pointer("/readiness/scope"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    reported_pub_ready = parsed
                        .get("publication_ready")
                        .or_else(|| parsed.pointer("/readiness/publication_ready"))
                        .and_then(|v| v.as_bool());
                    if let Some(arr) = report.get("failures").and_then(|v| v.as_array()) {
                        for item in arr {
                            let msg = item.as_str().unwrap_or("validation failure");
                            fail_count = fail_count.saturating_add(1);
                            failures.push(redact_secrets(msg));
                        }
                    }
                    if cli_succeeded
                        && envelope_ok
                        && fail_count == 0
                        && !human_auth_required
                        && let Ok(deserialized) = serde_json::from_value::<
                            decapod_validate::ValidationReport,
                        >(report.clone())
                        && deserialized.fail_count == 0
                        && !deserialized.human_authorization_required
                    {
                        validated_report = Some(deserialized);
                    }
                    if !cli_succeeded && fail_count == 0 {
                        fail_count = fail_count.saturating_add(1);
                        let msg = parsed
                            .get("error")
                            .or_else(|| parsed.get("message"))
                            .or_else(|| report.get("error"))
                            .and_then(|v| v.as_str())
                            .map(redact_secrets)
                            .unwrap_or_else(|| {
                                if stderr.trim().is_empty() {
                                    format!(
                                        "decapod validate exited with {:?}",
                                        output.status.code()
                                    )
                                } else {
                                    redact_secrets(stderr.trim())
                                }
                            });
                        failures.push(msg);
                    }
                } else if !cli_succeeded {
                    fail_count = fail_count.saturating_add(1);
                    let detail = if !stderr.trim().is_empty() {
                        redact_secrets(stderr.trim())
                    } else if !stdout.trim().is_empty() {
                        redact_secrets(stdout.trim())
                    } else {
                        format!("decapod validate exited with {:?}", output.status.code())
                    };
                    failures.push(detail);
                }
            }
            Err(err) => {
                fail_count = fail_count.saturating_add(1);
                failures.push(format!("failed to invoke decapod validate: {err}"));
            }
        }

        let mut checks = Vec::new();
        if run_project_tests {
            for cmd_str in discover_proof_commands(worktree_root) {
                let check = run_proof_command(worktree_root, &cmd_str);
                if check.passed {
                    pass_count = pass_count.saturating_add(1);
                } else {
                    fail_count = fail_count.saturating_add(1);
                    failures.push(format!(
                        "proof command `{}` failed (exit {:?}): {}",
                        check.command, check.exit_code, check.output_excerpt
                    ));
                }
                checks.push(check);
            }
        }

        // Independently read back canonical ValidationReceipt from `.decapod/governance.json`.
        // In Decapod v0.180.4+, full CLI `decapod validate` deliberately avoids mutating the
        // frozen candidate worktree's `.decapod/governance.json` (`record_receipt = false`),
        // returning the signed `ValidationReport` in JSON instead. When CLI validation passed
        // with zero failures and returned a valid `ValidationReport`, build and persist the
        // canonical `ValidationReceipt` identically to `NativeDecapodAdapter` so restart
        // readback and reconciliation verify exact-candidate proof across both transports.
        let canonical_receipt = if cli_succeeded && fail_count == 0 && !human_auth_required {
            match read_canonical_validation_receipt(worktree_root) {
                Ok(Some(receipt)) if receipt.git_revision == candidate_sha => Some(receipt),
                Ok(Some(receipt)) => {
                    if let Some(ref report) = validated_report {
                        let fp = project_specs::repo_signal_fingerprint(worktree_root)
                            .unwrap_or_else(|_| "unavailable".to_string());
                        let traj = trajectory::load_trajectory_cookie(worktree_root)
                            .ok()
                            .flatten();
                        match decapod_validate::build_validation_receipt(
                            report,
                            candidate_sha.clone(),
                            fp,
                            traj.as_ref(),
                        ) {
                            Ok(fresh_receipt) => {
                                if let Err(err) = fresh_receipt.validate_integrity() {
                                    fail_count = fail_count.saturating_add(1);
                                    failures.push(format!(
                                        "canonical validation receipt invalid: {err}"
                                    ));
                                    None
                                } else if let Ok(val) = serde_json::to_value(&fresh_receipt)
                                    && let Err(err) = governance_document::write_section(
                                        worktree_root,
                                        "validation",
                                        &val,
                                    )
                                {
                                    fail_count = fail_count.saturating_add(1);
                                    failures.push(format!(
                                        "failed to persist canonical validation receipt: {err}"
                                    ));
                                    None
                                } else {
                                    Some(fresh_receipt)
                                }
                            }
                            Err(err) => {
                                fail_count = fail_count.saturating_add(1);
                                failures.push(format!(
                                    "canonical validation receipt git_revision {} does not match candidate {} (and rebuild failed: {err})",
                                    receipt.git_revision, candidate_sha
                                ));
                                None
                            }
                        }
                    } else {
                        fail_count = fail_count.saturating_add(1);
                        failures.push(format!(
                            "canonical validation receipt git_revision {} does not match candidate {}",
                            receipt.git_revision, candidate_sha
                        ));
                        None
                    }
                }
                Ok(None) => {
                    if let Some(ref report) = validated_report {
                        let fp = project_specs::repo_signal_fingerprint(worktree_root)
                            .unwrap_or_else(|_| "unavailable".to_string());
                        let traj = trajectory::load_trajectory_cookie(worktree_root)
                            .ok()
                            .flatten();
                        match decapod_validate::build_validation_receipt(
                            report,
                            candidate_sha.clone(),
                            fp,
                            traj.as_ref(),
                        ) {
                            Ok(receipt) => {
                                if let Err(err) = receipt.validate_integrity() {
                                    fail_count = fail_count.saturating_add(1);
                                    failures.push(format!(
                                        "canonical validation receipt invalid: {err}"
                                    ));
                                    None
                                } else if let Ok(val) = serde_json::to_value(&receipt)
                                    && let Err(err) = governance_document::write_section(
                                        worktree_root,
                                        "validation",
                                        &val,
                                    )
                                {
                                    fail_count = fail_count.saturating_add(1);
                                    failures.push(format!(
                                        "failed to persist canonical validation receipt: {err}"
                                    ));
                                    None
                                } else {
                                    Some(receipt)
                                }
                            }
                            Err(err) => {
                                fail_count = fail_count.saturating_add(1);
                                failures.push(format!(
                                    "failed to construct canonical Decapod validation receipt: {err}"
                                ));
                                None
                            }
                        }
                    } else {
                        fail_count = fail_count.saturating_add(1);
                        failures.push(
                            "decapod validate exited 0 but did not return a verifiable ValidationReport or canonical validation receipt"
                                .to_string(),
                        );
                        None
                    }
                }
                Err(err) => {
                    fail_count = fail_count.saturating_add(1);
                    failures.push(format!(
                        "canonical validation receipt failed integrity verification: {err}"
                    ));
                    None
                }
            }
        } else {
            None
        };

        let outcome = finalize_validation_outcome(
            repo_root,
            &candidate_sha,
            candidate_tree_sha,
            accepted_base_sha,
            checkpoint_id,
            canonical_receipt,
            pass_count,
            fail_count,
            failures,
            checks,
            human_auth_required,
            reported_scope,
            reported_pub_ready,
        );

        self.record_action_effect(
            repo_root,
            task_id,
            &format!(
                "[pincher:{}] candidate={} authority_status={} proof_applicability={} receipt={} agent={}",
                self.transport().as_str(),
                &candidate_sha[..12.min(candidate_sha.len())],
                outcome.validation.authority_status.as_str(),
                outcome.proof.proof_applicability.as_str(),
                outcome
                    .validation
                    .kernel_receipt_sha256
                    .as_deref()
                    .unwrap_or("none"),
                agent_id,
            ),
        )?;

        Ok(outcome)
    }

    fn reconcile_run_authority(
        &self,
        repo_root: &Path,
        worktree_root: Option<&Path>,
        task_id: Option<&str>,
        validation: Option<&ValidationRecord>,
        proof: Option<&ProofRecord>,
    ) -> AuthorityReconciliation {
        reconcile_canonical_authority(
            repo_root,
            worktree_root,
            task_id,
            &self.agent_id,
            validation,
            proof,
        )
    }

    fn recover_ordinary_blocker(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        blocker_code: &str,
    ) -> Result<RecoveryOutcome> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        reject_operator_impersonation(agent_id)?;
        let code = blocker_code.trim().to_ascii_uppercase();
        if is_external_permission_blocker(&code) {
            return Ok(RecoveryOutcome {
                recovered: false,
                blocker_code: code,
                action_taken: "none".to_string(),
                detail: "external permission or authority denial cannot be self-recovered, retried, or fabricated into approval"
                    .to_string(),
            });
        }
        if is_irreducible_human_blocker(&code) {
            return Ok(RecoveryOutcome {
                recovered: false,
                blocker_code: code,
                action_taken: "none".to_string(),
                detail: "irreducible authority or contract-weakening gate cannot be self-recovered by runtime"
                    .to_string(),
            });
        }

        // Strict process-mode parity: every recovery operation executes through
        // the configured external `decapod` binary with ZERO native fallback!
        match code.as_str() {
            "SOURCE_CONTRACT_CHANGED"
            | "STALE_COMMAND_CONTRACT"
            | "REVIEWED_SOURCES_DIGEST_STALE" => {
                let base_branch = workspace::resolve_base_branch(repo_root, None);
                let base_ref = resolve_accepted_base_ref(repo_root, &base_branch);
                let review_aid = self
                    .call_rpc_typed(worktree_root, "agent.init", &AgentInitParams {})
                    .ok();
                reconcile_monotonic_contract_digests(
                    repo_root,
                    worktree_root,
                    &base_ref,
                    &code,
                    review_aid.as_ref(),
                )
            }
            "OUT_OF_SYNC_SPECS" | "SPECS_OUT_OF_SYNC" | "STALE_SPECS_FINGERPRINT" => {
                self.call_rpc_typed(
                    worktree_root,
                    "specs.refresh",
                    &decapod_kernel::core::rpc::SpecsRefreshParams {},
                )
                .map_err(|e| {
                    anyhow!(
                        "process specs.refresh failed during recovery: {}",
                        redact_secrets(&e.to_string())
                    )
                })?;
                Ok(RecoveryOutcome {
                    recovered: true,
                    blocker_code: code,
                    action_taken: "specs.refresh".to_string(),
                    detail: "Refreshed Decapod living-specs manifest via process RPC".to_string(),
                })
            }
            "SESSION_REQUIRED" | "SESSION_MISSING" | "SESSION_EXPIRED" => {
                self.negotiate_capabilities()?;
                // Anchor session recovery to the canonical repository root so both
                // `repo_root` and linked worktree invocations resolve the same
                // machine-scoped session record (`read_agent_session_with_governance_fallback`).
                let out = self
                    .base_command(repo_root)
                    .args(["session", "acquire"])
                    .stdin(Stdio::null())
                    .output()
                    .context("failed to spawn external decapod session acquire")?;
                let stdout = String::from_utf8_lossy(&out.stdout).to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).to_string();
                if !out.status.success() {
                    return Err(anyhow!(
                        "process session acquire failed: {}",
                        redact_secrets(if !stderr.trim().is_empty() {
                            stderr.trim()
                        } else {
                            stdout.trim()
                        })
                    ));
                }
                if let Some(pw) = parse_session_acquire_password(&stdout)
                    && let Ok(mut guard) = self.dynamic_session_password.lock()
                {
                    *guard = Some(pw);
                }
                Ok(RecoveryOutcome {
                    recovered: true,
                    blocker_code: code,
                    action_taken: "session.acquire".to_string(),
                    detail: format!(
                        "Acquired basic-trust Decapod session for `{agent_id}` via process CLI"
                    ),
                })
            }
            "EXECUTION_CUSTODY_STALE"
            | "VALIDATION_HISTORY_TASK_STALE"
            | "LEASE_EXPIRED"
            | "TASK_LEASE_EXPIRED" => {
                self.negotiate_capabilities()?;
                let out = self
                    .base_command(repo_root)
                    .args([
                        "todo",
                        "renew",
                        "--heartbeat",
                        "--id",
                        task_id,
                        "--lease-seconds",
                        "3600",
                    ])
                    .stdin(Stdio::null())
                    .output()
                    .context("failed to spawn external decapod todo renew")?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    return Err(anyhow!(
                        "process todo renew failed for {task_id}: {}",
                        redact_secrets(if !stderr.trim().is_empty() {
                            stderr.trim()
                        } else {
                            stdout.trim()
                        })
                    ));
                }
                Ok(RecoveryOutcome {
                    recovered: true,
                    blocker_code: code,
                    action_taken: "todo.renew_lease".to_string(),
                    detail: format!(
                        "Renewed exclusive Decapod task lease on `{task_id}` for `{agent_id}` via process CLI"
                    ),
                })
            }
            "WORKTREE_DETACHED" | "WORKSPACE_CUSTODY_REATTACH" => {
                self.call_rpc_typed(worktree_root, "workspace.status", &WorkspaceStatusParams {})
                    .map_err(|e| {
                        anyhow!(
                            "process workspace.status failed during custody re-attachment: {}",
                            redact_secrets(&e.to_string())
                        )
                    })?;
                let out = self
                    .base_command(repo_root)
                    .args([
                        "todo",
                        "renew",
                        "--heartbeat",
                        "--id",
                        task_id,
                        "--lease-seconds",
                        "3600",
                    ])
                    .stdin(Stdio::null())
                    .output()
                    .context("failed to spawn external decapod todo renew")?;
                if !out.status.success() {
                    return Err(anyhow!(
                        "process todo renew failed during custody re-attachment: {}",
                        redact_secrets(&String::from_utf8_lossy(&out.stderr))
                    ));
                }
                Ok(RecoveryOutcome {
                    recovered: true,
                    blocker_code: code,
                    action_taken: "workspace.reattach".to_string(),
                    detail: format!(
                        "Re-verified worktree status and renewed task custody `{task_id}` via process CLI"
                    ),
                })
            }
            _ => Ok(RecoveryOutcome {
                recovered: false,
                blocker_code: code,
                action_taken: "none".to_string(),
                detail: "blocker is not an ordinary agent-recoverable Decapod maintenance step"
                    .to_string(),
            }),
        }
    }

    fn consume_decision_and_execute(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        decision: &PendingDecision,
        receipt: &DecisionReceipt,
        run_project_tests: bool,
    ) -> Result<DecisionExecutionOutcome> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        reject_operator_impersonation(agent_id)?;
        let action = receipt.action.trim().to_ascii_lowercase();
        if !matches!(action.as_str(), "approve" | "approved" | "grant") {
            return Ok(DecisionExecutionOutcome {
                executed: false,
                action_taken: "none".to_string(),
                validation: None,
                detail: format!(
                    "decision `{}` action `{}` is non-approval; no Decapod mutation executed",
                    decision.decision_id, action
                ),
            });
        }

        let is_contract_gate = decision.category == "repository_contract_transition"
            || decision.scope.as_deref() == Some("repo.pr-readiness.v1");
        let is_plan_gate = decision.category == "plan_approval"
            || decision.scope.as_deref() == Some("workbranch.plan.approve");

        if is_contract_gate {
            let consume_out =
                self.consume_policy_transition_receipt(worktree_root, decision, receipt)?;
            let outcome = self.checkpoint_and_validate(
                repo_root,
                worktree_root,
                agent_id,
                task_id,
                &format!("Apply authorized decision {}", decision.decision_id),
                &format!(
                    "Consumed policy transition receipt {} ({}, carrier={:?})",
                    decision.decision_id, receipt.receipt_id, consume_out.carrier
                ),
                run_project_tests,
            )?;
            return Ok(DecisionExecutionOutcome {
                executed: true,
                action_taken: "policy.consume_and_validate".to_string(),
                validation: Some(outcome),
                detail: format!(
                    "Consumed independently authenticated policy receipt ({:?}, scope `{}`) via `decapod govern policy consume` and read back canonical Decapod validation receipt via process CLI",
                    consume_out.carrier, consume_out.scope
                ),
            });
        }

        self.approve_workbranch_plan(worktree_root)?;

        if is_plan_gate {
            let outcome = self.checkpoint_and_validate(
                repo_root,
                worktree_root,
                agent_id,
                task_id,
                &format!("Apply authorized decision {}", decision.decision_id),
                &format!(
                    "Consumed decision {} ({})",
                    decision.decision_id, receipt.receipt_id
                ),
                run_project_tests,
            )?;
            return Ok(DecisionExecutionOutcome {
                executed: true,
                action_taken: "plan.approve_and_validate".to_string(),
                validation: Some(outcome),
                detail: format!(
                    "Consumed authorized decision `{}` and read back canonical Decapod validation receipt via process CLI",
                    decision.decision_id
                ),
            });
        }

        Ok(DecisionExecutionOutcome {
            executed: true,
            action_taken: "govern.plan.approve".to_string(),
            validation: None,
            detail: format!(
                "Consumed decision `{}` and advanced workbranch governance plan via process CLI",
                decision.decision_id
            ),
        })
    }

    fn verify_cloud_decision(
        &self,
        decision: &PendingDecision,
        evidence: Option<&CloudDecisionEvidence>,
    ) -> CloudVerificationOutcome {
        verify_cloud_decision_strict(self.cloud_verifier.as_ref(), decision, evidence)
    }

    fn requires_claim_generation(&self, repo_root: &Path) -> bool {
        state_runtime::effective_state_backend_for_project(repo_root) == StateBackendKind::Sidecar
    }

    fn current_task_lease_generation(&self, repo_root: &Path, task_id: &str) -> Option<u64> {
        if self.requires_claim_generation(repo_root) {
            let output = self
                .base_command(repo_root)
                .args(["todo", "claim-status", "--id", task_id, "--format", "json"])
                .stdin(Stdio::null())
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let value = serde_json::from_slice(&output.stdout).ok()?;
            return sidecar_claim_generation(
                &value,
                task_id,
                &self.agent_id,
                Utc::now().timestamp(),
            );
        }
        // Other backends retain their existing projection and authority.
        let out = self
            .base_command(repo_root)
            .args(["todo", "get", "--id", task_id, "--format", "json"])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        let task_obj = val.get("item").or_else(|| val.get("task")).unwrap_or(&val);
        task_obj.get("lease_generation").and_then(|v| v.as_u64())
    }

    fn read_task_scope(&self, repo_root: &Path, task_id: &str) -> Result<Option<String>> {
        let out = self
            .base_command(repo_root)
            .args(["todo", "get", "--id", task_id, "--format", "json"])
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("failed to run `decapod todo get --id {task_id}`"))?;
        if !out.status.success() {
            return Err(anyhow!(
                "process todo.get failed for `{task_id}`: {}",
                redact_secrets(&String::from_utf8_lossy(&out.stderr))
            ));
        }
        let val: serde_json::Value = serde_json::from_slice(&out.stdout)
            .with_context(|| format!("failed to parse `decapod todo get` JSON for `{task_id}`"))?;
        let task_obj = val.get("item").or_else(|| val.get("task")).unwrap_or(&val);
        Ok(task_obj
            .get("scope")
            .and_then(|v| v.as_str())
            .map(str::to_string))
    }

    fn record_spec_review(
        &self,
        _repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        path: &str,
        disposition: &str,
        reason: &str,
    ) -> Result<()> {
        validate_actor_principal(&self.agent_id, agent_id)?;
        reject_operator_impersonation(agent_id)?;
        let out = self
            .base_command(worktree_root)
            .args([
                "govern",
                "plan",
                "review-spec",
                "--path",
                path.trim(),
                "--disposition",
                disposition.trim(),
                "--reason",
                reason,
            ])
            .stdin(Stdio::null())
            .output()
            .context("failed to execute `decapod govern plan review-spec`")?;
        if !out.status.success() {
            let detail = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            let msg = if !detail.trim().is_empty() {
                detail.trim()
            } else {
                stdout.trim()
            };
            return Err(anyhow!("{}", redact_secrets(msg)));
        }
        Ok(())
    }
}

/// Build canonical `decapod govern policy consume` arguments from a
/// [`PendingDecision`] and [`DecisionReceipt`], failing closed whenever no
/// independently authenticated receipt carrier or verified Cloud proof is
/// present (#2294).
pub fn build_policy_consume_args(
    decision: &PendingDecision,
    receipt: &DecisionReceipt,
) -> Result<(PolicyConsumeCarrier, String, Vec<String>)> {
    let scope = decision
        .scope
        .as_deref()
        .or(receipt.scope.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("repo.pr-readiness.v1")
        .to_string();

    let receipt_envelope = receipt
        .policy_receipt_envelope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(env) = receipt_envelope {
        let lower = env.to_ascii_lowercase();
        if lower.contains("webauthn")
            || lower.contains("\"schema_version\":2")
            || lower.contains("\"schema_version\": 2")
            || lower.contains("\"version\":2")
            || lower.contains("\"version\": 2")
        {
            return Err(anyhow!(
                "WEBAUTHN_CEREMONY_UNSUPPORTED: WebAuthn/passkey v2 receipts were removed in Decapod v0.185.0; ordinary repository-contract transitions are session-native and machine-adjudicated without passkey ceremonies"
            ));
        }
    }
    let external_decision_id = receipt
        .external_decision_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let authority_basis = receipt
        .authority_basis
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    let is_cloud_channel = decision.consent_channel.as_deref() == Some("cloud_portal");
    let is_cloud_verified = authority_basis.eq_ignore_ascii_case("cloud_verified_decision");
    let is_cloud_lookup = authority_basis.eq_ignore_ascii_case("cloud_lookup");

    let mut args = vec![
        "govern".to_string(),
        "policy".to_string(),
        "consume".to_string(),
        "--scope".to_string(),
        scope.clone(),
    ];

    if let Some(tid) = decision
        .cloud_request_id
        .as_deref()
        .map(str::trim)
        .filter(|s| s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()))
    {
        args.push("--transition-id".to_string());
        args.push(tid.to_string());
    }

    let carrier = if is_cloud_channel {
        if is_cloud_verified {
            if let Some(ext_id) = external_decision_id {
                args.push("--cloud-decision-id".to_string());
                args.push(ext_id.to_string());
                PolicyConsumeCarrier::CloudDecisionId
            } else if let Some(envelope) = receipt_envelope {
                args.push("--receipt".to_string());
                args.push(envelope.to_string());
                PolicyConsumeCarrier::SignedReceipt
            } else {
                args.push("--cloud-lookup".to_string());
                PolicyConsumeCarrier::CloudLookup
            }
        } else if is_cloud_lookup {
            args.push("--cloud-lookup".to_string());
            PolicyConsumeCarrier::CloudLookup
        } else if let Some(envelope) = receipt_envelope {
            args.push("--receipt".to_string());
            args.push(envelope.to_string());
            PolicyConsumeCarrier::SignedReceipt
        } else {
            return Err(anyhow!(
                "CLOUD_AUTHORITY_UNVERIFIED: cloud_portal repository contract transition `{}` requires verified Cloud decision evidence (`external_decision_id` or signed receipt); bare approval cannot invoke `decapod govern policy consume`",
                decision.decision_id
            ));
        }
    } else if let Some(envelope) = receipt_envelope {
        args.push("--receipt".to_string());
        args.push(envelope.to_string());
        PolicyConsumeCarrier::SignedReceipt
    } else if is_cloud_verified {
        if let Some(ext_id) = external_decision_id {
            args.push("--cloud-decision-id".to_string());
            args.push(ext_id.to_string());
            PolicyConsumeCarrier::CloudDecisionId
        } else {
            args.push("--cloud-lookup".to_string());
            PolicyConsumeCarrier::CloudLookup
        }
    } else if is_cloud_lookup {
        args.push("--cloud-lookup".to_string());
        PolicyConsumeCarrier::CloudLookup
    } else {
        return Err(anyhow!(
            "LOCAL_AUTHORITY_RECEIPT_REQUIRED: repository contract transition `{}` cannot be authorized by a bare approval; ordinary non-weakening transitions are machine-adjudicated by Decapod v0.185.0 without human ceremonies, while explicit maintainer policy transitions require an independently signed Ed25519 receipt or verified Cloud decision",
            decision.decision_id
        ));
    };

    args.push("--format".to_string());
    args.push("json".to_string());
    Ok((carrier, scope, args))
}

fn execute_policy_consume_cli(
    binary: &Path,
    worktree_root: &Path,
    agent_id: &str,
    session_password: Option<&str>,
    decision: &PendingDecision,
    receipt: &DecisionReceipt,
) -> Result<PolicyConsumeOutcome> {
    reject_operator_impersonation(agent_id)?;
    let (carrier, scope, args) = build_policy_consume_args(decision, receipt)?;
    let mut cmd = Command::new(binary);
    cmd.current_dir(worktree_root)
        .env("DECAPOD_AGENT_ID", agent_id)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(pw) = session_password.map(str::trim).filter(|s| !s.is_empty()) {
        // Passed strictly via env, NEVER argv.
        cmd.env("DECAPOD_SESSION_PASSWORD", pw);
    } else {
        cmd.env_remove("DECAPOD_SESSION_PASSWORD")
            .env_remove("DECAPOD_SESSION_TOKEN");
    }
    if should_isolate_ambient_ci(worktree_root) {
        cmd.env_remove("GITHUB_ACTIONS")
            .env_remove("BUILDKITE")
            .env_remove("GITHUB_BASE_REF")
            .env_remove("BUILDKITE_PULL_REQUEST_BASE_BRANCH");
    }
    let out = cmd.output().with_context(|| {
        format!(
            "POLICY_CONSUME_UNAVAILABLE: failed to spawn `{}` govern policy consume",
            binary.display()
        )
    })?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let extra_secrets: Vec<&str> = session_password.into_iter().collect();
    if !out.status.success() {
        let raw_msg = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        return Err(anyhow!(
            "POLICY_CONSUME_REJECTED: decapod govern policy consume exited {:?}: {}",
            out.status.code(),
            redact_secrets_with_extra(raw_msg, &extra_secrets)
        ));
    }
    Ok(PolicyConsumeOutcome {
        carrier,
        scope,
        detail: redact_secrets_with_extra(stdout.trim(), &extra_secrets),
    })
}

/// Reject any attempt by the execution host to impersonate the privileged
/// `operator` authority principal (#19).
pub fn reject_operator_impersonation(agent_id: &str) -> Result<()> {
    if agent_id.trim().eq_ignore_ascii_case("operator") {
        return Err(anyhow!(
            "OPERATOR_IMPERSONATION_DENIED: Pincher execution host must never impersonate `operator` authority"
        ));
    }
    Ok(())
}

/// Return `true` when `blocker_code` (or diagnostic string) represents a genuine
/// external permission, credential, entitlement, Cloud, or controller authority
/// denial that MUST remain `ExternalBlocked` and NEVER be retried as an ordinary
/// failure or fabricated into approval (#28).
pub fn is_external_permission_blocker(blocker_code: &str) -> bool {
    let upper = blocker_code.trim().to_ascii_uppercase();
    const EXTERNAL_MARKERS: &[&str] = &[
        "AUTHORIZATION_DENIED",
        "UNAUTHORIZED",
        "PERMISSION_DENIED",
        "ACCESS_DENIED",
        "REPO_ACCESS_DENIED",
        "REPOSITORY_ACCESS_DENIED",
        "REPOSITORY_DENIED",
        "REPOSITORY_NOT_APPROVED",
        "SCOPE_DENIED",
        "GRANT_REVOKED",
        "GRANT_EXPIRED",
        "DEVICE_REVOKED",
        "EXPIRED_CREDENTIAL",
        "REFRESH_REUSE_DETECTED",
        "ADMIN_REQUIRED",
        "OWNER_REQUIRED",
        "ADMIN_APPROVAL_REQUIRED",
        "MFA_REQUIRED",
        "MFA_STEP_UP_REQUIRED",
        "ENTITLEMENT_DENIED",
        "PAYMENT_REQUIRED",
        "PAID_SEAT_REQUIRED",
        "SIGNUP_REQUIRED",
        "CLOUD_APPROVAL_REQUIRED",
        "CLOUD_AUTHORITY_UNVERIFIED",
        "CONTROLLER_CONTRACT_UNSUPPORTED",
        "PROVIDER_QUARANTINED",
        "QUARANTINED_PROVIDER_LINK",
        "READ_ONLY_SESSION_DENIED",
        "EXTERNAL_PERMISSION_DENIED",
        "FORBIDDEN_REMOTE_WRITE",
        "GH_AUTH_REQUIRED",
        "REMOTE_ACCESS_DENIED",
    ];
    EXTERNAL_MARKERS.iter().any(|m| upper.contains(m))
}

/// Return `true` when `blocker_code` represents an irreducible authority or
/// contract-weakening gate that Pincher MUST NEVER self-recover or self-approve (#19, #28).
pub fn is_irreducible_human_blocker(blocker_code: &str) -> bool {
    let upper = blocker_code.trim().to_ascii_uppercase();
    if is_external_permission_blocker(&upper) {
        return true;
    }
    matches!(
        upper.as_str(),
        "ACCEPTED_REPOSITORY_CONTRACT_CHANGED"
            | "NEEDS_PLAN_APPROVAL"
            | "HUMAN_AUTHORIZATION_REQUIRED"
            | "SECURITY_UNWITNESSED_MUTATION"
            | "POLICY_TRANSITION_REQUIRED"
            | "REQUIRED_PROFILE_DOWNGRADE"
            | "POLICY_SELF_AUTHORIZATION_REJECTED"
    )
}

fn parse_session_acquire_password(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Password:") {
            let pw = rest.trim();
            if !pw.is_empty() {
                return Some(pw.to_string());
            }
        }
    }
    None
}

/// Fail-closed Cloud decision verifier shared by native and process adapters (#19).
/// Bare client `"approve"` requests without an independently verified Cloud
/// decision receipt are ALWAYS rejected.
pub fn verify_cloud_decision_strict(
    verifier: Option<&CloudDecisionVerifier>,
    decision: &PendingDecision,
    evidence: Option<&CloudDecisionEvidence>,
) -> CloudVerificationOutcome {
    let Some(verify_fn) = verifier else {
        return CloudVerificationOutcome {
            verified: false,
            status: "unavailable".to_string(),
            reason: "CLOUD_AUTHORITY_UNVERIFIED: no independent Cloud decision verifier is configured; bare client approval cannot authorize a Cloud gate".to_string(),
            authority_basis: None,
            external_decision_id: evidence.and_then(|e| e.external_decision_id.clone()),
            authority_generation: None,
            expires_at: None,
        };
    };

    let mut out = verify_fn(decision, evidence);
    if !out.verified || !out.status.eq_ignore_ascii_case("authorized") {
        out.verified = false;
        if out.reason.trim().is_empty() {
            out.reason = format!(
                "CLOUD_AUTHORITY_UNVERIFIED: Cloud decision status is `{}`",
                out.status
            );
        }
        return out;
    }

    if out
        .external_decision_id
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        return CloudVerificationOutcome {
            verified: false,
            status: "denied".to_string(),
            reason: "CLOUD_AUTHORITY_UNVERIFIED: verified Cloud decision is missing external_decision_id".to_string(),
            authority_basis: None,
            external_decision_id: None,
            authority_generation: out.authority_generation,
            expires_at: out.expires_at,
        };
    }

    let now = Utc::now();
    if let Some(exp) = out
        .expires_at
        .or_else(|| evidence.and_then(|e| e.expires_at))
        && exp <= now
    {
        return CloudVerificationOutcome {
            verified: false,
            status: "expired".to_string(),
            reason: "CLOUD_AUTHORITY_UNVERIFIED: Cloud decision receipt has expired".to_string(),
            authority_basis: None,
            external_decision_id: out.external_decision_id,
            authority_generation: out.authority_generation,
            expires_at: Some(exp),
        };
    }

    if let Some(ev) = evidence {
        if ev.current_generation_matches == Some(false) {
            return CloudVerificationOutcome {
                verified: false,
                status: "stale".to_string(),
                reason: "CLOUD_AUTHORITY_UNVERIFIED: Cloud decision authority generation no longer matches current repository state".to_string(),
                authority_basis: None,
                external_decision_id: out.external_decision_id,
                authority_generation: out.authority_generation.or(ev.authority_generation),
                expires_at: out.expires_at.or(ev.expires_at),
            };
        }
        if let (Some(want_sha), Some(got_sha)) = (
            decision.candidate_sha.as_deref(),
            ev.candidate_sha.as_deref(),
        ) && want_sha != got_sha
        {
            return CloudVerificationOutcome {
                verified: false,
                status: "mismatch".to_string(),
                reason: format!(
                    "CLOUD_AUTHORITY_UNVERIFIED: Cloud decision candidate_sha `{got_sha}` does not match pending decision `{want_sha}`"
                ),
                authority_basis: None,
                external_decision_id: out.external_decision_id,
                authority_generation: out.authority_generation.or(ev.authority_generation),
                expires_at: out.expires_at.or(ev.expires_at),
            };
        }
        if let (Some(want_base), Some(got_base)) =
            (decision.base_sha.as_deref(), ev.base_sha.as_deref())
            && want_base != got_base
        {
            return CloudVerificationOutcome {
                verified: false,
                status: "mismatch".to_string(),
                reason: format!(
                    "CLOUD_AUTHORITY_UNVERIFIED: Cloud decision base_sha `{got_base}` does not match pending decision `{want_base}`"
                ),
                authority_basis: None,
                external_decision_id: out.external_decision_id,
                authority_generation: out.authority_generation.or(ev.authority_generation),
                expires_at: out.expires_at.or(ev.expires_at),
            };
        }
        if let (Some(want_scope), Some(got_scope)) =
            (decision.scope.as_deref(), ev.scope.as_deref())
            && want_scope != got_scope
        {
            return CloudVerificationOutcome {
                verified: false,
                status: "mismatch".to_string(),
                reason: format!(
                    "CLOUD_AUTHORITY_UNVERIFIED: Cloud decision scope `{got_scope}` does not match pending decision `{want_scope}`"
                ),
                authority_basis: None,
                external_decision_id: out.external_decision_id,
                authority_generation: out.authority_generation.or(ev.authority_generation),
                expires_at: out.expires_at.or(ev.expires_at),
            };
        }
        if let (Some(want_gen), Some(got_gen)) = (
            decision.authority_generation,
            out.authority_generation.or(ev.authority_generation),
        ) && want_gen != got_gen
        {
            return CloudVerificationOutcome {
                verified: false,
                status: "stale".to_string(),
                reason: format!(
                    "CLOUD_AUTHORITY_UNVERIFIED: Cloud decision authority_generation `{got_gen}` does not match expected `{want_gen}`"
                ),
                authority_basis: None,
                external_decision_id: out.external_decision_id,
                authority_generation: Some(got_gen),
                expires_at: out.expires_at.or(ev.expires_at),
            };
        }
    }

    if out.authority_basis.is_none() {
        out.authority_basis = Some("cloud_verified_decision".to_string());
    }
    out
}

/// Construct a boxed [`GovernanceKernel`] for the requested transport.
pub fn build_governance_kernel(
    transport: GovernanceTransport,
    agent_id: impl Into<String>,
) -> Arc<dyn GovernanceKernel> {
    match transport {
        GovernanceTransport::NativeLibrary => Arc::new(NativeDecapodAdapter::new(agent_id)),
        GovernanceTransport::ProcessCliRpc => Arc::new(ProcessDecapodAdapter::new(agent_id)),
    }
}

// ---------------------------------------------------------------------------
// Canonical Receipt Readback, Classification, and Reconciliation
// ---------------------------------------------------------------------------

/// Independently read and cryptographically verify the canonical Decapod
/// `ValidationReceipt` stored in `.decapod/governance.json` (`sections.validation`).
pub fn read_canonical_validation_receipt(
    worktree_root: &Path,
) -> Result<Option<ValidationReceipt>> {
    let Some(val) = governance_document::read_section(worktree_root, "validation")
        .map_err(|e| anyhow!("failed to read governance validation section: {e}"))?
    else {
        return Ok(None);
    };
    let receipt: ValidationReceipt = serde_json::from_value(val)
        .context("corrupt or malformed ValidationReceipt in .decapod/governance.json")?;
    receipt
        .validate_integrity()
        .map_err(|e| anyhow!("ValidationReceipt integrity check failed: {e}"))?;
    Ok(Some(receipt))
}

/// Classify a Decapod validation outcome into the 6 strictly distinct
/// session-native autonomous outcome states (`pending`,
/// `autonomous_remediation`, `denied`, `external_blocked`, `uncertain`,
/// `completed`) (#28).
///
/// Authority invariants:
/// - `Completed` requires a verified canonical receipt, zero failures, and no
///   active human authorization requirement.
/// - `ExternalBlocked` (genuine external permission, credential, Cloud, or
///   controller denial) is NEVER collapsed into `AutonomousRemediation`,
///   `Pending`, or fabricated approval.
/// - `Uncertain` (competing session, stale/replayed result, base movement, or
///   post-send ambiguity) is NEVER promoted to `Completed`.
/// - `Denied` (kernel invariant, contract weakening, weaker-verifier attempt,
///   custody/impostor/forged rejection) is NEVER bypassed or self-waived.
pub fn classify_autonomous_outcome(
    failures: &[String],
    has_verified_canonical_receipt: bool,
    human_auth_required: bool,
) -> AutonomousOutcomeState {
    if has_verified_canonical_receipt && failures.is_empty() && !human_auth_required {
        return AutonomousOutcomeState::Completed;
    }

    let combined = failures.join("\n");
    let upper = combined.to_ascii_uppercase();

    // 1. Genuine external permission/authority/credential/cloud/controller denials
    //    MUST stay ExternalBlocked (never ordinary retry or fabricated approval).
    if is_external_permission_blocker(&upper) {
        return AutonomousOutcomeState::ExternalBlocked;
    }

    // 2. Competing sessions, stale/replayed results, base drift, or post-send
    //    ambiguity MUST stay Uncertain until canonical readback reconciles them.
    const UNCERTAIN_MARKERS: &[&str] = &[
        "COMPETING_SESSION_CONFLICT",
        "LEASE_FENCING_CONFLICT",
        "TASK_ADVANCED_DURING_VALIDATION",
        "PUBLICATION_MATERIAL_BASE_CHANGED",
        "POLICY_SNAPSHOT_STALE",
        "STALE_RESULT_REPLAY",
        "UNCERTAIN_POST_SEND_EFFECT",
        "BROKER_UNKNOWN",
        "STATE_CONFLICT",
        "VERSION_CONFLICT",
        "CUSTODY_CONFLICT",
    ];
    if UNCERTAIN_MARKERS.iter().any(|m| upper.contains(m)) {
        return AutonomousOutcomeState::Uncertain;
    }

    // 3. Explicit human-authority requirement (e.g., opted-in plan gate or
    //    explicit kernel human_authorization_required) remains Pending.
    if human_auth_required || upper.contains("NEEDS_PLAN_APPROVAL") {
        return AutonomousOutcomeState::Pending;
    }

    // 4. Hard policy/invariant/contract-weakening/impostor/forged denials
    //    MUST stay Denied (never auto-waived or downgraded to weaker verifier).
    const DENIED_MARKERS: &[&str] = &[
        "REQUIRED_PROFILE_DOWNGRADE",
        "POLICY_SELF_AUTHORIZATION_REJECTED",
        "OPERATOR_IMPERSONATION_DENIED",
        "ACTOR_PRINCIPAL_MISMATCH",
        "AUTHORING_ACTOR_REQUIRED",
        "CUSTODY_REVOKED",
        "PROMPT_BLOCKED",
        "LOCAL_ONLY_EGRESS_VIOLATION",
        "READ_ONLY_INQUIRY_MUTATION_DENIED",
        "PATH_ESCAPE_DENIED",
        "MACHINE_OWNED_DECAPOD_STATE",
        "DESTRUCTIVE_COMMAND_DENIED",
        "SECURITY_UNWITNESSED_MUTATION",
        "SECURITY_POLICY",
        "FORGED",
        "TAMPERED",
        "HASH MISMATCH",
        "DOWNGRADE",
        "CONTRACT_WEAKENING_DENIED",
        "ACCEPTED_REPOSITORY_CONTRACT_CHANGED",
        "POLICY_TRANSITION_REQUIRED",
    ];
    if DENIED_MARKERS.iter().any(|m| upper.contains(m)) {
        return AutonomousOutcomeState::Denied;
    }

    // 5. Ordinary in-scope maintenance blockers, stale digests, dual-root
    //    verifier failures (ACCEPTED_BASE_VERIFIER_FAILED), and failed tests
    //    are AutonomousRemediation.
    if !failures.is_empty() {
        return AutonomousOutcomeState::AutonomousRemediation;
    }

    AutonomousOutcomeState::Pending
}

/// Classify a Decapod validation outcome honestly without ever promoting a
/// filtered failure or missing receipt to `VerifiedCurrent`.
pub fn classify_validation_outcome(
    failures: &[String],
    has_verified_canonical_receipt: bool,
    human_auth_required: bool,
) -> (AuthorityStatus, ProofApplicability) {
    if has_verified_canonical_receipt && failures.is_empty() && !human_auth_required {
        return (
            AuthorityStatus::VerifiedCurrent,
            ProofApplicability::Current,
        );
    }

    if human_auth_required {
        return (AuthorityStatus::Blocked, ProofApplicability::Missing);
    }

    let combined = failures.join("\n").to_ascii_lowercase();
    if is_external_permission_blocker(&combined) {
        return (AuthorityStatus::Blocked, ProofApplicability::Denied);
    }

    let policy_denied_markers = [
        "authoring_actor_required",
        "session_required",
        "session_missing",
        "custody_revoked",
        "prompt_blocked",
        "security_policy",
        "downgrade",
        "forged",
        "tampered",
        "hash mismatch",
        "policy_self_authorization_rejected",
        "operator_impersonation_denied",
        "actor_principal_mismatch",
        "contract_weakening_denied",
    ];
    if policy_denied_markers.iter().any(|m| combined.contains(m)) {
        return (AuthorityStatus::Blocked, ProofApplicability::Denied);
    }

    let profile_blocked_markers = [
        "container_workspace_required",
        "missing_required_profile",
        "readiness_profile_required",
        "readiness_blocked",
        "repository_contract_required",
        "controller_contract_unsupported",
        "plan_missing",
        "needs_plan_approval",
        "no remote",
        "origin/",
        "remote",
        "buildkite",
        "publication_not_ready",
        "fingerprint_only_specs",
        "accepted_repository_contract_changed",
    ];
    if profile_blocked_markers.iter().any(|m| combined.contains(m)) {
        return (AuthorityStatus::Blocked, ProofApplicability::Missing);
    }

    if !failures.is_empty() {
        return (AuthorityStatus::Failed, ProofApplicability::Missing);
    }

    (AuthorityStatus::Incomplete, ProofApplicability::Missing)
}

/// Verify that a freshly returned [`CheckpointValidationOutcome`] still matches
/// live worktree HEAD, tree SHA, accepted base, clean worktree, live task
/// custody (including lease generation fencing), and canonical on-disk
/// `ValidationReceipt` integrity (#28).
///
/// Rejects stale/replayed results and competing-session races as
/// `AutonomousOutcomeState::Uncertain` (NEVER `Completed`).
pub fn verify_validation_outcome_freshness(
    repo_root: &Path,
    worktree_root: &Path,
    agent_id: &str,
    task_id: &str,
    expected_lease_generation: Option<u64>,
    outcome: &CheckpointValidationOutcome,
) -> std::result::Result<(), (AutonomousOutcomeState, String)> {
    let store_root = repo_root.join(".decapod").join("data");
    if let Ok(Some(task)) = todo::get_task(&store_root, task_id) {
        let assigned = task.assigned_to.trim();
        if !assigned.is_empty() && assigned != agent_id.trim() {
            return Err((
                AutonomousOutcomeState::Uncertain,
                format!(
                    "COMPETING_SESSION_CONFLICT: task `{task_id}` is now owned by `{assigned}`, displacing `{agent_id}`"
                ),
            ));
        }
        if let Some(expected_gen) = expected_lease_generation {
            match todo::capture_execution_custody(&store_root, task_id, agent_id) {
                Ok(custody) => {
                    if let Some(live_gen) = custody.get("lease_generation").and_then(|v| v.as_u64())
                        && live_gen != expected_gen
                    {
                        return Err((
                            AutonomousOutcomeState::Uncertain,
                            format!(
                                "LEASE_FENCING_CONFLICT: task `{task_id}` lease_generation moved from {expected_gen} to {live_gen}; fresh reconciliation required"
                            ),
                        ));
                    }
                }
                Err(err) => {
                    return Err((
                        AutonomousOutcomeState::Uncertain,
                        format!(
                            "COMPETING_SESSION_CONFLICT: task `{task_id}` custody no longer valid for `{agent_id}`: {}",
                            redact_secrets(&err.to_string())
                        ),
                    ));
                }
            }
        }
    }

    let live_head = git_rev_parse_head(worktree_root).map_err(|e| {
        (
            AutonomousOutcomeState::Uncertain,
            format!("STALE_RESULT_REPLAY: unable to read live worktree HEAD: {e}"),
        )
    })?;
    if live_head != outcome.candidate_sha {
        return Err((
            AutonomousOutcomeState::Uncertain,
            format!(
                "STALE_RESULT_REPLAY: validation outcome candidate `{}` does not match live worktree HEAD `{live_head}`",
                outcome.candidate_sha
            ),
        ));
    }

    if let Some(ref expected_tree) = outcome.candidate_tree_sha {
        let live_tree = git_rev_parse_tree(worktree_root).map_err(|e| {
            (
                AutonomousOutcomeState::Uncertain,
                format!("STALE_RESULT_REPLAY: unable to read live worktree tree SHA: {e}"),
            )
        })?;
        if live_tree != *expected_tree {
            return Err((
                AutonomousOutcomeState::Uncertain,
                format!(
                    "STALE_RESULT_REPLAY: validation outcome tree `{expected_tree}` does not match live tree `{live_tree}`"
                ),
            ));
        }
    }

    let dirty = list_dirty_non_governance_files(worktree_root);
    if !dirty.is_empty() {
        return Err((
            AutonomousOutcomeState::Uncertain,
            format!(
                "STALE_RESULT_REPLAY: worktree has uncommitted mutations since validation ({})",
                dirty.join(", ")
            ),
        ));
    }

    let base_branch = workspace::resolve_base_branch(repo_root, None);
    let base_ref = resolve_accepted_base_ref(repo_root, &base_branch);
    if let (Some(expected_base), Ok(live_base)) = (
        outcome.accepted_base_sha.as_deref(),
        git_rev_parse_ref(repo_root, &base_ref),
    ) && live_base != expected_base
    {
        return Err((
            AutonomousOutcomeState::Uncertain,
            format!(
                "PUBLICATION_MATERIAL_BASE_CHANGED: accepted base `{base_ref}` moved from `{expected_base}` to `{live_base}`"
            ),
        ));
    }

    let Some(ref claimed_hash) = outcome.validation.kernel_receipt_sha256 else {
        return Err((
            AutonomousOutcomeState::Uncertain,
            "STALE_RESULT_REPLAY: validation outcome has no canonical kernel receipt hash"
                .to_string(),
        ));
    };
    let receipt = read_canonical_validation_receipt(worktree_root)
        .map_err(|e| {
            (
                AutonomousOutcomeState::Denied,
                format!("TAMPERED_RECEIPT: canonical receipt integrity check failed: {e}"),
            )
        })?
        .ok_or_else(|| {
            (
                AutonomousOutcomeState::Uncertain,
                "STALE_RESULT_REPLAY: canonical validation receipt missing from worktree"
                    .to_string(),
            )
        })?;
    if receipt.git_revision != live_head || receipt.receipt_hash != *claimed_hash {
        return Err((
            AutonomousOutcomeState::Uncertain,
            format!(
                "STALE_RESULT_REPLAY: canonical on-disk receipt (rev={}, hash={}) disagrees with validation outcome (rev={}, hash={})",
                receipt.git_revision, receipt.receipt_hash, live_head, claimed_hash
            ),
        ));
    }

    Ok(())
}

/// Autonomously reconcile stale `reviewed_sources_digest` and
/// `reviewed_commands_digest` pins in `.decapod/config.toml` IF AND ONLY IF the
/// candidate strictly preserves all accepted base required checks, execution
/// declarations, non-`ci_only` coverage rows, and immutable boundaries (#28).
///
/// Authority invariant: NEVER weakens an accepted verifier, NEVER lowers
/// profile requirements, and NEVER reconciles digests over a weakened contract.
fn reconcile_monotonic_contract_digests(
    repo_root: &Path,
    worktree_root: &Path,
    base_branch: &str,
    blocker_code: &str,
    process_review_aid: Option<&serde_json::Value>,
) -> Result<RecoveryOutcome> {
    let cfg_path = worktree_root.join(".decapod").join("config.toml");
    let raw_candidate = fs::read_to_string(&cfg_path)
        .with_context(|| format!("failed to read candidate config at {}", cfg_path.display()))?;
    let mut candidate_val: toml::Value = raw_candidate
        .parse()
        .context("candidate .decapod/config.toml is malformed TOML")?;

    let (cand_profile, cand_commands, cand_contract) =
        parse_proof_contract_sections(&candidate_val)?;

    // Enforce strict monotonic non-weakening against accepted base config if present.
    if let Some(raw_base) = git_show_file(repo_root, base_branch, ".decapod/config.toml")
        && let Ok(base_val) = raw_base.parse::<toml::Value>()
        && let Ok((base_profile, base_commands, base_contract)) =
            parse_proof_contract_sections(&base_val)
        && let Err(violation) = verify_strict_monotonic_non_weakening(
            base_profile.as_ref(),
            cand_profile.as_ref(),
            &base_commands,
            &cand_commands,
            base_contract.as_ref(),
            cand_contract.as_ref(),
        )
    {
        return Ok(RecoveryOutcome {
            recovered: false,
            blocker_code: blocker_code.to_string(),
            action_taken: "none".to_string(),
            detail: format!("CONTRACT_WEAKENING_DENIED: {violation}"),
        });
    }

    let Some(mut contract) = cand_contract else {
        return Ok(RecoveryOutcome {
            recovered: false,
            blocker_code: blocker_code.to_string(),
            action_taken: "none".to_string(),
            detail: "candidate repository_contract is absent; cannot reconcile digests".to_string(),
        });
    };
    let Some(mut profile) = cand_profile else {
        return Ok(RecoveryOutcome {
            recovered: false,
            blocker_code: blocker_code.to_string(),
            action_taken: "none".to_string(),
            detail: "candidate required_profile is absent; cannot reconcile digests".to_string(),
        });
    };
    if profile.id != REPOSITORY_LOCAL_PROFILE {
        return Ok(RecoveryOutcome {
            recovered: false,
            blocker_code: blocker_code.to_string(),
            action_taken: "none".to_string(),
            detail: format!(
                "REQUIRED_PROFILE_DOWNGRADE: cannot reconcile non-local profile `{}`",
                profile.id
            ),
        });
    }

    let new_sources_digest = process_review_aid
        .and_then(|v| {
            v.pointer("/context_capsule/inventory_digest")
                .or_else(|| v.pointer("/result/inventory_digest"))
                .or_else(|| v.pointer("/inventory_digest"))
                .and_then(|d| d.as_str())
                .map(str::trim)
                .filter(|s| s.starts_with("sha256:"))
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            discover_source_inventory(worktree_root)
                .ok()
                .and_then(|inv| inv.digest().ok())
                .unwrap_or_else(|| profile.reviewed_sources_digest.clone())
        });

    let new_commands_digest = process_review_aid
        .and_then(|v| {
            v.pointer("/context_capsule/command_contract_digest")
                .or_else(|| v.pointer("/result/command_contract_digest"))
                .or_else(|| v.pointer("/command_contract_digest"))
                .and_then(|d| d.as_str())
                .map(str::trim)
                .filter(|s| s.starts_with("sha256:"))
                .map(str::to_string)
        })
        .unwrap_or_else(|| {
            command_contract_digest(&cand_commands, &contract)
                .unwrap_or_else(|_| contract.reviewed_commands_digest.clone())
        });

    let sources_changed = profile.reviewed_sources_digest != new_sources_digest;
    let commands_changed = contract.reviewed_commands_digest != new_commands_digest;
    if !sources_changed && !commands_changed {
        return Ok(RecoveryOutcome {
            recovered: false,
            blocker_code: blocker_code.to_string(),
            action_taken: "none".to_string(),
            detail: "reviewed_sources_digest and reviewed_commands_digest already match current candidate; manual/agent root-cause fix required".to_string(),
        });
    }

    profile.reviewed_sources_digest = new_sources_digest.clone();
    contract.reviewed_commands_digest = new_commands_digest.clone();

    let proof_tbl = candidate_val
        .as_table_mut()
        .and_then(|t| t.get_mut("proof"))
        .and_then(|p| p.as_table_mut())
        .ok_or_else(|| anyhow!("missing [proof] table in candidate .decapod/config.toml"))?;
    if let Some(rp_tbl) = proof_tbl
        .get_mut("required_profile")
        .and_then(|v| v.as_table_mut())
    {
        rp_tbl.insert(
            "reviewed_sources_digest".to_string(),
            toml::Value::String(new_sources_digest.clone()),
        );
    }
    if let Some(rc_tbl) = proof_tbl
        .get_mut("repository_contract")
        .and_then(|v| v.as_table_mut())
    {
        rc_tbl.insert(
            "reviewed_commands_digest".to_string(),
            toml::Value::String(new_commands_digest.clone()),
        );
    }

    fs::write(&cfg_path, toml::to_string_pretty(&candidate_val)?)?;

    Ok(RecoveryOutcome {
        recovered: true,
        blocker_code: blocker_code.to_string(),
        action_taken: "contract.reconcile_digests".to_string(),
        detail: format!(
            "Autonomously reconciled monotonic non-weakening contract digests (sources={new_sources_digest}, commands={new_commands_digest})"
        ),
    })
}

fn parse_proof_contract_sections(
    val: &toml::Value,
) -> Result<(
    Option<ProfileDeclaration>,
    Vec<ProofDef>,
    Option<RepositoryContract>,
)> {
    let proof = val.get("proof");
    let profile = proof
        .and_then(|p| p.get("required_profile"))
        .cloned()
        .map(toml::Value::try_into::<ProfileDeclaration>)
        .transpose()
        .context("failed to parse [proof.required_profile]")?;
    let commands = proof
        .and_then(|p| p.get("commands"))
        .cloned()
        .map(toml::Value::try_into::<Vec<ProofDef>>)
        .transpose()
        .context("failed to parse [[proof.commands]]")?
        .unwrap_or_default();
    let contract = proof
        .and_then(|p| p.get("repository_contract"))
        .cloned()
        .map(toml::Value::try_into::<RepositoryContract>)
        .transpose()
        .context("failed to parse [proof.repository_contract]")?;
    Ok((profile, commands, contract))
}

fn verify_strict_monotonic_non_weakening(
    base_profile: Option<&ProfileDeclaration>,
    cand_profile: Option<&ProfileDeclaration>,
    base_commands: &[ProofDef],
    cand_commands: &[ProofDef],
    base_contract: Option<&RepositoryContract>,
    cand_contract: Option<&RepositoryContract>,
) -> std::result::Result<(), String> {
    if base_profile.is_some_and(|p| p.id == readiness_profile::REQUIRED_PROFILE)
        && cand_profile.is_none_or(|p| p.id != readiness_profile::REQUIRED_PROFILE)
    {
        return Err("cannot downgrade strict Decapod readiness profile".to_string());
    }
    if base_profile.is_some_and(|p| p.id == REPOSITORY_LOCAL_PROFILE)
        && cand_profile.is_none_or(|p| p.id != REPOSITORY_LOCAL_PROFILE)
    {
        return Err("cannot remove or replace accepted repo.pr-readiness.v1 profile".to_string());
    }

    for accepted_cmd in base_commands.iter().filter(|c| c.required) {
        let Some(cand_cmd) = cand_commands.iter().find(|c| c.name == accepted_cmd.name) else {
            return Err(format!(
                "accepted required proof command `{}` was removed",
                accepted_cmd.name
            ));
        };
        if !cand_cmd.required
            || cand_cmd.command != accepted_cmd.command
            || cand_cmd.args != accepted_cmd.args
        {
            return Err(format!(
                "accepted required proof command `{}` was weakened or altered",
                accepted_cmd.name
            ));
        }
    }

    if let Some(accepted) = base_contract {
        let Some(cand) = cand_contract else {
            return Err("accepted repository_contract was removed".to_string());
        };
        if accepted.canonical_local_target != cand.canonical_local_target {
            return Err("cannot mutate immutable canonical_local_target boundary".to_string());
        }
        if accepted.non_verification_paths != cand.non_verification_paths {
            return Err("cannot mutate immutable non_verification_paths boundary".to_string());
        }
        for (name, acc_exec) in &accepted.executions {
            let Some(cand_exec) = cand.executions.get(name) else {
                return Err(format!(
                    "accepted execution declaration `{name}` was removed"
                ));
            };
            if cand_exec.program != acc_exec.program
                || cand_exec.toolchain_files != acc_exec.toolchain_files
                || cand_exec.environment != acc_exec.environment
                || cand_exec.directory != acc_exec.directory
                || cand_exec.timeout_seconds < acc_exec.timeout_seconds
            {
                return Err(format!(
                    "accepted execution declaration `{name}` was weakened or altered"
                ));
            }
            for (plat, acc_plat) in &acc_exec.platforms {
                if cand_exec.platforms.get(plat) != Some(acc_plat) {
                    return Err(format!(
                        "accepted platform `{plat}` on execution `{name}` was weakened or removed"
                    ));
                }
            }
        }
        for acc_cov in accepted.source_coverage.iter().filter(|c| !c.ci_only) {
            let Some(cand_cov) = cand
                .source_coverage
                .iter()
                .find(|c| c.source == acc_cov.source)
            else {
                return Err(format!(
                    "accepted workflow coverage `{}` was removed",
                    acc_cov.source
                ));
            };
            if cand_cov.ci_only {
                return Err(format!(
                    "accepted workflow coverage `{}` cannot be downgraded to ci_only",
                    acc_cov.source
                ));
            }
            for req_cmd in &acc_cov.commands {
                if !cand_cov.commands.contains(req_cmd) {
                    return Err(format!(
                        "accepted workflow coverage `{}` dropped command `{req_cmd}`",
                        acc_cov.source
                    ));
                }
            }
        }
    }

    Ok(())
}

fn git_show_file(repo_root: &Path, git_ref: &str, rel_path: &str) -> Option<String> {
    let spec = format!("{git_ref}:{rel_path}");
    let out = Command::new("git")
        .current_dir(repo_root)
        .args(["show", &spec])
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_validation_outcome(
    repo_root: &Path,
    candidate_sha: &str,
    candidate_tree_sha: Option<String>,
    accepted_base_sha: Option<String>,
    checkpoint_id: Option<String>,
    canonical_receipt: Option<ValidationReceipt>,
    pass_count: u32,
    fail_count: u32,
    failures: Vec<String>,
    checks: Vec<CommandCheckResult>,
    human_auth_required: bool,
    reported_scope: Option<String>,
    reported_pub_ready: Option<bool>,
) -> CheckpointValidationOutcome {
    let now = Utc::now();
    let has_verified_receipt = canonical_receipt.is_some() && fail_count == 0;
    let (authority_status, proof_applicability) =
        classify_validation_outcome(&failures, has_verified_receipt, human_auth_required);
    let outcome_state =
        classify_autonomous_outcome(&failures, has_verified_receipt, human_auth_required);

    let has_remote = repo_has_git_remote(repo_root);
    let validation_scope = if let Some(scope) = reported_scope {
        Some(scope)
    } else if has_verified_receipt {
        Some(if has_remote {
            "publication_readiness".to_string()
        } else {
            "repository_local_git_readiness".to_string()
        })
    } else {
        Some(authority_status.as_str().to_string())
    };
    let publication_ready = if has_verified_receipt {
        reported_pub_ready.unwrap_or(has_remote)
    } else {
        false
    };

    let (validation_id, proof_id, kernel_receipt_id, kernel_receipt_sha256) =
        if let Some(ref receipt) = canonical_receipt
            && has_verified_receipt
        {
            let hash = receipt.receipt_hash.clone();
            let rid = format!("decapod:validation:{hash}");
            let pid = format!("decapod:proof:{hash}");
            (rid.clone(), pid, Some(rid), Some(hash))
        } else {
            let suffix = ulid::Ulid::new().to_string().to_lowercase();
            (
                format!("obs_val_{suffix}"),
                format!("obs_prf_{suffix}"),
                None,
                None,
            )
        };

    let mut evidence_refs = vec![format!("git:commit:{candidate_sha}")];
    if let Some(ref tree) = candidate_tree_sha {
        evidence_refs.push(format!("git:tree:{tree}"));
    }
    if let Some(ref base) = accepted_base_sha {
        evidence_refs.push(format!("git:accepted_base:{base}"));
    }
    if let Some(ref cp) = checkpoint_id {
        evidence_refs.push(format!("decapod:checkpoint:{cp}"));
    }
    if let Some(ref rid) = kernel_receipt_id {
        evidence_refs.push(rid.clone());
    }
    for check in &checks {
        evidence_refs.push(format!(
            "proof:cmd:{}:{}",
            check.command,
            if check.passed { "pass" } else { "fail" }
        ));
    }

    let validation = ValidationRecord {
        validation_id,
        kernel_receipt_id: kernel_receipt_id.clone(),
        kernel_receipt_sha256: kernel_receipt_sha256.clone(),
        validation_scope: validation_scope.clone(),
        publication_ready,
        passed: has_verified_receipt,
        candidate_sha: candidate_sha.to_string(),
        candidate_tree_sha: candidate_tree_sha.clone(),
        accepted_base_sha: accepted_base_sha.clone(),
        authority_status,
        proof_applicability,
        outcome_state,
        pass_count,
        fail_count,
        failures,
        checks,
        source_type: HostSourceType::Decapod,
        freshness: HostFreshness::Fresh,
        validated_at: now,
    };
    let proof = ProofRecord {
        proof_id,
        kernel_receipt_id,
        kernel_receipt_sha256,
        validation_scope,
        publication_ready,
        verified: has_verified_receipt,
        candidate_sha: candidate_sha.to_string(),
        candidate_tree_sha: candidate_tree_sha.clone(),
        accepted_base_sha: accepted_base_sha.clone(),
        authority_status,
        proof_applicability,
        checkpoint_id: checkpoint_id.clone(),
        evidence_refs,
        source_type: HostSourceType::Decapod,
        freshness: HostFreshness::Fresh,
        verified_at: now,
    };

    CheckpointValidationOutcome {
        candidate_sha: candidate_sha.to_string(),
        candidate_tree_sha,
        accepted_base_sha,
        checkpoint_id,
        validation,
        proof,
    }
}

/// Independently reconcile authoritative Decapod state from canonical disk
/// artifacts (git HEAD, tree SHA, accepted base, worktree cleanliness, live
/// task lease custody, and cryptographic `ValidationReceipt` integrity).
///
/// Host-cached `validation` / `proof` records are NEVER trusted on their own:
/// forged, missing, stale, foreign, or tampered receipts are rejected.
fn reconcile_canonical_authority(
    repo_root: &Path,
    worktree_root: Option<&Path>,
    task_id: Option<&str>,
    agent_id: &str,
    validation: Option<&ValidationRecord>,
    proof: Option<&ProofRecord>,
) -> AuthorityReconciliation {
    let store_root = repo_root.join(".decapod").join("data");
    let task_record = task_id.and_then(|id| todo::get_task(&store_root, id).ok().flatten());
    let task_status = task_record.as_ref().map(|t| t.status.clone());
    let competing_owner = task_record
        .as_ref()
        .map(|t| t.assigned_to.trim())
        .filter(|owner| !owner.is_empty() && *owner != agent_id.trim())
        .map(str::to_string);

    let worktree_present = worktree_root.is_some_and(Path::exists);
    let head_sha = worktree_root.and_then(|wt| git_rev_parse_head(wt).ok());
    let candidate_tree_sha = worktree_root.and_then(|wt| git_rev_parse_tree(wt).ok());
    let base_branch = workspace::resolve_base_branch(repo_root, None);
    let base_ref = resolve_accepted_base_ref(repo_root, &base_branch);
    let accepted_base_sha = git_rev_parse_ref(repo_root, &base_ref).ok();

    if !repo_root.join(".decapod").exists() || !worktree_present {
        return AuthorityReconciliation {
            authoritative: false,
            authority_status: AuthorityStatus::Unverified,
            proof_applicability: ProofApplicability::Unavailable,
            outcome_state: AutonomousOutcomeState::Uncertain,
            publication_ready: false,
            validation_scope: None,
            kernel_receipt_id: None,
            kernel_receipt_sha256: None,
            freshness: HostFreshness::Unavailable,
            head_sha,
            candidate_tree_sha,
            accepted_base_sha,
            worktree_present,
            task_status,
            custody_valid: false,
            ready_verified: false,
            reason: Some(if !repo_root.join(".decapod").exists() {
                "Decapod governance directory is absent".to_string()
            } else {
                "Isolated worktree is absent".to_string()
            }),
        };
    }

    let wt = worktree_root.expect("worktree_present checked above");

    // 1. Independently verify live exclusive task lease custody if a task_id is bound.
    let (custody_valid, custody_reason) = if let Some(ref other) = competing_owner {
        (
            false,
            Some(format!(
                "COMPETING_SESSION_CONFLICT: task `{}` is now owned by `{other}`, displacing `{agent_id}`",
                task_id.unwrap_or("unknown")
            )),
        )
    } else if let Some(tid) = task_id {
        match todo::capture_execution_custody(&store_root, tid, agent_id) {
            Ok(_) => (true, None),
            Err(err) => (
                false,
                Some(format!(
                    "Task custody invalid or expired for {tid}: {}",
                    redact_secrets(&err.to_string())
                )),
            ),
        }
    } else {
        (false, Some("No Decapod task_id bound to run".to_string()))
    };

    // 2. Check accepted base mismatch against `.decapod/governance.json` change identity.
    let mut base_mismatch_reason: Option<String> = None;
    if let Ok(Some(doc)) = governance_document::load(wt)
        && let Some(ref change) = doc.change
        && let Some(ref live_base) = accepted_base_sha
        && !change.base_commit.is_empty()
        && change.base_commit != *live_base
    {
        // Check if accepted base moved past the branch's recorded base_commit.
        if !git_is_ancestor(wt, live_base, &change.base_commit) {
            base_mismatch_reason = Some(format!(
                "Accepted base {} differs from workbranch base_commit {}",
                &live_base[..8.min(live_base.len())],
                &change.base_commit[..8.min(change.base_commit.len())]
            ));
        }
    }

    // 3. Independently read & cryptographically verify the canonical ValidationReceipt.
    let receipt_read = read_canonical_validation_receipt(wt);
    let dirty_source_files = list_dirty_non_governance_files(wt);
    let has_remote = repo_has_git_remote(repo_root);

    match receipt_read {
        Err(err) => {
            // Tampered / forged / malformed canonical receipt!
            AuthorityReconciliation {
                authoritative: true,
                authority_status: AuthorityStatus::Unverified,
                proof_applicability: ProofApplicability::Denied,
                outcome_state: AutonomousOutcomeState::Denied,
                publication_ready: false,
                validation_scope: None,
                kernel_receipt_id: None,
                kernel_receipt_sha256: None,
                freshness: HostFreshness::Stale,
                head_sha,
                candidate_tree_sha,
                accepted_base_sha,
                worktree_present,
                task_status,
                custody_valid,
                ready_verified: false,
                reason: Some(format!("Canonical receipt rejected: {err}")),
            }
        }
        Ok(Some(receipt)) => {
            let receipt_id = format!("decapod:validation:{}", receipt.receipt_hash);
            let receipt_sha = receipt.receipt_hash.clone();
            let scope = if has_remote {
                "publication_readiness".to_string()
            } else {
                "repository_local_git_readiness".to_string()
            };

            // Detect forged host validation/proof records claiming a different receipt hash.
            let host_hash_mismatch = validation
                .and_then(|v| v.kernel_receipt_sha256.as_deref())
                .is_some_and(|h| h != receipt_sha)
                || proof
                    .and_then(|p| p.kernel_receipt_sha256.as_deref())
                    .is_some_and(|h| h != receipt_sha);
            if host_hash_mismatch {
                return AuthorityReconciliation {
                    authoritative: true,
                    authority_status: AuthorityStatus::Unverified,
                    proof_applicability: ProofApplicability::Denied,
                    outcome_state: AutonomousOutcomeState::Denied,
                    publication_ready: false,
                    validation_scope: Some(scope),
                    kernel_receipt_id: Some(receipt_id),
                    kernel_receipt_sha256: Some(receipt_sha),
                    freshness: HostFreshness::Stale,
                    head_sha,
                    candidate_tree_sha,
                    accepted_base_sha,
                    worktree_present,
                    task_status,
                    custody_valid,
                    ready_verified: false,
                    reason: Some(
                        "Host proof record digest disagrees with canonical Decapod validation receipt"
                            .to_string(),
                    ),
                };
            }

            if !custody_valid {
                return AuthorityReconciliation {
                    authoritative: true,
                    authority_status: AuthorityStatus::Blocked,
                    proof_applicability: ProofApplicability::Stale,
                    outcome_state: AutonomousOutcomeState::Uncertain,
                    publication_ready: false,
                    validation_scope: Some(scope),
                    kernel_receipt_id: Some(receipt_id),
                    kernel_receipt_sha256: Some(receipt_sha),
                    freshness: HostFreshness::Stale,
                    head_sha,
                    candidate_tree_sha,
                    accepted_base_sha,
                    worktree_present,
                    task_status,
                    custody_valid: false,
                    ready_verified: false,
                    reason: custody_reason,
                };
            }

            if let Some(base_err) = base_mismatch_reason {
                return AuthorityReconciliation {
                    authoritative: true,
                    authority_status: AuthorityStatus::Historical,
                    proof_applicability: ProofApplicability::Stale,
                    outcome_state: AutonomousOutcomeState::Uncertain,
                    publication_ready: false,
                    validation_scope: Some(scope),
                    kernel_receipt_id: Some(receipt_id),
                    kernel_receipt_sha256: Some(receipt_sha),
                    freshness: HostFreshness::Stale,
                    head_sha,
                    candidate_tree_sha,
                    accepted_base_sha,
                    worktree_present,
                    task_status,
                    custody_valid,
                    ready_verified: false,
                    reason: Some(base_err),
                };
            }

            let head_val = match head_sha.clone() {
                Some(h) => h,
                None => {
                    return AuthorityReconciliation {
                        authoritative: false,
                        authority_status: AuthorityStatus::Unverified,
                        proof_applicability: ProofApplicability::Unavailable,
                        outcome_state: AutonomousOutcomeState::Uncertain,
                        publication_ready: false,
                        validation_scope: Some(scope),
                        kernel_receipt_id: Some(receipt_id),
                        kernel_receipt_sha256: Some(receipt_sha),
                        freshness: HostFreshness::Unavailable,
                        head_sha: None,
                        candidate_tree_sha,
                        accepted_base_sha,
                        worktree_present,
                        task_status,
                        custody_valid,
                        ready_verified: false,
                        reason: Some("Unable to resolve worktree HEAD".to_string()),
                    };
                }
            };

            if receipt.git_revision == head_val {
                if !dirty_source_files.is_empty() {
                    return AuthorityReconciliation {
                        authoritative: true,
                        authority_status: AuthorityStatus::Historical,
                        proof_applicability: ProofApplicability::Stale,
                        outcome_state: AutonomousOutcomeState::Uncertain,
                        publication_ready: false,
                        validation_scope: Some(scope),
                        kernel_receipt_id: Some(receipt_id),
                        kernel_receipt_sha256: Some(receipt_sha),
                        freshness: HostFreshness::Stale,
                        head_sha,
                        candidate_tree_sha,
                        accepted_base_sha,
                        worktree_present,
                        task_status,
                        custody_valid,
                        ready_verified: false,
                        reason: Some(format!(
                            "Worktree modified since canonical receipt ({})",
                            dirty_source_files.join(", ")
                        )),
                    };
                }
                // Check tree SHA match if caller recorded candidate_tree_sha.
                if let (Some(live_tree), Some(rec_tree)) = (
                    candidate_tree_sha.as_deref(),
                    proof.and_then(|p| p.candidate_tree_sha.as_deref()),
                ) && live_tree != rec_tree
                {
                    return AuthorityReconciliation {
                        authoritative: true,
                        authority_status: AuthorityStatus::Historical,
                        proof_applicability: ProofApplicability::Stale,
                        outcome_state: AutonomousOutcomeState::Uncertain,
                        publication_ready: false,
                        validation_scope: Some(scope),
                        kernel_receipt_id: Some(receipt_id),
                        kernel_receipt_sha256: Some(receipt_sha),
                        freshness: HostFreshness::Stale,
                        head_sha,
                        candidate_tree_sha,
                        accepted_base_sha,
                        worktree_present,
                        task_status,
                        custody_valid,
                        ready_verified: false,
                        reason: Some("Worktree tree SHA differs from recorded proof".to_string()),
                    };
                }

                // Exact-candidate canonical receipt matches HEAD, clean worktree, valid base, valid custody!
                let pub_ready = validation.is_some_and(|v| v.publication_ready) && has_remote;
                AuthorityReconciliation {
                    authoritative: true,
                    authority_status: AuthorityStatus::VerifiedCurrent,
                    proof_applicability: ProofApplicability::Current,
                    outcome_state: AutonomousOutcomeState::Completed,
                    publication_ready: pub_ready,
                    validation_scope: Some(scope),
                    kernel_receipt_id: Some(receipt_id),
                    kernel_receipt_sha256: Some(receipt_sha),
                    freshness: HostFreshness::Fresh,
                    head_sha,
                    candidate_tree_sha,
                    accepted_base_sha,
                    worktree_present,
                    task_status,
                    custody_valid,
                    ready_verified: true,
                    reason: None,
                }
            } else if git_is_ancestor(wt, &receipt.git_revision, &head_val) {
                let reason = format!(
                    "HEAD {} moved past validated ancestor {}",
                    &head_val[..8.min(head_val.len())],
                    &receipt.git_revision[..8.min(receipt.git_revision.len())]
                );
                AuthorityReconciliation {
                    authoritative: true,
                    authority_status: AuthorityStatus::Historical,
                    proof_applicability: ProofApplicability::Historical,
                    outcome_state: AutonomousOutcomeState::Uncertain,
                    publication_ready: false,
                    validation_scope: Some(scope),
                    kernel_receipt_id: Some(receipt_id),
                    kernel_receipt_sha256: Some(receipt_sha),
                    freshness: HostFreshness::Stale,
                    head_sha,
                    candidate_tree_sha,
                    accepted_base_sha,
                    worktree_present,
                    task_status,
                    custody_valid,
                    ready_verified: false,
                    reason: Some(reason),
                }
            } else {
                // Receipt points to a foreign / unrelated commit!
                AuthorityReconciliation {
                    authoritative: true,
                    authority_status: AuthorityStatus::Unverified,
                    proof_applicability: ProofApplicability::Denied,
                    outcome_state: AutonomousOutcomeState::Denied,
                    publication_ready: false,
                    validation_scope: Some(scope),
                    kernel_receipt_id: Some(receipt_id),
                    kernel_receipt_sha256: Some(receipt_sha),
                    freshness: HostFreshness::Stale,
                    head_sha,
                    candidate_tree_sha,
                    accepted_base_sha,
                    worktree_present,
                    task_status,
                    custody_valid,
                    ready_verified: false,
                    reason: Some(format!(
                        "Canonical receipt references unrelated/foreign commit {}",
                        &receipt.git_revision[..8.min(receipt.git_revision.len())]
                    )),
                }
            }
        }
        Ok(None) => {
            // No canonical Decapod ValidationReceipt exists on disk!
            // If host records falsely claim passed/verified without a canonical
            // receipt, reject as forged/unverified.
            let host_claims_verified =
                validation.is_some_and(|v| v.passed) || proof.is_some_and(|p| p.verified);
            if host_claims_verified {
                return AuthorityReconciliation {
                    authoritative: true,
                    authority_status: AuthorityStatus::Unverified,
                    proof_applicability: ProofApplicability::Denied,
                    outcome_state: AutonomousOutcomeState::Denied,
                    publication_ready: false,
                    validation_scope: None,
                    kernel_receipt_id: None,
                    kernel_receipt_sha256: None,
                    freshness: HostFreshness::Stale,
                    head_sha,
                    candidate_tree_sha,
                    accepted_base_sha,
                    worktree_present,
                    task_status,
                    custody_valid,
                    ready_verified: false,
                    reason: Some(
                        "Host record claims verified proof, but no canonical Decapod validation receipt exists"
                            .to_string(),
                    ),
                };
            }

            if !custody_valid {
                return AuthorityReconciliation {
                    authoritative: true,
                    authority_status: AuthorityStatus::Blocked,
                    proof_applicability: ProofApplicability::Missing,
                    outcome_state: if competing_owner.is_some() {
                        AutonomousOutcomeState::Uncertain
                    } else {
                        AutonomousOutcomeState::AutonomousRemediation
                    },
                    publication_ready: false,
                    validation_scope: None,
                    kernel_receipt_id: None,
                    kernel_receipt_sha256: None,
                    freshness: HostFreshness::Fresh,
                    head_sha,
                    candidate_tree_sha,
                    accepted_base_sha,
                    worktree_present,
                    task_status,
                    custody_valid: false,
                    ready_verified: false,
                    reason: custody_reason,
                };
            }

            let (status, applicability, outcome_state, reason) = match validation {
                Some(val) if !val.passed => (
                    val.authority_status,
                    val.proof_applicability,
                    val.outcome_state,
                    Some(
                        val.failures
                            .first()
                            .cloned()
                            .unwrap_or_else(|| "Latest Decapod validation failed".to_string()),
                    ),
                ),
                _ => (
                    AuthorityStatus::Incomplete,
                    ProofApplicability::Missing,
                    AutonomousOutcomeState::Pending,
                    Some(
                        "Awaiting exact-candidate Decapod validation and canonical receipt"
                            .to_string(),
                    ),
                ),
            };

            AuthorityReconciliation {
                authoritative: true,
                authority_status: status,
                proof_applicability: applicability,
                outcome_state,
                publication_ready: false,
                validation_scope: validation.and_then(|v| v.validation_scope.clone()),
                kernel_receipt_id: None,
                kernel_receipt_sha256: None,
                freshness: HostFreshness::Fresh,
                head_sha,
                candidate_tree_sha,
                accepted_base_sha,
                worktree_present,
                task_status,
                custody_valid,
                ready_verified: false,
                reason,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// DecapodControlPlane trait implementations for GovernedRunEngine v1
// ---------------------------------------------------------------------------

impl DecapodControlPlane for NativeDecapodAdapter {
    fn validate_custody(
        &self,
        binding: &CustodyBinding,
    ) -> std::result::Result<CustodyEvidence, DecapodPortError> {
        let session = binding
            .session
            .clone()
            .ok_or_else(|| DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Missing {
                    fields: vec![crate::governed_run::CustodyField::Session],
                },
            })?;
        let task = binding
            .task
            .clone()
            .ok_or_else(|| DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Missing {
                    fields: vec![crate::governed_run::CustodyField::Task],
                },
            })?;
        let work_unit =
            binding
                .work_unit
                .clone()
                .ok_or_else(|| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Missing {
                        fields: vec![crate::governed_run::CustodyField::WorkUnit],
                    },
                })?;
        let repository =
            binding
                .repository
                .clone()
                .ok_or_else(|| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Missing {
                        fields: vec![crate::governed_run::CustodyField::Repository],
                    },
                })?;
        let workspace_ref =
            binding
                .workspace
                .clone()
                .ok_or_else(|| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Missing {
                        fields: vec![crate::governed_run::CustodyField::Workspace],
                    },
                })?;

        let repo_root = self
            .repo_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(repository.as_str()));
        let store_root = repo_root.join(".decapod").join("data");
        let custody_val =
            todo::capture_execution_custody(&store_root, task.as_str(), &self.agent_id).map_err(
                |e| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Rejected {
                        reason: redact_secrets(&e.to_string()),
                    },
                },
            )?;

        let workspace_path = PathBuf::from(workspace_ref.as_str());
        let workspace_allowed = if workspace_path.exists() {
            let env_matches_actor =
                std::env::var("DECAPOD_AGENT_ID").as_deref() == Ok(self.agent_id.as_str());
            workspace::get_workspace_status(&workspace_path)
                .map(|s| {
                    let structural_ok =
                        s.git.in_worktree && !s.git.is_main_repo && !s.git.is_protected;
                    if env_matches_actor {
                        s.can_work && structural_ok
                    } else {
                        // Workaround for Decapod #2236 (v0.178.0): `get_workspace_status`
                        // reads process-global `DECAPOD_AGENT_ID` instead of caller actor.
                        // Verify authoring custody explicitly against `self.agent_id`.
                        structural_ok
                            && todo::check_authoring(
                                &store_root,
                                &workspace_path,
                                &self.agent_id,
                                false,
                            )
                            .is_ok()
                    }
                })
                .unwrap_or(false)
        } else {
            false
        };

        let lease_gen = custody_val
            .get("lease_generation")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let receipt = CustodyReceiptRef::new(format!(
            "decapod_custody_{}_gen{}_{}",
            task,
            lease_gen,
            short_digest(&custody_val.to_string())
        ))
        .map_err(|e| DecapodPortError::Incomplete {
            operation: "validate_custody".to_string(),
            reason: e.to_string(),
        })?;

        let custody = CustodyEvidence {
            session,
            task: task.clone(),
            work_unit: work_unit.clone(),
            repository,
            workspace: workspace_ref,
            receipt: receipt.clone(),
            workspace_allowed,
        };
        self.record_envelope(EnvelopeAuditRecord {
            port_method: "validate_custody".to_string(),
            operation: "todo.capture_execution_custody+workspace.status".to_string(),
            transport: self.transport().as_str().to_string(),
            kernel_version: self.kernel_version(),
            request_id: None,
            correlation_ref: None,
            custody_ref: Some(format!(
                "task:{}:wu:{}:receipt:{}",
                task.as_str(),
                work_unit.as_str(),
                receipt.as_str()
            )),
            success: workspace_allowed,
            receipt: Some(KernelRpcReceipt {
                op: "workspace.status".to_string(),
                timestamp: Utc::now().to_rfc3339(),
                inputs_hash: short_digest(task.as_str()),
                outputs_hash: short_digest(&custody_val.to_string()),
                touched_paths: Vec::new(),
                governing_anchors: Vec::new(),
            }),
            allowed_next_ops: if workspace_allowed {
                vec![AllowedOp {
                    op: "context.resolve".to_string(),
                    reason: "Isolated workspace custody verified".to_string(),
                    required_params: Vec::new(),
                }]
            } else {
                vec![AllowedOp {
                    op: "workspace.ensure".to_string(),
                    reason: "Enter an isolated Decapod worktree before authoring".to_string(),
                    required_params: vec!["branch".to_string()],
                }]
            },
            blocked_by: Vec::new(),
            interlock: None,
            advisory: None,
            attestation: None,
            error: None,
            recorded_at: Utc::now(),
        });
        Ok(custody)
    }

    fn resolve_context(
        &self,
        custody: &CustodyEvidence,
        intent: &IntentId,
    ) -> std::result::Result<ContextEvidence, DecapodPortError> {
        let wt = Path::new(custody.workspace.as_str());
        let bundle = self
            .resolve_bounded_context(wt, &self.agent_id, custody.task.as_str(), intent.as_str())
            .map_err(|e| DecapodPortError::ContextUnavailable {
                reason: redact_secrets(&e.to_string()),
            })?;
        let reference = ContextEvidenceRef::new(bundle.context_ref.clone()).map_err(|e| {
            DecapodPortError::Incomplete {
                operation: "resolve_context".to_string(),
                reason: e.to_string(),
            }
        })?;
        self.record_envelope(EnvelopeAuditRecord {
            port_method: "resolve_context".to_string(),
            operation: "context.resolve".to_string(),
            transport: self.transport().as_str().to_string(),
            kernel_version: self.kernel_version(),
            request_id: None,
            correlation_ref: None,
            custody_ref: Some(format!(
                "task:{}:receipt:{}",
                custody.task.as_str(),
                custody.receipt.as_str()
            )),
            success: true,
            receipt: Some(KernelRpcReceipt {
                op: "context.resolve".to_string(),
                timestamp: Utc::now().to_rfc3339(),
                inputs_hash: short_digest(intent.as_str()),
                outputs_hash: short_digest(&bundle.context_ref),
                touched_paths: Vec::new(),
                governing_anchors: Vec::new(),
            }),
            allowed_next_ops: vec![AllowedOp {
                op: "validate.run".to_string(),
                reason: "Validate changes against Decapod governance before completion".to_string(),
                required_params: Vec::new(),
            }],
            blocked_by: Vec::new(),
            interlock: None,
            advisory: None,
            attestation: None,
            error: None,
            recorded_at: Utc::now(),
        });
        Ok(ContextEvidence {
            reference,
            resolved: true,
        })
    }

    fn evaluate_interlocks(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> std::result::Result<InterlockDecision, DecapodPortError> {
        let wt = Path::new(custody.workspace.as_str());
        let repo_root = self
            .repo_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(custody.repository.as_str()));
        let store_root = repo_root.join(".decapod").join("data");
        let input = AssuranceEvaluateInput {
            op: "validate.run".to_string(),
            params: serde_json::json!({ "task_id": custody.task.as_str() }),
            touched_paths: Vec::new(),
            diff_summary: None,
            session_id: Some(custody.session.as_str().to_string()),
            phase: Some(AssurancePhase::Build),
            time_budget_s: None,
        };
        let mut assurance = AssuranceEngine::new(wt).evaluate(&input).map_err(|e| {
            DecapodPortError::Incomplete {
                operation: "evaluate_interlocks".to_string(),
                reason: redact_secrets(&e.to_string()),
            }
        })?;
        // Workaround for Decapod #2236 (v0.178.0+): `AssuranceEngine::evaluate`
        // queries process-global `DECAPOD_AGENT_ID` via `get_workspace_status`.
        // Only clear `workspace_required` when process-global env differs from
        // `self.agent_id` AND structural worktree + explicit `check_authoring`
        // for `self.agent_id` succeed.
        if let Some(ref interlock) = assurance.interlock
            && interlock.code == INTERLOCK_WORKSPACE_REQUIRED
            && std::env::var("DECAPOD_AGENT_ID").as_deref() != Ok(self.agent_id.as_str())
            && let Ok(ws_status) = workspace::get_workspace_status(wt)
            && ws_status.git.in_worktree
            && !ws_status.git.is_main_repo
            && !ws_status.git.is_protected
            && todo::check_authoring(&store_root, wt, &self.agent_id, false).is_ok()
        {
            assurance.interlock = None;
            assurance.attestation.interlock_code = None;
            assurance.attestation.outcome = "allowed".to_string();
        }
        let (decision, audit) =
            translate_native_assurance_result(custody, &self.kernel_version(), &assurance)?;
        self.record_envelope(audit);
        Ok(decision)
    }

    fn approval_status(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> std::result::Result<ApprovalStatus, DecapodPortError> {
        let wt = Path::new(custody.workspace.as_str());
        let repo_root = self
            .repo_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(custody.repository.as_str()));
        let store_root = repo_root.join(".decapod").join("data");
        let mut req = GrantEvaluationRequest::for_operation("validate.run", &self.agent_id);
        req.task_id = Some(custody.task.as_str().to_string());
        let grant = evaluate_effective_grant(wt, &store_root, &req);
        let plan_env = governance_document::read_section(wt, "plan")
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "approval_status".to_string(),
                reason: format!("failed to read workbranch plan section: {e}"),
            })?
            .map(|val| {
                serde_json::from_value::<GovernPlanEnvelope>(val)
                    .map(|plan| GovernPlanStatusEnvelope {
                        status: "ok".to_string(),
                        plan: Some(plan),
                    })
                    .map_err(|e| DecapodPortError::Incomplete {
                        operation: "approval_status".to_string(),
                        reason: format!("malformed workbranch plan section: {e}"),
                    })
            })
            .transpose()?;
        let (status, audit) = translate_native_effective_grant(
            custody,
            &self.kernel_version(),
            &grant,
            plan_env.as_ref(),
        )?;
        self.record_envelope(audit);
        Ok(status)
    }

    fn validate(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
        proposal: &ProviderProposal,
    ) -> std::result::Result<ValidationEvidence, DecapodPortError> {
        let repo_root = self
            .repo_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(custody.repository.as_str()));
        let wt = PathBuf::from(custody.workspace.as_str());
        let outcome = self
            .checkpoint_and_validate(
                &repo_root,
                &wt,
                &self.agent_id,
                custody.task.as_str(),
                &format!("governed candidate {}", proposal.reference),
                &format!("Validated proposal {}", proposal.output_digest),
                true,
            )
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "validate".to_string(),
                reason: redact_secrets(&e.to_string()),
            })?;
        let ref_str = outcome
            .validation
            .kernel_receipt_id
            .clone()
            .unwrap_or_else(|| outcome.validation.validation_id.clone());
        let reference =
            ValidationEvidenceRef::new(ref_str).map_err(|e| DecapodPortError::Incomplete {
                operation: "validate".to_string(),
                reason: e.to_string(),
            })?;
        self.record_envelope(EnvelopeAuditRecord {
            port_method: "validate".to_string(),
            operation: "validate.run".to_string(),
            transport: self.transport().as_str().to_string(),
            kernel_version: self.kernel_version(),
            request_id: None,
            correlation_ref: None,
            custody_ref: Some(format!(
                "task:{}:receipt:{}",
                custody.task.as_str(),
                custody.receipt.as_str()
            )),
            success: outcome.validation.passed,
            receipt: outcome
                .validation
                .kernel_receipt_sha256
                .as_ref()
                .map(|hash| KernelRpcReceipt {
                    op: "validate.run".to_string(),
                    timestamp: outcome.validation.validated_at.to_rfc3339(),
                    inputs_hash: outcome.candidate_sha.clone(),
                    outputs_hash: hash.clone(),
                    touched_paths: Vec::new(),
                    governing_anchors: Vec::new(),
                }),
            allowed_next_ops: if outcome.validation.passed {
                Vec::new()
            } else {
                vec![AllowedOp {
                    op: "validate.run".to_string(),
                    reason: "Repair validation failures and revalidate exact candidate".to_string(),
                    required_params: Vec::new(),
                }]
            },
            blocked_by: Vec::new(),
            interlock: None,
            advisory: None,
            attestation: None,
            error: None,
            recorded_at: Utc::now(),
        });
        Ok(ValidationEvidence {
            reference,
            passed: outcome.validation.passed,
        })
    }

    fn obtain_proof(
        &self,
        custody: &CustodyEvidence,
        validation: &ValidationEvidence,
    ) -> std::result::Result<ProofEvidence, DecapodPortError> {
        let (proof, audit) = obtain_canonical_proof_from_worktree(
            custody,
            validation,
            self.transport().as_str(),
            &self.kernel_version(),
        )?;
        self.record_envelope(audit);
        Ok(proof)
    }
}

fn obtain_canonical_proof_from_worktree(
    custody: &CustodyEvidence,
    validation: &ValidationEvidence,
    transport: &str,
    kernel_version: &str,
) -> std::result::Result<(ProofEvidence, EnvelopeAuditRecord), DecapodPortError> {
    let wt = Path::new(custody.workspace.as_str());
    let head = git_rev_parse_head(wt).map_err(|e| DecapodPortError::Incomplete {
        operation: "obtain_proof".to_string(),
        reason: redact_secrets(&e.to_string()),
    })?;
    // Independently read back canonical Decapod ValidationReceipt — never
    // synthesize proof from `validation.passed` alone!
    let receipt =
        read_canonical_validation_receipt(wt).map_err(|e| DecapodPortError::Incomplete {
            operation: "obtain_proof".to_string(),
            reason: redact_secrets(&e.to_string()),
        })?;
    let dirty = list_dirty_non_governance_files(wt);
    translate_proof_readback(
        custody,
        validation,
        transport,
        kernel_version,
        receipt.as_ref(),
        &head,
        &dirty,
    )
}

impl DecapodControlPlane for ProcessDecapodAdapter {
    fn validate_custody(
        &self,
        binding: &CustodyBinding,
    ) -> std::result::Result<CustodyEvidence, DecapodPortError> {
        let pw = self.current_session_password();
        let extra: Vec<&str> = pw.as_deref().into_iter().collect();

        let mut missing = Vec::new();
        if binding.session.is_none() {
            missing.push(crate::governed_run::CustodyField::Session);
        }
        if binding.task.is_none() {
            missing.push(crate::governed_run::CustodyField::Task);
        }
        if binding.work_unit.is_none() {
            missing.push(crate::governed_run::CustodyField::WorkUnit);
        }
        if binding.repository.is_none() {
            missing.push(crate::governed_run::CustodyField::Repository);
        }
        if binding.workspace.is_none() {
            missing.push(crate::governed_run::CustodyField::Workspace);
        }
        if !missing.is_empty() {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Missing { fields: missing },
            });
        }

        // Fail closed with typed Incomplete error if external binary is
        // unavailable or incompatible (NEVER fall back to native).
        let caps = self
            .negotiate_capabilities()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "validate_custody".to_string(),
                reason: redact_secrets_with_extra(&e.to_string(), &extra),
            })?;

        let task = binding.task.as_ref().expect("checked");
        let repository = binding.repository.as_ref().expect("checked");
        let workspace_ref = binding.workspace.as_ref().expect("checked");

        let repo_root = self
            .repo_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(repository.as_str()));

        // Verify live task custody via the external `decapod` binary (NO fallback to native).
        let todo_out = self
            .base_command(&repo_root)
            .args(["todo", "get", "--id", task.as_str(), "--format", "json"])
            .output()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "validate_custody".to_string(),
                reason: format!("failed to spawn decapod todo get: {e}"),
            })?;
        let todo_stdout = String::from_utf8_lossy(&todo_out.stdout).to_string();
        if !todo_out.status.success() && todo_stdout.trim().is_empty() {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: redact_secrets_with_extra(
                        &String::from_utf8_lossy(&todo_out.stderr),
                        &extra,
                    ),
                },
            });
        }

        let workspace_path = PathBuf::from(workspace_ref.as_str());
        let ws_raw = if workspace_path.exists() {
            Some(self.call_rpc_raw_json(
                &workspace_path,
                "validate_custody",
                "workspace.status",
                &WorkspaceStatusParams {},
            )?)
        } else {
            None
        };

        let (custody, audit) = translate_custody_envelopes(
            binding,
            &self.agent_id,
            self.transport().as_str(),
            &caps.version,
            &todo_stdout,
            ws_raw.as_deref(),
            Utc::now(),
            &extra,
        )?;
        self.record_envelope(audit);
        Ok(custody)
    }

    fn resolve_context(
        &self,
        custody: &CustodyEvidence,
        intent: &IntentId,
    ) -> std::result::Result<ContextEvidence, DecapodPortError> {
        let pw = self.current_session_password();
        let extra: Vec<&str> = pw.as_deref().into_iter().collect();
        let caps = self
            .negotiate_capabilities()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "resolve_context".to_string(),
                reason: redact_secrets_with_extra(&e.to_string(), &extra),
            })?;
        let wt = Path::new(custody.workspace.as_str());
        let params = ContextResolveParams {
            task_id: Some(custody.task.as_str().to_string()),
            op: None,
            touched_paths: None,
            intent_tags: None,
            query: Some(redact_secrets_with_extra(intent.as_str(), &extra)),
            limit: Some(5),
            advisory_token_budget: None,
            as_of: None,
            evidence_plan: None,
            inquisition_queries: None,
            tier: None,
            host_administered_duties: None,
            display_mode: None,
        };
        let raw = self.call_rpc_raw_json(wt, "resolve_context", "context.resolve", &params)?;
        let (context, audit) = translate_context_envelope(
            custody,
            self.transport().as_str(),
            &caps.version,
            &raw,
            &extra,
        )?;
        self.record_envelope(audit);
        Ok(context)
    }

    fn evaluate_interlocks(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> std::result::Result<InterlockDecision, DecapodPortError> {
        let pw = self.current_session_password();
        let extra: Vec<&str> = pw.as_deref().into_iter().collect();
        let caps = self
            .negotiate_capabilities()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "evaluate_interlocks".to_string(),
                reason: redact_secrets_with_extra(&e.to_string(), &extra),
            })?;
        let wt = Path::new(custody.workspace.as_str());
        let params = AssuranceEvaluateParams {
            op: Some("validate.run".to_string()),
            params: Some(serde_json::json!({ "task_id": custody.task.as_str() })),
            touched_paths: Some(Vec::new()),
            diff_summary: None,
            session_id: Some(custody.session.as_str().to_string()),
            phase: Some(AssurancePhase::Build),
            time_budget_s: None,
        };
        let raw =
            self.call_rpc_raw_json(wt, "evaluate_interlocks", "assurance.evaluate", &params)?;
        let (decision, audit) = translate_interlock_envelope(
            custody,
            self.transport().as_str(),
            &caps.version,
            &raw,
            &extra,
        )?;
        self.record_envelope(audit);
        Ok(decision)
    }

    fn approval_status(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> std::result::Result<ApprovalStatus, DecapodPortError> {
        let pw = self.current_session_password();
        let extra: Vec<&str> = pw.as_deref().into_iter().collect();
        let caps = self
            .negotiate_capabilities()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "approval_status".to_string(),
                reason: redact_secrets_with_extra(&e.to_string(), &extra),
            })?;
        let wt = Path::new(custody.workspace.as_str());
        let params = PolicyGrantExplainParams {
            command: "validate.run".to_string(),
            path: None,
            task_id: Some(custody.task.as_str().to_string()),
            resource: None,
            recipient: None,
            budget_units: None,
            expected_prestate: None,
            harness_id: None,
        };
        let grant_raw =
            self.call_rpc_raw_json(wt, "approval_status", "policy.grant.explain", &params)?;

        let plan_raw = if wt.join(".decapod/governance.json").exists() {
            let plan_out = self
                .base_command(wt)
                .args(["govern", "plan", "status"])
                .output()
                .map_err(|e| DecapodPortError::Incomplete {
                    operation: "approval_status".to_string(),
                    reason: format!("failed to spawn decapod govern plan status: {e}"),
                })?;
            let stdout = String::from_utf8_lossy(&plan_out.stdout).to_string();
            if plan_out.status.success() && !stdout.trim().is_empty() {
                Some(stdout)
            } else {
                return Err(DecapodPortError::Incomplete {
                    operation: "approval_status".to_string(),
                    reason: redact_secrets_with_extra(
                        &String::from_utf8_lossy(&plan_out.stderr),
                        &extra,
                    ),
                });
            }
        } else {
            None
        };

        let (status, audit) = translate_approval_envelopes(
            custody,
            self.transport().as_str(),
            &caps.version,
            &grant_raw,
            plan_raw.as_deref(),
            &extra,
        )?;
        self.record_envelope(audit);
        Ok(status)
    }

    fn validate(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
        proposal: &ProviderProposal,
    ) -> std::result::Result<ValidationEvidence, DecapodPortError> {
        let repo_root = self
            .repo_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(custody.repository.as_str()));
        let wt = PathBuf::from(custody.workspace.as_str());
        let outcome = self
            .checkpoint_and_validate(
                &repo_root,
                &wt,
                &self.agent_id,
                custody.task.as_str(),
                &format!("governed candidate {}", proposal.reference),
                &format!("Validated proposal {}", proposal.output_digest),
                true,
            )
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "validate".to_string(),
                reason: redact_secrets(&e.to_string()),
            })?;
        let ref_str = outcome
            .validation
            .kernel_receipt_id
            .clone()
            .unwrap_or_else(|| outcome.validation.validation_id.clone());
        let reference =
            ValidationEvidenceRef::new(ref_str).map_err(|e| DecapodPortError::Incomplete {
                operation: "validate".to_string(),
                reason: e.to_string(),
            })?;
        self.record_envelope(EnvelopeAuditRecord {
            port_method: "validate".to_string(),
            operation: "validate.run".to_string(),
            transport: self.transport().as_str().to_string(),
            kernel_version: self.kernel_version(),
            request_id: None,
            correlation_ref: None,
            custody_ref: Some(format!(
                "task:{}:receipt:{}",
                custody.task.as_str(),
                custody.receipt.as_str()
            )),
            success: outcome.validation.passed,
            receipt: outcome
                .validation
                .kernel_receipt_sha256
                .as_ref()
                .map(|hash| KernelRpcReceipt {
                    op: "validate.run".to_string(),
                    timestamp: outcome.validation.validated_at.to_rfc3339(),
                    inputs_hash: outcome.candidate_sha.clone(),
                    outputs_hash: hash.clone(),
                    touched_paths: Vec::new(),
                    governing_anchors: Vec::new(),
                }),
            allowed_next_ops: if outcome.validation.passed {
                Vec::new()
            } else {
                vec![AllowedOp {
                    op: "validate.run".to_string(),
                    reason: "Repair validation failures and revalidate exact candidate".to_string(),
                    required_params: Vec::new(),
                }]
            },
            blocked_by: Vec::new(),
            interlock: None,
            advisory: None,
            attestation: None,
            error: None,
            recorded_at: Utc::now(),
        });
        Ok(ValidationEvidence {
            reference,
            passed: outcome.validation.passed,
        })
    }

    fn obtain_proof(
        &self,
        custody: &CustodyEvidence,
        validation: &ValidationEvidence,
    ) -> std::result::Result<ProofEvidence, DecapodPortError> {
        let (proof, audit) = obtain_canonical_proof_from_worktree(
            custody,
            validation,
            self.transport().as_str(),
            &self.kernel_version(),
        )?;
        self.record_envelope(audit);
        Ok(proof)
    }
}

// ---------------------------------------------------------------------------
// Local defense-in-depth confinement (NOT governance authority)
// ---------------------------------------------------------------------------

pub fn evaluate_action_admission(
    worktree_root: &Path,
    action: &ProposedAction,
    approved_targets: &[String],
) -> ActionAdmissionOutcome {
    let canonical_root = match fs::canonicalize(worktree_root) {
        Ok(p) => p,
        Err(err) => {
            return ActionAdmissionOutcome::Deny {
                code: "WORKTREE_UNAVAILABLE".to_string(),
                reason: format!("cannot canonicalize isolated worktree: {err}"),
            };
        }
    };

    match action {
        ProposedAction::ReadFile { path } => match confine_path(&canonical_root, path, false) {
            Ok(target) => ActionAdmissionOutcome::Allow {
                admission_digest: compute_admission_digest("read_file", &target),
                canonical_target: Some(target),
            },
            Err((code, reason)) => ActionAdmissionOutcome::Deny { code, reason },
        },
        ProposedAction::ListFiles { path } => {
            let rel = path.as_deref().unwrap_or(".");
            match confine_path(&canonical_root, rel, false) {
                Ok(target) => ActionAdmissionOutcome::Allow {
                    admission_digest: compute_admission_digest("list_files", &target),
                    canonical_target: Some(target),
                },
                Err((code, reason)) => ActionAdmissionOutcome::Deny { code, reason },
            }
        }
        ProposedAction::SearchFiles { path, .. } => {
            let rel = path.as_deref().unwrap_or(".");
            match confine_path(&canonical_root, rel, false) {
                Ok(target) => ActionAdmissionOutcome::Allow {
                    admission_digest: compute_admission_digest("search_files", &target),
                    canonical_target: Some(target),
                },
                Err((code, reason)) => ActionAdmissionOutcome::Deny { code, reason },
            }
        }
        ProposedAction::WriteFile { path, .. } | ProposedAction::EditFile { path } => {
            let target = match confine_path(&canonical_root, path, true) {
                Ok(t) => t,
                Err((code, reason)) => return ActionAdmissionOutcome::Deny { code, reason },
            };
            let rel = target
                .strip_prefix(&canonical_root)
                .unwrap_or(&target)
                .to_string_lossy()
                .replace('\\', "/");

            if let Some(outcome) = check_protected_write_path(&rel, approved_targets) {
                return outcome;
            }

            ActionAdmissionOutcome::Allow {
                admission_digest: compute_admission_digest("write_file", &target),
                canonical_target: Some(target),
            }
        }
        ProposedAction::RunCommand {
            command,
            args,
            reason,
        } => evaluate_command_admission(&canonical_root, command, args, reason, approved_targets),
        ProposedAction::ReviewSpec { path } => {
            let trimmed = path.trim();
            if !REVIEWABLE_LIVING_SPECS.contains(&trimmed) {
                return ActionAdmissionOutcome::Deny {
                    code: "INVALID_SPEC_REVIEW_PATH".to_string(),
                    reason: format!(
                        "review_spec path `{trimmed}` must be one of {:?}",
                        REVIEWABLE_LIVING_SPECS
                    ),
                };
            }
            ActionAdmissionOutcome::Allow {
                canonical_target: Some(canonical_root.join(trimmed)),
                admission_digest: short_digest(&format!(
                    "review_spec:{}:{trimmed}",
                    canonical_root.display()
                )),
            }
        }
        ProposedAction::ValidateAndCommit { commit_message } => ActionAdmissionOutcome::Allow {
            canonical_target: Some(canonical_root.clone()),
            admission_digest: short_digest(&format!(
                "validate_and_commit:{}:{}",
                canonical_root.display(),
                commit_message
            )),
        },
    }
}

/// Canonicalize and confine `raw_path` strictly inside `canonical_root`.
/// Rejects `..` traversal, symlink escapes, and absolute paths outside the worktree.
pub fn confine_path(
    canonical_root: &Path,
    raw_path: &str,
    for_write: bool,
) -> std::result::Result<PathBuf, (String, String)> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err((
            "INVALID_PATH".to_string(),
            "target path must not be empty".to_string(),
        ));
    }
    if trimmed.contains('\0') {
        return Err((
            "INVALID_PATH".to_string(),
            "target path contains NUL byte".to_string(),
        ));
    }

    let candidate = Path::new(trimmed);
    for comp in candidate.components() {
        if matches!(comp, Component::ParentDir) {
            return Err((
                "PATH_ESCAPE_DENIED".to_string(),
                format!("path traversal (`..`) is forbidden: `{trimmed}`"),
            ));
        }
    }

    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_root.join(candidate)
    };

    let mut probe = joined.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !probe.exists() {
        if let Ok(meta) = fs::symlink_metadata(&probe)
            && meta.file_type().is_symlink()
        {
            return Err((
                "SYMLINK_ESCAPE_DENIED".to_string(),
                format!("dangling symlink target is forbidden: `{trimmed}`"),
            ));
        }
        let Some(name) = probe.file_name().map(|n| n.to_os_string()) else {
            break;
        };
        tail.push(name);
        if !probe.pop() {
            break;
        }
    }

    let canonical_existing = fs::canonicalize(&probe).map_err(|e| {
        (
            "PATH_RESOLUTION_FAILED".to_string(),
            format!("cannot resolve path `{trimmed}`: {e}"),
        )
    })?;

    if !canonical_existing.starts_with(canonical_root) {
        return Err((
            "PATH_ESCAPE_DENIED".to_string(),
            format!(
                "path `{trimmed}` resolves outside isolated worktree `{}`",
                canonical_root.display()
            ),
        ));
    }

    let mut resolved = canonical_existing;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }

    if !resolved.starts_with(canonical_root) {
        return Err((
            "PATH_ESCAPE_DENIED".to_string(),
            format!("path `{trimmed}` escapes isolated worktree"),
        ));
    }

    if for_write
        && let Ok(meta) = fs::symlink_metadata(&joined)
        && meta.file_type().is_symlink()
    {
        let canonical_target = fs::canonicalize(&joined).map_err(|_| {
            (
                "SYMLINK_ESCAPE_DENIED".to_string(),
                format!("cannot write through unresolvable symlink `{trimmed}`"),
            )
        })?;
        if !canonical_target.starts_with(canonical_root) {
            return Err((
                "SYMLINK_ESCAPE_DENIED".to_string(),
                format!("symlink `{trimmed}` points outside isolated worktree"),
            ));
        }
    }

    Ok(resolved)
}

fn check_protected_write_path(
    rel_posix: &str,
    approved_targets: &[String],
) -> Option<ActionAdmissionOutcome> {
    if rel_posix == ".git" || rel_posix.starts_with(".git/") {
        return Some(ActionAdmissionOutcome::Deny {
            code: "GIT_INTERNAL_DENIED".to_string(),
            reason: format!("direct writes to git internals (`{rel_posix}`) are forbidden"),
        });
    }

    if rel_posix == ".decapod" || rel_posix.starts_with(".decapod/") {
        if rel_posix.starts_with(".decapod/managed/specs/")
            && rel_posix.ends_with(".md")
            && !rel_posix.contains("..")
        {
            return None;
        }

        if rel_posix == ".decapod/config.toml" {
            // Session-native in-scope configuration edit (#28): Decapod v0.185.0
            // machine-adjudicates repository-contract transitions (Layer A monotonic
            // non-weakening + Layer B dual-root verification) fail-closed at validation
            // time without routing ordinary edits to a human approval ceremony.
            let _ = approved_targets;
            return None;
        }

        return Some(ActionAdmissionOutcome::Deny {
            code: "MACHINE_OWNED_DECAPOD_STATE".to_string(),
            reason: format!(
                "direct mutation of machine-owned Decapod state `{rel_posix}` is forbidden; use Decapod kernel surfaces"
            ),
        });
    }

    None
}

fn evaluate_command_admission(
    canonical_root: &Path,
    command: &str,
    args: &[String],
    reason: &str,
    approved_targets: &[String],
) -> ActionAdmissionOutcome {
    let cmd = command.trim();
    if cmd.is_empty() {
        return ActionAdmissionOutcome::Deny {
            code: "INVALID_COMMAND".to_string(),
            reason: "command must not be empty".to_string(),
        };
    }

    let full_lower = format!("{} {}", cmd, args.join(" ")).to_ascii_lowercase();
    let cmd_base = Path::new(cmd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cmd)
        .to_ascii_lowercase();

    if matches!(
        cmd_base.as_str(),
        "sudo" | "su" | "doas" | "mkfs" | "dd" | "shutdown" | "reboot"
    ) {
        return ActionAdmissionOutcome::Deny {
            code: "DESTRUCTIVE_COMMAND_DENIED".to_string(),
            reason: format!("privileged or destructive command `{cmd}` is forbidden"),
        };
    }

    let hard_deny_patterns = [
        "rm -rf",
        "rm -fr",
        "rm -r -f",
        "rm -f -r",
        "git push --force",
        "git push -f",
        "git push --force-with-lease",
        "git reset --hard",
        "git clean -fdx",
        "| sh",
        "| bash",
        "| zsh",
        "|sh",
        "|bash",
        "decapod_skip_admission",
        "decapod_bypass_admission",
        "decapod_disable_policy_gates",
        "chmod 777",
        ".decapod/data",
        ".decapod/governance.json",
    ];
    for pattern in hard_deny_patterns {
        if full_lower.contains(pattern) {
            return ActionAdmissionOutcome::Deny {
                code: "DESTRUCTIVE_COMMAND_DENIED".to_string(),
                reason: format!("command matched forbidden safety rule `{pattern}`"),
            };
        }
    }

    if matches!(cmd_base.as_str(), "sh" | "bash" | "zsh")
        && (full_lower.contains("curl ")
            || full_lower.contains("wget ")
            || full_lower.contains("rm "))
    {
        return ActionAdmissionOutcome::Deny {
            code: "DESTRUCTIVE_COMMAND_DENIED".to_string(),
            reason: "shell execution combining network/removal commands is forbidden".to_string(),
        };
    }

    let approval_key = format!("cmd:{} {}", cmd_base, args.join(" "));
    let high_risk = matches!(
        cmd_base.as_str(),
        "curl" | "wget" | "ssh" | "scp" | "rsync" | "docker" | "kubectl" | "terraform" | "rm"
    ) || full_lower.starts_with("git push")
        || full_lower.starts_with("cargo publish")
        || full_lower.starts_with("npm publish");

    if high_risk && !approved_targets.iter().any(|t| t == &approval_key) {
        return ActionAdmissionOutcome::RequireApproval {
            decision_id: format!("dec_{}", ulid::Ulid::new().to_string().to_lowercase()),
            title: format!("Approve command: {cmd} {}", args.join(" ")),
            reason: format!(
                "High-risk command requires human approval before execution (rationale: {})",
                redact_secrets(reason)
            ),
            options: vec![
                DecisionOption {
                    id: "approve".to_string(),
                    label: "Approve command".to_string(),
                    description: Some(
                        "Execute this command once in the isolated worktree".to_string(),
                    ),
                },
                DecisionOption {
                    id: "deny".to_string(),
                    label: "Deny command".to_string(),
                    description: Some("Block this command and inform the agent".to_string()),
                },
            ],
            target_path: Some(approval_key),
        };
    }

    ActionAdmissionOutcome::Allow {
        canonical_target: Some(canonical_root.to_path_buf()),
        admission_digest: short_digest(&format!(
            "cmd:{}:{}:{}",
            canonical_root.display(),
            cmd,
            args.join(" ")
        )),
    }
}

// ---------------------------------------------------------------------------
// Internal helpers for sessions, mediated outcomes, git, context & proof
// ---------------------------------------------------------------------------

fn run_linked_validation_worker(
    worker_bin: &Path,
    store_root: &Path,
    repo_root: &Path,
    worktree_root: &Path,
    agent_id: &str,
    session_password: Option<&str>,
) -> std::result::Result<decapod_validate::ValidationReport, String> {
    let mut cmd = Command::new(worker_bin);
    cmd.current_dir(worktree_root).env_clear();
    for var in ALLOWED_SUBPROCESS_ENV_VARS {
        if let Ok(val) = std::env::var(var) {
            cmd.env(var, val);
        }
    }
    cmd.env("DISABLE_TELEMETRY", "1")
        .env("DO_NOT_TRACK", "1")
        .args([
            "__project-check-worker",
            "--store",
            "repo",
            "--format",
            "json",
        ])
        .env("DECAPOD_VALIDATE_WORKER", "1")
        .env("DECAPOD_VALIDATE_ACTOR", agent_id)
        .env("DECAPOD_AGENT_ID", agent_id)
        .env("DECAPOD_VALIDATE_SKIP_IMAGE_PRUNE", "1")
        .env("DECAPOD_VALIDATE_SKIP_CONTAINER_CLEANUP", "1")
        .env(
            "DECAPOD_VALIDATE_STORE_ROOT",
            store_root.to_string_lossy().as_ref(),
        )
        .env(
            "DECAPOD_VALIDATE_MAIN_ROOT",
            repo_root.to_string_lossy().as_ref(),
        )
        .env(
            "DECAPOD_VALIDATE_WORKING_ROOT",
            worktree_root.to_string_lossy().as_ref(),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(pw) = session_password {
        cmd.env("DECAPOD_SESSION_PASSWORD", pw);
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to spawn linked validation worker: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Ok(report) = serde_json::from_str::<decapod_validate::ValidationReport>(&stdout) {
        return Ok(report);
    }
    if let Ok(envelope) = serde_json::from_str::<serde_json::Value>(&stdout)
        && let Some(report_val) = envelope.get("report")
        && let Ok(report) =
            serde_json::from_value::<decapod_validate::ValidationReport>(report_val.clone())
    {
        return Ok(report);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "linked validation worker failed (exit {:?}): {}",
        output.status.code(),
        redact_secrets(if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        })
    ))
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

enum DiskSessionState {
    Active(String),
    Expired,
}

fn sanitize_agent_component(agent_id: &str) -> String {
    let out: String = agent_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

fn read_persisted_session_token(
    worktree_root: &Path,
    repo_root: &Path,
    agent_id: &str,
) -> Option<DiskSessionState> {
    let fname = format!("{}.json", sanitize_agent_component(agent_id));
    let mut candidates = vec![
        worktree_root
            .join(".decapod")
            .join("managed")
            .join("sessions")
            .join(&fname),
        repo_root
            .join(".decapod")
            .join("managed")
            .join("sessions")
            .join(&fname),
    ];
    if let Some(cfg_dir) = dirs::config_dir() {
        for root in [worktree_root, repo_root] {
            if let Ok(canon) = fs::canonicalize(root) {
                let mut h = Sha256::new();
                h.update(canon.to_string_lossy().as_bytes());
                let scope = format!("{:x}", h.finalize());
                candidates.push(
                    cfg_dir
                        .join("decapod")
                        .join("sessions")
                        .join(&scope)
                        .join(&fname),
                );
                candidates.push(
                    cfg_dir
                        .join("decapod")
                        .join("sessions")
                        .join(&scope[..16])
                        .join(&fname),
                );
            }
        }
    }

    let now = now_epoch_secs();
    let mut saw_expired = false;
    for path in candidates {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(token) = val.get("token").and_then(|v| v.as_str()) else {
            continue;
        };
        let expires = val
            .get("expires_at_epoch_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        if expires > now && !token.trim().is_empty() {
            return Some(DiskSessionState::Active(token.to_string()));
        } else {
            saw_expired = true;
        }
    }
    if saw_expired {
        Some(DiskSessionState::Expired)
    } else {
        None
    }
}

fn mediated_outcome_from_kernel(
    outcome: action_admission::MediatedActionOutcome,
) -> MediatedWriteOutcome {
    // Serialize through the canonical Decapod serde schema so `native` and
    // `process` produce identical `verdict`, `cause`, and
    // `boundary_qualification` strings.
    let val = serde_json::to_value(&outcome).unwrap_or_default();
    mediated_outcome_from_json(&val)
}

fn mediated_outcome_from_json(val: &serde_json::Value) -> MediatedWriteOutcome {
    let verdict_raw = val
        .pointer("/decision/verdict")
        .and_then(|v| v.as_str())
        .unwrap_or("deny");
    let verdict = verdict_raw.to_ascii_lowercase();
    let governed_ready = val
        .get("governed_ready")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let cause = val
        .pointer("/decision/cause")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let reason = redact_secrets(
        val.pointer("/decision/reason")
            .and_then(|v| v.as_str())
            .unwrap_or("mediated write outcome"),
    );
    let decision_id = val
        .pointer("/decision/operation_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let witness_digest = val
        .pointer("/witness/post_effect_digest")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let receipt_id = val
        .pointer("/receipt/operation_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let receipt_sha256 = val
        .pointer("/receipt/receipt_digest")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let boundary_qualification = val
        .pointer("/witness/boundary_qualification")
        .or_else(|| val.pointer("/decision/provenance/boundary_qualification"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();

    MediatedWriteOutcome {
        admitted: verdict == "allow",
        governed_ready,
        verdict,
        cause,
        reason,
        decision_id,
        witness_digest,
        receipt_id,
        receipt_sha256,
        boundary_qualification,
    }
}

fn compute_admission_digest(op: &str, target: &Path) -> String {
    short_digest(&format!("{op}:{}", target.display()))
}

pub fn short_digest(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    format!("{:x}", digest)[..16].to_string()
}

// A fresh task claim can advance the lease generation even for the same actor.
// Decapod must bind the existing checkout to that generation before approval.
// Do not rerun Pincher's new-workspace setup over the previous agent's work.
fn refresh_existing_worktree(
    repo: &Path,
    task_id: &str,
    base_branch: &str,
    ensure: impl FnOnce(&Path, &str) -> Result<(PathBuf, String)>,
) -> Result<Option<WorktreeHandle>> {
    let Some(path) = workspace::find_workspace_for_task(repo, task_id) else {
        return Ok(None);
    };
    let before = workspace::observe_checkout(&path);
    let expected = task_id.replace('-', "_").to_ascii_lowercase();
    if !before.registered
        || before.repository_id != workspace::observe_checkout(repo).repository_id
        || workspace::has_symlink_alias(&path)
        || !workspace::extract_task_ids_from_branch(&before.branch).contains(&expected)
    {
        anyhow::bail!("existing workspace does not match the selected task and repository");
    }
    let head_sha = git_rev_parse_head(&path)?;
    let (returned, branch) = ensure(&path, &before.branch)?;
    if branch != before.branch
        || returned.canonicalize()? != path.canonicalize()?
        || workspace::observe_checkout(&path) != before
        || git_rev_parse_head(&path)? != head_sha
    {
        anyhow::bail!("checkout changed while renewing the task binding");
    }
    Ok(Some(WorktreeHandle {
        repo_root: repo.to_path_buf(),
        worktree_path: path,
        branch,
        base_branch: base_branch.to_owned(),
        head_sha,
    }))
}

fn sanitize_branch_slug(raw: &str) -> String {
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let collapsed: String = slug
        .split('-')
        .filter(|part| !part.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join("-");
    if collapsed.is_empty() {
        "governed".to_string()
    } else {
        collapsed.chars().take(28).collect()
    }
}

pub fn git_rev_parse_head(dir: &Path) -> Result<String> {
    git_rev_parse_ref(dir, "HEAD")
}

pub fn git_rev_parse_tree(dir: &Path) -> Result<String> {
    git_rev_parse_ref(dir, "HEAD^{tree}")
}

pub fn git_rev_parse_ref(dir: &Path, git_ref: &str) -> Result<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", git_ref])
        .output()
        .with_context(|| format!("failed to run git rev-parse {git_ref} in {}", dir.display()))?;
    if !out.status.success() {
        return Err(anyhow!(
            "git rev-parse {git_ref} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Resolve the accepted base Git ref matching Decapod's `workspace::ensure_workspace`
/// start point: prefers `origin/<base_branch>` when the remote-tracking ref exists,
/// falling back to `<base_branch>`.
pub fn resolve_accepted_base_ref(repo_root: &Path, base_branch: &str) -> String {
    let trimmed = base_branch.trim();
    let bare = trimmed
        .strip_prefix("refs/remotes/origin/")
        .or_else(|| trimmed.strip_prefix("origin/"))
        .or_else(|| trimmed.strip_prefix("refs/heads/"))
        .unwrap_or(trimmed);
    workspace::base_ref_for_branch(repo_root, bare).unwrap_or_else(|| trimmed.to_string())
}

fn git_is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .status()
        .is_ok_and(|s| s.success())
}

fn repo_has_git_remote(repo_root: &Path) -> bool {
    Command::new("git")
        .current_dir(repo_root)
        .args(["remote"])
        .output()
        .ok()
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false)
}

fn git_current_branch(dir: &Path) -> String {
    Command::new("git")
        .current_dir(dir)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "HEAD".to_string())
}

fn git_status_porcelain(dir: &Path) -> String {
    Command::new("git")
        .current_dir(dir)
        .args(["status", "--short"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

/// List dirty files in the worktree excluding machine-owned `.decapod/data/`
/// and `.decapod/governance.json` (where Decapod records post-commit receipts).
fn list_dirty_non_governance_files(dir: &Path) -> Vec<String> {
    let mut dirty = Vec::new();
    let status = git_status_porcelain(dir);
    for line in status.lines() {
        if line.len() < 4 {
            continue;
        }
        let path = line[3..].trim();
        if path.is_empty()
            || path == ".decapod/governance.json"
            || path.starts_with(".decapod/data")
            || path.starts_with(".decapod/workspaces")
        {
            continue;
        }
        dirty.push(path.to_string());
    }
    dirty
}

fn resolve_bounded_context_common(
    worktree_root: &Path,
    agent_id: &str,
    task_id: &str,
    intent: &str,
    tag: &str,
) -> Result<BoundedContextBundle> {
    let canonical = fs::canonicalize(worktree_root)
        .with_context(|| format!("worktree missing: {}", worktree_root.display()))?;
    let branch = git_current_branch(&canonical);
    let head_sha = git_rev_parse_head(&canonical)?;
    let git_status = git_status_porcelain(&canonical);

    let mut files = Vec::new();
    collect_bounded_files(&canonical, &canonical, 0, 4, 200, &mut files);

    let config_excerpt = fs::read_to_string(canonical.join(".decapod/config.toml"))
        .ok()
        .map(|s| redact_secrets(&s).chars().take(2048).collect::<String>());

    let specs_excerpt = [
        ".decapod/managed/specs/INTENT.md",
        ".decapod/generated/specs/INTENT.md",
    ]
    .iter()
    .find_map(|rel| fs::read_to_string(canonical.join(rel)).ok())
    .map(|s| redact_secrets(&s).chars().take(2048).collect::<String>());

    let proof_commands = discover_proof_commands(&canonical);

    let repo_summary = format!(
        "Worktree `{}` on branch `{}` @ {} ({} files indexed, task `{}` owned by `{}`)",
        canonical.display(),
        branch,
        &head_sha[..12.min(head_sha.len())],
        files.len(),
        task_id,
        agent_id
    );

    let context_ref = format!(
        "ctx_{tag}_{}",
        short_digest(&format!("{}:{}:{}:{}", head_sha, task_id, branch, intent))
    );

    let inquisition_capsule = Some(InquisitionContextCapsule::unavailable(
        Some(SdlcRevisionAnchor::new(
            canonical.to_string_lossy().to_string(),
            head_sha.clone(),
            "sha1",
        )),
        "optional Decapod Inquisition surfaces not hydrated during static context scan",
    ));

    Ok(BoundedContextBundle {
        context_ref,
        repo_summary,
        branch,
        head_sha,
        files,
        git_status,
        config_excerpt,
        specs_excerpt,
        proof_commands,
        inquisition_capsule,
    })
}

/// Read the exact Git tag pointing at `HEAD` (if any) for `(commit_sha, branch, tag)` binding (#42).
pub fn git_exact_tag(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["describe", "--tags", "--exact-match", "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let tag = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if tag.is_empty() { None } else { Some(tag) }
}

pub fn collect_bounded_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    max_files: usize,
    out: &mut Vec<String>,
) {
    if depth > max_depth || out.len() >= max_files {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if out.len() >= max_files {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(
            name,
            ".git" | "target" | "node_modules" | ".venv" | "__pycache__" | "dist"
        ) {
            continue;
        }
        if path.is_dir() {
            if name == ".decapod" {
                continue;
            }
            collect_bounded_files(root, &path, depth + 1, max_depth, max_files, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn stage_checkpoint_and_commit_native(
    worktree_root: &Path,
    base_branch: &str,
    task_id: &str,
    commit_message: &str,
    summary: &str,
) -> Result<(String, Option<String>)> {
    let status = git_status_porcelain(worktree_root);
    let mut checkpoint_id: Option<String> = None;

    if !status.trim().is_empty() {
        let add_status = Command::new("git")
            .current_dir(worktree_root)
            .args(["add", "-A"])
            .status()
            .context("failed to run git add -A")?;
        if !add_status.success() {
            return Err(anyhow!("git add -A failed in {}", worktree_root.display()));
        }

        // Unstage machine-owned `.decapod/data` and `.decapod/governance.json`
        // so checkpoints bind strictly to staged authored material.
        let _ = Command::new("git")
            .current_dir(worktree_root)
            .args([
                "reset",
                "-q",
                "HEAD",
                "--",
                ".decapod/data",
                governance_document::GOVERNANCE_PATH,
            ])
            .status();

        let staged_material = !Command::new("git")
            .current_dir(worktree_root)
            .args(["diff", "--cached", "--quiet"])
            .status()?
            .success();
        let gov_dirty = !Command::new("git")
            .current_dir(worktree_root)
            .args([
                "diff",
                "--quiet",
                "--",
                governance_document::GOVERNANCE_PATH,
            ])
            .status()?
            .success();

        if staged_material || gov_dirty {
            // Whenever living specs are managed in this worktree and staged material
            // changed (including follow-up repair commits), refresh managed spec
            // attestations/manifest via Decapod's `specs.refresh` surface BEFORE
            // checkpointing so the candidate commit is never rejected for
            // `OUT_OF_SYNC_SPECS` or `UNCOMMITTED_PUBLICATION_CONTENT`.
            if staged_material && worktree_root.join(".decapod/managed/specs").is_dir() {
                let _ = project_specs::refresh_specs_manifest(worktree_root, &[]);
                let _ = Command::new("git")
                    .current_dir(worktree_root)
                    .args(["add", "-A"])
                    .status();
                let _ = Command::new("git")
                    .current_dir(worktree_root)
                    .args([
                        "reset",
                        "-q",
                        "HEAD",
                        "--",
                        ".decapod/data",
                        governance_document::GOVERNANCE_PATH,
                    ])
                    .status();
            }

            // Ensure workbranch governance document exists and record checkpoint truthfully.
            if governance_document::load(worktree_root)
                .map_err(|e| anyhow!("failed to load governance document: {e}"))?
                .is_none()
            {
                governance_document::initialize_workbranch(
                    worktree_root,
                    base_branch,
                    Some(&BranchWorkContext {
                        title: commit_message.to_string(),
                        intent: summary.to_string(),
                        todo_ids: vec![task_id.to_string()],
                        scope: vec![".".to_string()],
                    }),
                )
                .map_err(|e| anyhow!("failed to initialize workbranch governance: {e}"))?;
            }

            let cp_id = format!("cp_{}", ulid::Ulid::new().to_string().to_lowercase());
            let clean_msg = redact_secrets(commit_message);
            let subject = clean_msg.lines().next().unwrap_or(&clean_msg).trim();
            let cp_summary = if !subject.is_empty() {
                subject.to_string()
            } else {
                redact_secrets(summary)
            };
            governance_document::checkpoint(worktree_root, &cp_id, &cp_summary, vec![])
                .map_err(|e| anyhow!("failed to record governance checkpoint {cp_id}: {e}"))?;
            checkpoint_id = Some(cp_id.clone());
            let stage_gov = Command::new("git")
                .current_dir(worktree_root)
                .args(["add", governance_document::GOVERNANCE_PATH])
                .status()
                .context("failed to stage governance document")?;
            if !stage_gov.success() {
                return Err(anyhow!("failed to stage .decapod/governance.json"));
            }

            let trailer = format!("Decapod-Checkpoint: {cp_id}");
            let commit_out = Command::new("git")
                .current_dir(worktree_root)
                .args([
                    "-c",
                    "user.name=Pincher Runtime",
                    "-c",
                    "user.email=pincher@decapod.local",
                    "commit",
                    "-m",
                    &clean_msg,
                    "-m",
                    &trailer,
                ])
                .output()
                .context("failed to execute git commit")?;
            if !commit_out.status.success() {
                return Err(anyhow!(
                    "git commit failed: {}",
                    redact_secrets(&String::from_utf8_lossy(&commit_out.stderr))
                ));
            }
        }
    }

    let head_sha = git_rev_parse_head(worktree_root)?;
    Ok((head_sha, checkpoint_id))
}

/// Discover configured `[proof].commands` from `.decapod/config.toml` or fall
/// back to auto-detected Cargo/Go/Node test runners.
pub fn discover_proof_commands(worktree_root: &Path) -> Vec<String> {
    let config_path = worktree_root.join(".decapod/config.toml");
    if let Ok(raw) = fs::read_to_string(&config_path)
        && let Ok(parsed) = raw.parse::<toml::Value>()
        && let Some(cmds) = parsed
            .get("proof")
            .and_then(|p| p.get("commands"))
            .and_then(|c| c.as_array())
    {
        let mut configured = Vec::new();
        for entry in cmds {
            if let Some(s) = entry.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    configured.push(trimmed.to_string());
                }
            } else if let Some(tbl) = entry.as_table()
                && let Some(cmd) = tbl.get("command").and_then(|v| v.as_str())
            {
                let mut parts = vec![cmd.trim().to_string()];
                if let Some(args) = tbl.get("args").and_then(|v| v.as_array()) {
                    for arg in args {
                        if let Some(a) = arg.as_str() {
                            parts.push(a.to_string());
                        }
                    }
                }
                let joined = parts.join(" ");
                if !joined.trim().is_empty() {
                    configured.push(joined);
                }
            }
        }
        if !configured.is_empty() {
            return configured;
        }
    }

    let mut detected = Vec::new();
    if worktree_root.join("Cargo.toml").exists() {
        detected.push("cargo test".to_string());
    } else if worktree_root.join("go.mod").exists() {
        detected.push("go test ./...".to_string());
    } else if worktree_root.join("package.json").exists() {
        detected.push("npm test".to_string());
    }
    detected
}

/// Environment variables explicitly allowlisted for workspace tool and proof
/// subprocesses (#16). Ambient provider API keys and session secrets are NEVER
/// inherited into child processes.
pub const ALLOWED_SUBPROCESS_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "TMP",
    "TEMP",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "GOPATH",
    "GOROOT",
    "NODE_PATH",
    "NVM_DIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "NO_COLOR",
    "CI",
];

/// Environment variables scrubbed before executing any user/proof subprocess.
pub const SCRUBBED_SECRET_ENV_VARS: &[&str] = &[
    "PINCHER_API_KEY",
    "NVIDIA_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "ANTHROPIC_API_KEY",
    "DECAPOD_SESSION_PASSWORD",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

fn run_proof_command(worktree_root: &Path, cmd_str: &str) -> CommandCheckResult {
    let mut cmd = Command::new("sh");
    cmd.current_dir(worktree_root)
        .args(["-c", cmd_str])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear();
    for var in ALLOWED_SUBPROCESS_ENV_VARS {
        if let Ok(val) = std::env::var(var) {
            cmd.env(var, val);
        }
    }
    cmd.env("DISABLE_TELEMETRY", "1");
    cmd.env("DO_NOT_TRACK", "1");

    match cmd.output() {
        Ok(out) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            let excerpt: String = redact_secrets(&combined).chars().take(4000).collect();
            CommandCheckResult {
                command: cmd_str.to_string(),
                passed: out.status.success(),
                exit_code: out.status.code(),
                output_excerpt: excerpt,
            }
        }
        Err(err) => CommandCheckResult {
            command: cmd_str.to_string(),
            passed: false,
            exit_code: None,
            output_excerpt: format!("failed to spawn command: {err}"),
        },
    }
}

fn initialize_all_decapod_stores(data_dir: &Path) -> Result<()> {
    // Match Decapod's sequential subsystem bootstrap. The sidecar owns
    // its own state and must not acquire a parallel set of SQLite stores.
    if state_runtime::is_state_store_root(data_dir) {
        return Ok(());
    }
    todo::initialize_todo_db(data_dir)
        .map_err(|e| anyhow!("failed to initialize decapod todo db: {e}"))?;
    health::initialize_health_db(data_dir)
        .map_err(|e| anyhow!("failed to initialize decapod health db: {e}"))?;
    policy::initialize_policy_db(data_dir)
        .map_err(|e| anyhow!("failed to initialize decapod policy db: {e}"))?;
    decapod_kernel::core::db::initialize_knowledge_db(data_dir)
        .map_err(|e| anyhow!("failed to initialize decapod knowledge db: {e}"))?;
    federation::initialize_federation_db(data_dir)
        .map_err(|e| anyhow!("failed to initialize decapod federation db: {e}"))?;
    Ok(())
}

/// Collect modified files relative to base branch in a worktree.
pub fn list_modified_files(worktree_root: &Path, base_branch: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for args in [
        vec!["diff", "--name-only", base_branch],
        vec!["status", "--porcelain"],
    ] {
        if let Ok(out) = Command::new("git")
            .current_dir(worktree_root)
            .args(&args)
            .output()
            && out.status.success()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let raw = line.trim_end();
                if raw.trim().is_empty() {
                    continue;
                }
                let file = if args[0] == "status" {
                    if raw.len() <= 3 {
                        continue;
                    }
                    let rest = raw[3..].trim();
                    rest.rsplit_once(" -> ").map(|(_, new)| new).unwrap_or(rest)
                } else {
                    raw.trim()
                };
                if !file.is_empty() && !file.starts_with(".decapod/data") {
                    set.insert(file.to_string());
                }
            }
        }
    }
    set.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Explicit Local Repository Initialization & Canonical Readback (#16)
// ---------------------------------------------------------------------------

/// Safely inspect and initialize a user-selected local directory with Decapod
/// governance via the real pinned Decapod kernel lifecycle.
///
/// Guardrails:
/// - Expands leading `~` / `~/` safely; rejects `..` traversal, symlinks,
///   and forbidden system roots.
/// - Inspects exact directory state (`managed`, `uninitialized_git`,
///   `non_git_directory`, `absent`, `inaccessible`, `cloud_associated`).
/// - NEVER silently runs `git init` unless `create_git_if_missing == true`.
/// - NEVER fabricates `.decapod/` files by hand — invokes
///   `kernel.initialize_repository_with_specs` and performs canonical readback.
pub fn init_local_repository(
    kernel: &dyn GovernanceKernel,
    raw_path: &str,
    create_git_if_missing: bool,
) -> Result<InitRepoReceipt> {
    let handoff = detect_external_agent_handoff();
    let requested = raw_path.trim().to_string();

    let expanded = match expand_and_validate_local_path(&requested) {
        Ok(path) => path,
        Err((state, message)) => {
            return Ok(InitRepoReceipt {
                schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                requested_path: redact_secrets(&requested),
                canonical_path: None,
                prior_state: state,
                status: "refused".to_string(),
                initialized: false,
                local_only: true,
                config_verified: false,
                entrypoints_verified: Vec::new(),
                specs_verified: Vec::new(),
                message,
                external_agent_handoff: handoff,
            });
        }
    };

    // Reject symlinks on the target or any non-OS-standard ancestor component.
    if let Err(reason) = reject_symlink_components(&expanded) {
        return Ok(InitRepoReceipt {
            schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
            requested_path: redact_secrets(&requested),
            canonical_path: None,
            prior_state: RepoDirectoryState::Inaccessible,
            status: "refused".to_string(),
            initialized: false,
            local_only: true,
            config_verified: false,
            entrypoints_verified: Vec::new(),
            specs_verified: Vec::new(),
            message: reason,
            external_agent_handoff: handoff,
        });
    }

    let meta = match fs::metadata(&expanded) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(InitRepoReceipt {
                schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                requested_path: redact_secrets(&requested),
                canonical_path: None,
                prior_state: RepoDirectoryState::Absent,
                status: "refused".to_string(),
                initialized: false,
                local_only: true,
                config_verified: false,
                entrypoints_verified: Vec::new(),
                specs_verified: Vec::new(),
                message: format!(
                    "Directory does not exist: {}",
                    redact_secrets(&expanded.display().to_string())
                ),
                external_agent_handoff: handoff,
            });
        }
        Err(err) => {
            return Ok(InitRepoReceipt {
                schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                requested_path: redact_secrets(&requested),
                canonical_path: None,
                prior_state: RepoDirectoryState::Inaccessible,
                status: "refused".to_string(),
                initialized: false,
                local_only: true,
                config_verified: false,
                entrypoints_verified: Vec::new(),
                specs_verified: Vec::new(),
                message: format!("Directory is inaccessible: {err}"),
                external_agent_handoff: handoff,
            });
        }
    };

    if !meta.is_dir() {
        return Ok(InitRepoReceipt {
            schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
            requested_path: redact_secrets(&requested),
            canonical_path: None,
            prior_state: RepoDirectoryState::Inaccessible,
            status: "refused".to_string(),
            initialized: false,
            local_only: true,
            config_verified: false,
            entrypoints_verified: Vec::new(),
            specs_verified: Vec::new(),
            message: "Target path is not a directory".to_string(),
            external_agent_handoff: handoff,
        });
    }

    let canonical = match fs::canonicalize(&expanded) {
        Ok(p) => p,
        Err(err) => {
            return Ok(InitRepoReceipt {
                schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                requested_path: redact_secrets(&requested),
                canonical_path: None,
                prior_state: RepoDirectoryState::Inaccessible,
                status: "refused".to_string(),
                initialized: false,
                local_only: true,
                config_verified: false,
                entrypoints_verified: Vec::new(),
                specs_verified: Vec::new(),
                message: format!("Failed to canonicalize target directory: {err}"),
                external_agent_handoff: handoff,
            });
        }
    };

    if is_forbidden_system_root(&canonical) {
        return Ok(InitRepoReceipt {
            schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
            requested_path: redact_secrets(&requested),
            canonical_path: Some(canonical.to_string_lossy().to_string()),
            prior_state: RepoDirectoryState::Inaccessible,
            status: "refused".to_string(),
            initialized: false,
            local_only: true,
            config_verified: false,
            entrypoints_verified: Vec::new(),
            specs_verified: Vec::new(),
            message: format!(
                "SYSTEM_ROOT_DENIED: refusing to initialize protected system or home root `{}`",
                canonical.display()
            ),
            external_agent_handoff: handoff,
        });
    }

    let canonical_str = canonical.to_string_lossy().to_string();
    let prior_state = inspect_repo_directory_state(&canonical);

    match prior_state {
        RepoDirectoryState::CloudAssociated => {
            return Ok(InitRepoReceipt {
                schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                requested_path: redact_secrets(&requested),
                canonical_path: Some(canonical_str),
                prior_state,
                status: "refused".to_string(),
                initialized: false,
                local_only: true,
                config_verified: false,
                entrypoints_verified: Vec::new(),
                specs_verified: Vec::new(),
                message: "CLOUD_ASSOCIATED_REPO: repository is configured for cloud/remote governance; local-only initialization will not overwrite cloud configuration.".to_string(),
                external_agent_handoff: handoff,
            });
        }
        RepoDirectoryState::InvalidConfig => {
            return Ok(InitRepoReceipt {
                schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                requested_path: redact_secrets(&requested),
                canonical_path: Some(canonical_str),
                prior_state,
                status: "refused".to_string(),
                initialized: false,
                local_only: true,
                config_verified: false,
                entrypoints_verified: Vec::new(),
                specs_verified: Vec::new(),
                message: "INVALID_REPO_CONFIG: .decapod/config.toml is malformed, unreadable, or declares ambiguous backend/mode selectors; refusing local initialization without modifying configuration.".to_string(),
                external_agent_handoff: handoff,
            });
        }
        RepoDirectoryState::Managed => {
            let (config_verified, entrypoints_verified, specs_verified) =
                verify_decapod_repo_readback(&canonical);
            return Ok(InitRepoReceipt {
                schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                requested_path: redact_secrets(&requested),
                canonical_path: Some(canonical_str),
                prior_state,
                status: "already_managed".to_string(),
                initialized: config_verified,
                local_only: true,
                config_verified,
                entrypoints_verified,
                specs_verified,
                message: "Repository is already Decapod-managed; verified existing governance files via canonical readback.".to_string(),
                external_agent_handoff: handoff,
            });
        }
        RepoDirectoryState::NonGitDirectory => {
            if !create_git_if_missing {
                return Ok(InitRepoReceipt {
                    schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                    requested_path: redact_secrets(&requested),
                    canonical_path: Some(canonical_str),
                    prior_state,
                    status: "refused".to_string(),
                    initialized: false,
                    local_only: true,
                    config_verified: false,
                    entrypoints_verified: Vec::new(),
                    specs_verified: Vec::new(),
                    message: "NON_GIT_DIRECTORY: target directory is not a Git repository. Pincher never silently runs `git init`; run `git init` first or re-submit with `create_git_if_missing: true`.".to_string(),
                    external_agent_handoff: handoff,
                });
            }
            let mut git_cmd = Command::new("git");
            git_cmd
                .current_dir(&canonical)
                .args(["init", "-b", "main"])
                .stdin(Stdio::null())
                .env_clear();
            for var in ALLOWED_SUBPROCESS_ENV_VARS {
                if let Ok(val) = std::env::var(var) {
                    git_cmd.env(var, val);
                }
            }
            git_cmd.env("DISABLE_TELEMETRY", "1");
            git_cmd.env("DO_NOT_TRACK", "1");
            let git_out = git_cmd
                .output()
                .context("failed to spawn git init for authorized create_git_if_missing")?;
            if !git_out.status.success() {
                return Ok(InitRepoReceipt {
                    schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                    requested_path: redact_secrets(&requested),
                    canonical_path: Some(canonical_str),
                    prior_state,
                    status: "refused".to_string(),
                    initialized: false,
                    local_only: true,
                    config_verified: false,
                    entrypoints_verified: Vec::new(),
                    specs_verified: Vec::new(),
                    message: format!(
                        "git init failed: {}",
                        redact_secrets(&String::from_utf8_lossy(&git_out.stderr))
                    ),
                    external_agent_handoff: handoff,
                });
            }
        }
        RepoDirectoryState::UninitializedGit => {}
        RepoDirectoryState::Absent | RepoDirectoryState::Inaccessible => {
            return Ok(InitRepoReceipt {
                schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
                requested_path: redact_secrets(&requested),
                canonical_path: Some(canonical_str),
                prior_state,
                status: "refused".to_string(),
                initialized: false,
                local_only: true,
                config_verified: false,
                entrypoints_verified: Vec::new(),
                specs_verified: Vec::new(),
                message: "Target directory is not accessible for initialization".to_string(),
                external_agent_handoff: handoff,
            });
        }
    }

    // Invoke real Decapod kernel initialization lifecycle (NEVER hand-fabricating `.decapod/`).
    kernel.initialize_repository_with_specs(&canonical)?;

    // Canonical readback verification.
    let (config_verified, entrypoints_verified, specs_verified) =
        verify_decapod_repo_readback(&canonical);
    if !config_verified || entrypoints_verified.is_empty() {
        return Err(anyhow!(
            "INIT_READBACK_INCOMPLETE: Decapod init completed on {} but canonical readback could not verify .decapod/config.toml and entrypoints",
            canonical.display()
        ));
    }

    Ok(InitRepoReceipt {
        schema_version: INIT_REPO_RECEIPT_SCHEMA_VERSION.to_string(),
        requested_path: redact_secrets(&requested),
        canonical_path: Some(canonical_str),
        prior_state,
        status: "initialized".to_string(),
        initialized: true,
        local_only: true,
        config_verified,
        entrypoints_verified,
        specs_verified,
        message: "Initialized Decapod governance locally via the pinned Decapod kernel and verified config, entrypoints, and living specs.".to_string(),
        external_agent_handoff: handoff,
    })
}

fn expand_and_validate_local_path(
    raw: &str,
) -> std::result::Result<PathBuf, (RepoDirectoryState, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err((
            RepoDirectoryState::Inaccessible,
            "PATH_INVALID: repository path must be non-empty and contain no NUL bytes".to_string(),
        ));
    }

    // Reject any `..` traversal component before tilde expansion.
    for comp in Path::new(trimmed).components() {
        if matches!(comp, Component::ParentDir) {
            return Err((
                RepoDirectoryState::Inaccessible,
                "PATH_TRAVERSAL_DENIED: `..` path traversal components are not permitted"
                    .to_string(),
            ));
        }
    }

    let expanded = if trimmed == "~" || trimmed.starts_with("~/") {
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .map(PathBuf::from)
            .or_else(dirs::home_dir)
            .ok_or_else(|| {
                (
                    RepoDirectoryState::Inaccessible,
                    "HOME_UNRESOLVED: cannot expand `~` because HOME directory is unavailable"
                        .to_string(),
                )
            })?;
        if trimmed == "~" {
            home
        } else {
            home.join(trimmed.trim_start_matches("~/"))
        }
    } else if trimmed.starts_with('~') {
        return Err((
            RepoDirectoryState::Inaccessible,
            "UNSUPPORTED_TILDE_EXPANSION: only `~` and `~/...` home expansion are supported"
                .to_string(),
        ));
    } else {
        PathBuf::from(trimmed)
    };

    if !expanded.is_absolute() {
        return Err((
            RepoDirectoryState::Inaccessible,
            "RELATIVE_PATH_DENIED: provide an absolute path or `~/...` path for repository initialization".to_string(),
        ));
    }

    Ok(expanded)
}

fn reject_symlink_components(path: &Path) -> std::result::Result<(), String> {
    let mut prefix = PathBuf::new();
    let components: Vec<Component<'_>> = path.components().collect();
    for (idx, comp) in components.iter().enumerate() {
        prefix.push(comp.as_os_str());
        // On macOS, top-level `/var` and `/tmp` are OS-managed symlinks to
        // `/private/var` and `/private/tmp`; allow traversing them as ancestors
        // while rejecting any symlink at the target itself or deeper components.
        let is_target = idx + 1 == components.len();
        if !is_target && matches!(prefix.to_str(), Some("/var") | Some("/tmp")) {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(&prefix)
            && meta.file_type().is_symlink()
        {
            return Err(format!(
                "SYMLINK_ESCAPE_DENIED: refusing symlink component `{}` during repository initialization",
                prefix.display()
            ));
        }
    }
    Ok(())
}

fn is_forbidden_system_root(canonical: &Path) -> bool {
    let s = canonical.to_string_lossy();
    let exact_forbidden = [
        "/",
        "/etc",
        "/private/etc",
        "/usr",
        "/bin",
        "/sbin",
        "/var",
        "/private/var",
        "/tmp",
        "/private/tmp",
        "/System",
        "/Library",
        "/Applications",
        "/Users",
        "/home",
        "/root",
        "/proc",
        "/sys",
        "/dev",
        "/boot",
        "/opt",
    ];
    if exact_forbidden.contains(&s.as_ref()) {
        return true;
    }

    let prefix_forbidden = [
        "/etc/",
        "/private/etc/",
        "/System/",
        "/proc/",
        "/sys/",
        "/dev/",
        "/usr/",
        "/bin/",
        "/sbin/",
        "/boot/",
    ];
    if prefix_forbidden.iter().any(|p| s.starts_with(p)) {
        return true;
    }

    if let Some(home) = std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
    {
        let canonical_home = fs::canonicalize(&home).unwrap_or(home);
        if canonical == canonical_home {
            return true;
        }
    }

    false
}

/// Classify a repository's `.decapod/config.toml` backend configuration using typed TOML parsing (#32).
///
/// Guarantees:
/// - Canonical hosted selector (`[repo] backend = "darkmatter"` / `mode = "darkmatter"`) and
///   legacy hosted selectors (`backend = "cloud"`, `backend='cloud'`, `mode = "cloud"`,
///   `[cloud_control_plane]` / `[repo.cloud_control_plane]`) are recognized identically as hosted.
/// - Comments and unrelated TOML tables never affect classification.
/// - Explicit Local (`backend = "local"` / `mode = "local"` or default local config) remains Local.
/// - Malformed TOML, non-string selectors, unknown selector values, or conflicting local-vs-hosted
///   declarations fail closed (`Malformed` / `Ambiguous`).
pub fn classify_repo_config_toml(raw: &str) -> RepoBackendClassification {
    let parsed: toml::Table = match raw.parse::<toml::Table>() {
        Ok(table) => table,
        Err(_) => return RepoBackendClassification::Malformed,
    };

    let parse_selector =
        |val: &toml::Value| -> Result<RepoBackendClassification, RepoBackendClassification> {
            let Some(s) = val.as_str() else {
                return Err(RepoBackendClassification::Malformed);
            };
            match s.trim().to_ascii_lowercase().as_str() {
                "darkmatter" => Ok(RepoBackendClassification::HostedCanonical),
                "cloud" => Ok(RepoBackendClassification::HostedLegacy),
                "local" => Ok(RepoBackendClassification::Local),
                _ => Err(RepoBackendClassification::Ambiguous),
            }
        };

    let repo_table = match parsed.get("repo") {
        None => None,
        Some(toml::Value::Table(t)) => Some(t),
        Some(_) => return RepoBackendClassification::Malformed,
    };

    let backend_class = match repo_table.and_then(|t| t.get("backend")) {
        None => None,
        Some(v) => match parse_selector(v) {
            Ok(c) => Some(c),
            Err(e) => return e,
        },
    };

    let mode_class = match repo_table.and_then(|t| t.get("mode")) {
        None => None,
        Some(v) => match parse_selector(v) {
            Ok(c) => Some(c),
            Err(e) => return e,
        },
    };

    let is_hosted = |c: RepoBackendClassification| {
        matches!(
            c,
            RepoBackendClassification::HostedCanonical | RepoBackendClassification::HostedLegacy
        )
    };

    // Check for direct conflict between `[repo].backend` and `[repo].mode`.
    if let (Some(b), Some(m)) = (backend_class, mode_class)
        && is_hosted(b) != is_hosted(m)
    {
        return RepoBackendClassification::Ambiguous;
    }

    let has_cloud_control_plane = |tbl: &toml::Table| -> Result<bool, RepoBackendClassification> {
        match tbl.get("cloud_control_plane") {
            None => Ok(false),
            Some(toml::Value::Table(ccp)) => {
                if let Some(enabled) = ccp.get("enabled") {
                    match enabled.as_bool() {
                        Some(flag) => Ok(flag),
                        None => Err(RepoBackendClassification::Malformed),
                    }
                } else {
                    Ok(true)
                }
            }
            Some(toml::Value::String(s)) => Ok(!s.trim().is_empty()),
            Some(toml::Value::Boolean(b)) => Ok(*b),
            Some(_) => Err(RepoBackendClassification::Malformed),
        }
    };

    let top_ccp = match has_cloud_control_plane(&parsed) {
        Ok(flag) => flag,
        Err(e) => return e,
    };
    let repo_ccp = match repo_table {
        Some(t) => match has_cloud_control_plane(t) {
            Ok(flag) => flag,
            Err(e) => return e,
        },
        None => false,
    };
    let any_ccp = top_ccp || repo_ccp;

    let explicit = match (backend_class, mode_class) {
        (Some(RepoBackendClassification::HostedCanonical), _)
        | (_, Some(RepoBackendClassification::HostedCanonical)) => {
            Some(RepoBackendClassification::HostedCanonical)
        }
        (Some(RepoBackendClassification::HostedLegacy), _)
        | (_, Some(RepoBackendClassification::HostedLegacy)) => {
            Some(RepoBackendClassification::HostedLegacy)
        }
        (Some(RepoBackendClassification::Local), _)
        | (_, Some(RepoBackendClassification::Local)) => Some(RepoBackendClassification::Local),
        _ => None,
    };

    match (explicit, any_ccp) {
        (Some(RepoBackendClassification::Local), true) => RepoBackendClassification::Ambiguous,
        (Some(c), _) => c,
        (None, true) => RepoBackendClassification::HostedLegacy,
        (None, false) => RepoBackendClassification::Local,
    }
}

/// Result of comparing the runtime's effective backend against `.decapod/config.toml` (#32).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveBackendCheck {
    pub effective_backend: RepoBackendClassification,
    pub configured_backend: RepoBackendClassification,
    pub config_path: PathBuf,
}

/// Compare the runtime's effective backend against the repository's accepted
/// `.decapod/config.toml` BEFORE any mutation or session resumption (#32).
///
/// - Never silently routes a canonical (`backend = "darkmatter"`) or legacy
///   (`backend = "cloud"`, `mode = "cloud"`, `[cloud_control_plane]`) hosted
///   repository to Local.
/// - Never silently changes an explicit Local repository to Hosted.
/// - Fails closed on malformed or conflicting configuration while keeping
///   `.decapod/config.toml` byte-identical.
pub fn verify_effective_backend_parity(
    repo_root: &Path,
    effective_backend: RepoBackendClassification,
) -> std::result::Result<EffectiveBackendCheck, (String, String)> {
    let config_path = repo_root.join(".decapod").join("config.toml");
    if !config_path.exists() {
        return Ok(EffectiveBackendCheck {
            effective_backend,
            configured_backend: RepoBackendClassification::Local,
            config_path,
        });
    }
    let raw = fs::read_to_string(&config_path).map_err(|e| {
        (
            "INVALID_REPO_CONFIG".to_string(),
            format!(
                "INVALID_REPO_CONFIG: unable to read `{}`: {e}",
                config_path.display()
            ),
        )
    })?;
    let configured = classify_repo_config_toml(&raw);
    let effective_is_hosted = matches!(
        effective_backend,
        RepoBackendClassification::HostedCanonical | RepoBackendClassification::HostedLegacy
    );
    match configured {
        RepoBackendClassification::HostedCanonical | RepoBackendClassification::HostedLegacy => {
            if !effective_is_hosted {
                return Err((
                    "BACKEND_CONFIGURATION_MISMATCH".to_string(),
                    format!(
                        "BACKEND_CONFIGURATION_MISMATCH: repository `{}` is configured for hosted backend (`{}`) in `{}` and cannot be routed to effective backend `local`",
                        repo_root.display(),
                        configured.as_str(),
                        config_path.display()
                    ),
                ));
            }
        }
        RepoBackendClassification::Local => {
            if effective_is_hosted {
                return Err((
                    "BACKEND_CONFIGURATION_MISMATCH".to_string(),
                    format!(
                        "BACKEND_CONFIGURATION_MISMATCH: repository `{}` is explicitly configured for `local` in `{}` and cannot be routed to effective hosted backend `{}`",
                        repo_root.display(),
                        config_path.display(),
                        effective_backend.as_str()
                    ),
                ));
            }
        }
        RepoBackendClassification::Ambiguous | RepoBackendClassification::Malformed => {
            return Err((
                "INVALID_REPO_CONFIG".to_string(),
                format!(
                    "INVALID_REPO_CONFIG: `{}` has {} backend configuration; refusing mutation fail-closed",
                    config_path.display(),
                    configured.as_str()
                ),
            ));
        }
    }
    Ok(EffectiveBackendCheck {
        effective_backend,
        configured_backend: configured,
        config_path,
    })
}

/// Validate and canonicalize a bounded repository-relative path scope (#31).
///
/// Rejects empty paths, NUL/control characters, absolute paths, `..` traversal,
/// `.git` / `.decapod` control-plane paths, and symlinks resolving outside the
/// repository root.
pub fn validate_and_canonicalize_path_scope(
    repo_root: &Path,
    raw_paths: &[String],
) -> std::result::Result<Vec<String>, (String, String)> {
    use std::collections::BTreeSet;
    use std::path::Component;

    let canonical_repo = fs::canonicalize(repo_root).map_err(|e| {
        (
            "PRECONDITION_UNVERIFIABLE".to_string(),
            format!(
                "PRECONDITION_UNVERIFIABLE: repository root `{}` is inaccessible: {e}",
                repo_root.display()
            ),
        )
    })?;

    let mut canonical_set = BTreeSet::new();
    for raw in raw_paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err((
                "INADMISSIBLE_PATH_SCOPE".to_string(),
                "INADMISSIBLE_PATH_SCOPE: path scope contains an empty entry".to_string(),
            ));
        }
        if trimmed.contains('\0') || trimmed.chars().any(|c| c.is_control()) {
            return Err((
                "INADMISSIBLE_PATH_SCOPE".to_string(),
                format!("INADMISSIBLE_PATH_SCOPE: path `{trimmed}` contains control characters"),
            ));
        }
        if trimmed.contains('\\') || trimmed.starts_with('/') || trimmed.contains(':') {
            return Err((
                "INADMISSIBLE_PATH_SCOPE".to_string(),
                format!(
                    "INADMISSIBLE_PATH_SCOPE: path `{trimmed}` must be a POSIX repository-relative path"
                ),
            ));
        }

        let mut parts: Vec<String> = Vec::new();
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_string_lossy().to_string();
                    parts.push(s);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err((
                        "INADMISSIBLE_PATH_SCOPE".to_string(),
                        format!(
                            "INADMISSIBLE_PATH_SCOPE: path `{trimmed}` escapes repository boundary"
                        ),
                    ));
                }
            }
        }

        if parts.is_empty() {
            return Err((
                "INADMISSIBLE_PATH_SCOPE".to_string(),
                format!(
                    "INADMISSIBLE_PATH_SCOPE: path `{trimmed}` resolves to repository root; supply explicit bounded relative paths"
                ),
            ));
        }

        if matches!(parts[0].as_str(), ".git" | ".decapod") {
            return Err((
                "INADMISSIBLE_PATH_SCOPE".to_string(),
                format!(
                    "INADMISSIBLE_PATH_SCOPE: path `{trimmed}` targets protected control-plane directory `{}`",
                    parts[0]
                ),
            ));
        }

        let normalized = parts.join("/");

        // Check every existing ancestor inside `repo_root` against symlink escape.
        let mut probe = canonical_repo.clone();
        for part in &parts {
            probe.push(part);
            if probe.exists() || probe.symlink_metadata().is_ok() {
                if let Ok(resolved) = fs::canonicalize(&probe) {
                    if !resolved.starts_with(&canonical_repo) {
                        return Err((
                            "INADMISSIBLE_PATH_SCOPE".to_string(),
                            format!(
                                "INADMISSIBLE_PATH_SCOPE: path `{normalized}` resolves via symlink outside repository root"
                            ),
                        ));
                    }
                } else if probe
                    .symlink_metadata()
                    .is_ok_and(|m| m.file_type().is_symlink())
                {
                    return Err((
                        "INADMISSIBLE_PATH_SCOPE".to_string(),
                        format!(
                            "INADMISSIBLE_PATH_SCOPE: path `{normalized}` traverses a dangling symlink"
                        ),
                    ));
                }
            }
        }

        canonical_set.insert(normalized);
    }

    Ok(canonical_set.into_iter().collect())
}

/// Check whether a normalized repository-relative path falls within a canonical
/// bounded `path_scope`. Empty `canonical_scope` retains unconstrained legacy behavior.
pub fn path_within_scope(rel_path: &str, canonical_scope: &[String]) -> bool {
    if canonical_scope.is_empty() {
        return true;
    }
    let normalized = rel_path
        .trim()
        .trim_start_matches("./")
        .trim_end_matches('/');
    canonical_scope
        .iter()
        .any(|entry| normalized == entry.as_str() || normalized.starts_with(&format!("{entry}/")))
}

pub(crate) fn resolve_expected_base_sha(
    repo_root: &Path,
    expected_base: &str,
) -> std::result::Result<String, (String, String)> {
    let trimmed = expected_base.trim();
    if trimmed.len() < 7 || trimmed.len() > 40 || !trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err((
            "PRECONDITION_UNVERIFIABLE".to_string(),
            format!(
                "PRECONDITION_UNVERIFIABLE: expected_base `{trimmed}` must be a 7-40 character hexadecimal commit SHA"
            ),
        ));
    }
    git_rev_parse_ref(repo_root, &format!("{trimmed}^{{commit}}")).map_err(|_| {
        (
            "BASE_MISMATCH".to_string(),
            format!(
                "BASE_MISMATCH: expected_base `{trimmed}` does not resolve to a commit in repository `{}`",
                repo_root.display()
            ),
        )
    })
}

pub(crate) fn verify_expected_base_matches(
    repo_root: &Path,
    expected_base: &str,
    resolved_base_sha: &str,
) -> std::result::Result<String, (String, String)> {
    let expected_sha = resolve_expected_base_sha(repo_root, expected_base)?;
    if !expected_sha.eq_ignore_ascii_case(resolved_base_sha) {
        return Err((
            "BASE_MISMATCH".to_string(),
            format!(
                "BASE_MISMATCH: repository accepted base is `{resolved_base_sha}`, expected `{expected_sha}` (requested `{expected_base}`)"
            ),
        ));
    }
    Ok(expected_sha)
}

fn git_merge_base(dir: &Path, a: &str, b: &str) -> Result<String> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["merge-base", a, b])
        .output()
        .with_context(|| format!("failed to run git merge-base in {}", dir.display()))?;
    if !output.status.success() {
        return Err(anyhow!(
            "git merge-base failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Inspect exact local directory state prior to Decapod initialization.
pub fn inspect_repo_directory_state(canonical: &Path) -> RepoDirectoryState {
    if !canonical.exists() {
        return RepoDirectoryState::Absent;
    }
    if !canonical.is_dir() {
        return RepoDirectoryState::Inaccessible;
    }
    let config_path = canonical.join(".decapod").join("config.toml");
    if config_path.exists() {
        let Ok(raw) = fs::read_to_string(&config_path) else {
            return RepoDirectoryState::InvalidConfig;
        };
        return match classify_repo_config_toml(&raw) {
            RepoBackendClassification::HostedCanonical
            | RepoBackendClassification::HostedLegacy => RepoDirectoryState::CloudAssociated,
            RepoBackendClassification::Local => RepoDirectoryState::Managed,
            RepoBackendClassification::Ambiguous | RepoBackendClassification::Malformed => {
                RepoDirectoryState::InvalidConfig
            }
        };
    }
    if canonical.join(".git").exists() {
        RepoDirectoryState::UninitializedGit
    } else {
        RepoDirectoryState::NonGitDirectory
    }
}

fn verify_decapod_repo_readback(canonical: &Path) -> (bool, Vec<String>, Vec<String>) {
    let config_path = canonical.join(".decapod").join("config.toml");
    let config_verified = fs::read_to_string(&config_path)
        .ok()
        .and_then(|raw| raw.parse::<toml::Value>().ok())
        .is_some();

    let expected_entrypoints = ["AGENTS.md", "CLAUDE.md", "GEMINI.md", "CODEX.md"];
    let mut entrypoints_verified = Vec::new();
    for name in expected_entrypoints {
        if canonical.join(name).is_file() {
            entrypoints_verified.push(name.to_string());
        }
    }

    let specs_dir = canonical.join(".decapod").join("managed").join("specs");
    let mut specs_verified = Vec::new();
    if let Ok(entries) = fs::read_dir(&specs_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("md")
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
            {
                specs_verified.push(name.to_string());
            }
        }
    }
    specs_verified.sort();

    (config_verified, entrypoints_verified, specs_verified)
}

fn detect_external_agent_handoff() -> ExternalAgentHandoff {
    let global_decapod_on_path = std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let candidate = dir.join(if cfg!(windows) {
                    "decapod.exe"
                } else {
                    "decapod"
                });
                candidate.is_file()
            })
        })
        .unwrap_or(false);

    let guidance = if global_decapod_on_path {
        "Pincher runs Decapod in-process via its bundled kernel, and a global `decapod` binary was also detected on PATH for external agents (Claude Code, Codex, Gemini CLI).".to_string()
    } else {
        "Pincher runs Decapod in-process via its bundled kernel without needing `decapod` on PATH. If you hand this repository off to external third-party agents (Claude Code, Codex, Gemini CLI), install `decapod` on your global PATH first.".to_string()
    };

    ExternalAgentHandoff {
        bundled_decapod_available: true,
        global_decapod_on_path,
        guidance,
    }
}

#[cfg(test)]
mod process_claim_tests {
    use super::sidecar_claim_generation;
    use serde_json::json;

    #[test]
    fn claim_status_requires_current_exclusive_authority_for_the_selected_actor_and_task() {
        let mut response = json!({
            "cmd":"todo.claim-status", "status":"ok", "id":"task", "source":"state",
            "claim_status":{
                "assigned_to":"actor","task_status":"in_progress","lease_generation":2,
                "lease_expires_at":"104Z","lease_authority":"remote_cas_authoritative"
            }
        });
        let read =
            |value: &serde_json::Value| sidecar_claim_generation(value, "task", "actor", 103);
        assert_eq!(read(&response), Some(2));
        response["claim_status"]["lease_authority"] = json!("local_single_host");
        assert_eq!(read(&response), Some(2));
        for (pointer, replacement) in [
            ("/cmd", json!("todo.get")),
            ("/source", json!("cache")),
            ("/status", json!("not_found")),
            ("/id", json!("different")),
            ("/claim_status/assigned_to", json!("other")),
            ("/claim_status/task_status", json!("done")),
            ("/claim_status/lease_generation", json!(0)),
            ("/claim_status/lease_generation", json!(null)),
            (
                "/claim_status/lease_authority",
                json!("local_provisional_offline"),
            ),
            ("/claim_status/lease_expires_at", json!("103Z")),
            ("/claim_status/lease_expires_at", json!("unknown")),
        ] {
            let mut changed = response.clone();
            *changed.pointer_mut(pointer).unwrap() = replacement;
            assert_eq!(read(&changed), None, "{pointer}");
        }
    }
}

#[cfg(all(test, unix))]
mod publication_orientation_tests {
    use super::{GovernanceKernel, ProcessDecapodAdapter, REQUIRED_PROCESS_CAPABILITIES};
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn publication_requires_core_in_the_same_process_workspace() {
        let root = tempfile::tempdir().unwrap();
        let binary = root.path().join("controller");
        let calls = root.path().join("calls");
        let section = decapod_kernel::core::assets::active_orientation_id();
        let capabilities: Vec<_> = REQUIRED_PROCESS_CAPABILITIES
            .iter()
            .map(|name| json!({"name":name}))
            .collect();
        let caps = json!({"version":"0.208.0","capabilities":capabilities});
        let script = r#"#!/bin/sh
set -eu
reply() {
    IFS= read -r line < "$1" || test -n "$line"
    printf '%s\n' "$line"
}
if test "$1" = capabilities; then
    reply "${0%/*}/capabilities"
    exit
fi
test "$DECAPOD_AGENT_ID" = reviewer
test "$PWD" -ef "${0%/*}"
test "$1" = rpc
test "$2" = --stdin
IFS= read -r request || test -n "$request"
printf '%s\n' "$request" >> calls
case "$request" in
    *constitution.get*) reply orientation ;;
    *workspace.publish*) echo '{"success":true,"result":{"published":true}}' ;;
    *) exit 2 ;;
esac
"#;
        fs::write(&binary, script).unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(root.path().join("capabilities"), caps.to_string()).unwrap();
        let adapter = ProcessDecapodAdapter::new("reviewer").with_binary(&binary);
        for (reply, allowed) in [
            (
                json!({"success":false,"error":{"code":"not_available"}}),
                false,
            ),
            (
                json!({"success":true,"result":{"section":"wrong","content":{"id":"wrong"}}}),
                false,
            ),
            (json!({"success":true,"result":{"section":section}}), false),
            (
                json!({"success":true,"result":{"section":section,"content":{"id":section}}}),
                true,
            ),
        ] {
            fs::write(&calls, "").unwrap();
            fs::write(root.path().join("orientation"), reply.to_string()).unwrap();
            let response = adapter.publish_reviewed_workspace(root.path());
            assert_eq!(response.is_ok(), allowed, "{response:?}");
            let requests: Vec<serde_json::Value> = fs::read_to_string(&calls)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(requests.len(), if allowed { 2 } else { 1 });
            assert_eq!(requests[0]["op"], "constitution.get");
            assert_eq!(requests[0]["params"]["section"], section);
            if allowed {
                assert_eq!(requests[1]["op"], "workspace.publish");
            }
        }
    }
}
