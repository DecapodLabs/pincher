//! Autonomous governed multi-turn agent execution loop (`PincherRuntime`).
//!
//! Coordinates prompt admission, Decapod task creation/claim, isolated worktree
//! creation, bounded context resolution, streaming model inference, confined
//! tool execution, human decision pauses/resumes, cooperative cancellation,
//! validation & self-correction, and authoritative Decapod reconciliation.

use crate::host_contract::{
    AuthorityStatus, ConversationMessage, DecisionOption, DecisionReceipt, DeniedActionRecord,
    EgressScope, HOST_CONTRACT_SCHEMA_VERSION, HostEvent, HostFreshness, HostRunState,
    HostSourceType, InboxCategory, InboxItem, InboxResponse, InitRepoReceipt, PendingDecision,
    ProofApplicability, ProviderErrorKind, RequestMode, RunDetail, RunEventStore,
    RunInferenceBinding, RunSummary, SelectionContext, event_types, redact_secrets,
};
use crate::kernel_adapter::{
    ActionAdmissionOutcome, BoundedContextBundle, GovernanceKernel, ProposedAction,
    git_rev_parse_head, git_rev_parse_tree, init_local_repository, list_modified_files,
};
use crate::provider::{
    ChatMessage, CompletionOptions, DeltaCallback, ModelProvider, ModelToolCall, ProviderCallError,
};
use crate::tools::{
    DEFAULT_COMMAND_TIMEOUT_SECS, EditFileArgs, ListFilesArgs, ReadFileArgs,
    RequestHumanDecisionArgs, RunCommandArgs, SearchFilesArgs, ValidateAndCommitArgs,
    WriteFileArgs, execute_list_files, execute_read_file, execute_run_command,
    execute_search_files, runtime_tool_definitions,
};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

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
    pub plan_approved: bool,
    /// Optional per-run model override bound at run start (#15).
    pub model: Option<String>,
    /// Optional per-run reasoning effort control bound at run start (#15).
    pub reasoning_effort: Option<String>,
    /// Optional required egress scope (e.g., `Some(EgressScope::LocalOnly)` refuses hosted providers) (#15).
    pub required_egress_scope: Option<EgressScope>,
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
            plan_approved: false,
            model: None,
            reasoning_effort: None,
            required_egress_scope: None,
        }
    }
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
    run_project_tests: bool,
    #[serde(default)]
    request_mode: RequestMode,
    #[serde(default)]
    selection_context: Option<SelectionContext>,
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
}

struct ActiveRunControl {
    cancelled: Arc<AtomicBool>,
}

/// Core runtime engine orchestrating governed multi-turn agent runs.
#[derive(Clone)]
pub struct PincherRuntime {
    kernel: Arc<dyn GovernanceKernel>,
    provider: Arc<dyn ModelProvider>,
    event_store: RunEventStore,
    default_agent_id: String,
    event_tx: broadcast::Sender<HostEvent>,
    active_controls: Arc<Mutex<HashMap<String, ActiveRunControl>>>,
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
            active_controls: Arc::new(Mutex::new(HashMap::new())),
        }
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
        let (detail, loop_state, repo_root) = self.prepare_run(&opts)?;
        if matches!(
            detail.summary.state,
            HostRunState::Blocked | HostRunState::Failed | HostRunState::HandedOff
        ) {
            return Ok(detail);
        }
        self.execute_turns(&repo_root, detail, loop_state).await
    }

    /// Start a governed run in the background (used by `POST /v1/intents`),
    /// returning immediately after prompt admission and custody binding.
    pub async fn start_intent_background(&self, opts: StartIntentOptions) -> Result<RunDetail> {
        let (detail, loop_state, repo_root) = self.prepare_run(&opts)?;
        if matches!(
            detail.summary.state,
            HostRunState::Blocked | HostRunState::Failed | HostRunState::HandedOff
        ) {
            return Ok(detail);
        }
        let runtime = self.clone();
        let initial = detail.clone();
        tokio::spawn(async move {
            let _ = runtime.execute_turns(&repo_root, detail, loop_state).await;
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
        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| anyhow!("run `{run_id}` not found"))?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;

        let decision = detail
            .pending_decisions
            .iter_mut()
            .find(|d| d.decision_id == decision_id && !d.resolved)
            .ok_or_else(|| {
                anyhow!("pending decision `{decision_id}` not found on run `{run_id}`")
            })?;
        decision.resolved = true;
        let target_path = decision.target_path.clone();
        let decision_title = decision.title.clone();
        let proposed_op = decision.proposed_action.clone();

        let normalized_action = action.trim().to_ascii_lowercase();
        let receipt = DecisionReceipt {
            receipt_id: format!("rcpt_{}", ulid::Ulid::new().to_string().to_lowercase()),
            receipt_sha256: None,
            decision_id: decision_id.to_string(),
            run_id: run_id.to_string(),
            action: normalized_action.clone(),
            comment: comment.as_ref().map(|c| redact_secrets(c)),
            actor: actor.to_string(),
            subject_rev: detail.summary.head_sha.clone(),
            operation: proposed_op.or_else(|| Some("decision.ack".to_string())),
            scope: target_path
                .clone()
                .or_else(|| detail.summary.branch.clone()),
            custody_id: detail.summary.todo_id.clone(),
            request_id: Some(format!(
                "req_{}",
                ulid::Ulid::new().to_string().to_lowercase()
            )),
            freshness: HostFreshness::Fresh,
            decided_at: Utc::now(),
        }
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
                    comment.as_deref().unwrap_or("Proceed.")
                );
                (event_types::APPROVAL_GRANTED, msg)
            }
            "deny" | "denied" | "reject" => {
                loop_state.deferred_tool_call = None;
                let msg = format!(
                    "Human DENIED decision `{decision_id}` ({decision_title}). {}",
                    comment
                        .as_deref()
                        .unwrap_or("Do not perform that action; adjust approach or conclude.")
                );
                (event_types::APPROVAL_DENIED, msg)
            }
            _ => {
                let msg = format!(
                    "Human responded to decision `{decision_id}` ({decision_title}) with `{normalized_action}`: {}",
                    comment.as_deref().unwrap_or("")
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
                    "[decision:{decision_id}] action={normalized_action} actor={actor} receipt_sha256={}",
                    receipt.receipt_sha256.as_deref().unwrap_or("none")
                ),
            )?;
        }

        // Feed the receipt back to the agent conversation and resume!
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
        if matches!(normalized_action.as_str(), "approve" | "approved" | "grant")
            && let Some(ref wt_path) = detail.summary.worktree_path
        {
            // When the human explicitly approves a decision, advance the
            // workbranch plan to Approved through Decapod's plan governance API.
            self.kernel.approve_workbranch_plan(Path::new(wt_path))?;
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

        self.execute_turns(&repo_root, detail, loop_state).await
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
        let admission = self.kernel.evaluate_prompt(message)?;
        if !admission.allowed {
            return Err(anyhow!(
                "message blocked by Decapod prompt safety gate: {}",
                admission.findings.join("; ")
            ));
        }

        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| anyhow!("run `{run_id}` not found"))?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;

        // Never silently escalate a read_only run into governed_change unless
        // the caller explicitly requested governed_change AND Decapod custody exists.
        if let Some(mode) = request_mode {
            if mode == RequestMode::GovernedChange
                && detail.summary.request_mode == RequestMode::ReadOnly
                && detail.summary.todo_id.is_none()
            {
                return Err(anyhow!(
                    "READ_ONLY_ESCALATION_DENIED: start a new governed_change run to acquire Decapod custody and an isolated worktree"
                ));
            }
            loop_state.request_mode = mode;
            detail.summary.request_mode = mode;
        }
        if let Some(ctx) = selection_context {
            detail.summary.selection_context = Some(ctx.clone());
            loop_state.selection_context = Some(ctx.clone());
            loop_state
                .chat_history
                .push(ChatMessage::system(ctx.to_bounded_orientation_text()));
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
            self.ensure_worktree_for_resume(&repo_root, &mut detail)?;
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

        self.execute_turns(&repo_root, detail, loop_state).await
    }

    /// Cooperatively cancel an active run (or mark an inactive run interrupted)
    /// while preserving task, branch, and isolated worktree custody.
    pub fn cancel_run(&self, repo_path: &Path, run_id: &str) -> Result<RunDetail> {
        if let Some(ctrl) = self
            .active_controls
            .lock()
            .expect("active_controls lock")
            .get(run_id)
        {
            ctrl.cancelled.store(true, Ordering::Release);
        }

        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| anyhow!("run `{run_id}` not found"))?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;

        if detail.summary.state != HostRunState::Interrupted
            && detail.summary.state != HostRunState::Ready
            && detail.summary.state != HostRunState::HandedOff
        {
            self.transition_state(
                &repo_root,
                &mut detail,
                &mut loop_state,
                HostRunState::Interrupted,
                HostSourceType::Pincher,
            )?;
            let interrupt_payload = serde_json::json!({
                "reason": "cancelled",
                "custody_preserved": true,
                "todo_id": detail.summary.todo_id,
                "branch": detail.summary.branch,
            });
            self.emit(
                &repo_root,
                &mut detail,
                &mut loop_state,
                event_types::RUN_INTERRUPTED,
                HostSourceType::Pincher,
                HostFreshness::Fresh,
                interrupt_payload,
            )?;
            self.persist_state(&repo_root, &detail, &loop_state)?;
        }

        Ok(detail)
    }

    /// Cooperatively cancel ALL currently executing runs (used on SIGINT/SIGTERM).
    pub fn cancel_all_active(&self) {
        let guard = self.active_controls.lock().expect("active_controls lock");
        for ctrl in guard.values() {
            ctrl.cancelled.store(true, Ordering::Release);
        }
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
        if let Some(msg) = optional_message {
            return self
                .send_message_with_options(repo_path, run_id, msg, request_mode, selection_context)
                .await;
        }

        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| anyhow!("run `{run_id}` not found"))?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;

        if let Some(mode) = request_mode {
            if mode == RequestMode::GovernedChange
                && detail.summary.request_mode == RequestMode::ReadOnly
                && detail.summary.todo_id.is_none()
            {
                return Err(anyhow!(
                    "READ_ONLY_ESCALATION_DENIED: start a new governed_change run to acquire Decapod custody and an isolated worktree"
                ));
            }
            loop_state.request_mode = mode;
            detail.summary.request_mode = mode;
        }
        if let Some(ctx) = selection_context {
            detail.summary.selection_context = Some(ctx.clone());
            loop_state.selection_context = Some(ctx.clone());
            loop_state
                .chat_history
                .push(ChatMessage::system(ctx.to_bounded_orientation_text()));
        }

        if loop_state.request_mode != RequestMode::ReadOnly {
            self.ensure_worktree_for_resume(&repo_root, &mut detail)?;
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

        self.execute_turns(&repo_root, detail, loop_state).await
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
    ) -> Result<(RunDetail, PersistedLoopState, PathBuf)> {
        let repo_root = fs::canonicalize(&opts.repo_path).with_context(|| {
            format!(
                "repository path does not exist: {}",
                opts.repo_path.display()
            )
        })?;
        let agent_id = opts
            .agent_id
            .clone()
            .or_else(|| {
                std::env::var("DECAPOD_AGENT_ID")
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty() && v != "unknown")
            })
            .unwrap_or_else(|| self.default_agent_id.clone());
        let run_id = format!("run_{}", ulid::Ulid::new().to_string().to_lowercase());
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
        let inference_binding = RunInferenceBinding {
            provider: provider_status.provider_name.clone(),
            model: effective_model,
            reasoning_effort: effective_reasoning,
            egress_scope: provider_status.egress_scope,
            config_revision: provider_status.config_revision.clone(),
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
                agent_id: agent_id.clone(),
                todo_id: None,
                work_unit_id: None,
                transport,
                request_mode: opts.request_mode,
                selection_context: opts.selection_context.clone(),
                inference_binding: Some(inference_binding.clone()),
                disposition: None,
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
            last_assistant_message: None,
        };

        let mut loop_state = PersistedLoopState {
            chat_history: Vec::new(),
            approved_targets: Vec::new(),
            base_branch: "main".to_string(),
            next_seq: 1,
            max_turns: opts.max_turns.max(1),
            run_project_tests: opts.run_project_tests,
            request_mode: opts.request_mode,
            selection_context: opts.selection_context.clone(),
            deferred_tool_call: None,
            inference_binding: Some(inference_binding.clone()),
            required_egress_scope: opts.required_egress_scope,
            last_validation_fingerprint: None,
            repeated_validation_count: 0,
        };

        let intent_payload = serde_json::json!({
            "intent_id": intent_id,
            "repo_path": detail.summary.repo_path,
            "request_mode": opts.request_mode.as_str(),
            "selection_context": opts.selection_context,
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
            return Ok((detail, loop_state, repo_root));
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
            return Ok((detail, loop_state, repo_root));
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
                return Ok((detail, loop_state, repo_root));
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
            return Ok((detail, loop_state, repo_root));
        }

        // Strict Read-Only inquiry path: NEVER creates tasks, NEVER mutates the
        // repository or branches, and refuses all mutating tool calls at admission.
        if opts.request_mode == RequestMode::ReadOnly {
            let ro_head = git_rev_parse_head(&repo_root).ok();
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
                }),
            )?;

            let ctx_bundle = self.kernel.resolve_bounded_context(
                &repo_root,
                &agent_id,
                "read_only_inquiry",
                &opts.intent,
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

            loop_state
                .chat_history
                .push(ChatMessage::system(build_system_prompt(
                    &ctx_bundle,
                    opts.request_mode,
                    opts.selection_context.as_ref(),
                )));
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
            return Ok((detail, loop_state, repo_root));
        }

        // 2. Ensure repository is initialized for Decapod governance.
        self.kernel
            .ensure_local_repo_initialized(&repo_root, opts.auto_init_local)?;

        // 3. Create + claim Decapod todo BEFORE creating the isolated worktree.
        let title = opts
            .intent
            .lines()
            .next()
            .unwrap_or("Pincher governed run")
            .trim();
        let task = self
            .kernel
            .create_and_claim_task(&repo_root, &agent_id, title, &opts.intent)?;
        detail.summary.todo_id = Some(task.task_id.clone());
        detail.summary.work_unit_id = Some(format!("wu_{}", task.task_id));

        // 4. Create isolated Decapod worktree branch (main/master is NEVER mutated!).
        let wt =
            self.kernel
                .ensure_isolated_worktree(&repo_root, &agent_id, &task.task_id, title)?;
        if opts.plan_approved {
            self.kernel.approve_workbranch_plan(&wt.worktree_path)?;
        }
        detail.summary.worktree_path = Some(wt.worktree_path.to_string_lossy().to_string());
        detail.summary.branch = Some(wt.branch.clone());
        detail.summary.head_sha = Some(wt.head_sha.clone());
        detail.summary.candidate_tree_sha = git_rev_parse_tree(&wt.worktree_path).ok();
        detail.summary.authority_status = AuthorityStatus::Incomplete;
        detail.summary.proof_applicability = ProofApplicability::Missing;
        loop_state.base_branch = wt.base_branch.clone();

        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::RUN_STARTED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({
                "todo_id": task.task_id,
                "branch": wt.branch,
                "base_branch": wt.base_branch,
                "worktree_path": wt.worktree_path.to_string_lossy(),
                "head_sha": wt.head_sha,
                "request_mode": opts.request_mode.as_str(),
            }),
        )?;

        // 5. Resolve bounded context before calling the model provider.
        let ctx_bundle = self.kernel.resolve_bounded_context(
            &wt.worktree_path,
            &agent_id,
            &task.task_id,
            &opts.intent,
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

        loop_state
            .chat_history
            .push(ChatMessage::system(build_system_prompt(
                &ctx_bundle,
                opts.request_mode,
                opts.selection_context.as_ref(),
            )));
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

        Ok((detail, loop_state, repo_root))
    }

    async fn execute_turns(
        &self,
        repo_root: &Path,
        mut detail: RunDetail,
        mut loop_state: PersistedLoopState,
    ) -> Result<RunDetail> {
        let run_id = detail.summary.run_id.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut guard = self.active_controls.lock().expect("active_controls lock");
            guard.insert(
                run_id.clone(),
                ActiveRunControl {
                    cancelled: Arc::clone(&cancelled),
                },
            );
        }

        let result = self
            .execute_turns_inner(repo_root, &mut detail, &mut loop_state, &cancelled)
            .await;

        {
            let mut guard = self.active_controls.lock().expect("active_controls lock");
            guard.remove(&run_id);
        }

        match result {
            Ok(()) => {
                self.reconcile_in_place(repo_root, &mut detail);
                self.persist_state(repo_root, &detail, &loop_state)?;
                Ok(detail)
            }
            Err(err) => {
                let provider_err = err.downcast_ref::<ProviderCallError>();
                let is_cancelled = cancelled.load(Ordering::Acquire)
                    || provider_err
                        .is_some_and(|pe| pe.detail.kind == ProviderErrorKind::Cancelled);
                if is_cancelled {
                    let _ = self.transition_state(
                        repo_root,
                        &mut detail,
                        &mut loop_state,
                        HostRunState::Interrupted,
                        HostSourceType::Pincher,
                    );
                    let _ = self.emit(
                        repo_root,
                        &mut detail,
                        &mut loop_state,
                        event_types::RUN_INTERRUPTED,
                        HostSourceType::Pincher,
                        HostFreshness::Fresh,
                        serde_json::json!({
                            "reason": "cancelled",
                            "custody_preserved": true,
                        }),
                    );
                } else {
                    let safe_err = redact_secrets(&err.to_string());
                    detail.summary.error_message = Some(safe_err.clone());
                    let fail_payload = if let Some(pe) = provider_err {
                        detail.summary.disposition = Some(pe.detail.kind.as_str().to_string());
                        serde_json::json!({
                            "error": safe_err,
                            "provider_error": pe.detail,
                        })
                    } else {
                        serde_json::json!({ "error": safe_err })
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
                }
                let _ = self.persist_state(repo_root, &detail, &loop_state);
                Ok(detail)
            }
        }
    }

    async fn execute_turns_inner(
        &self,
        repo_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let tools = runtime_tool_definitions();
        let worktree_root = PathBuf::from(
            detail
                .summary
                .worktree_path
                .as_deref()
                .ok_or_else(|| anyhow!("missing worktree_path in run state"))?,
        );

        // If a deferred tool call was awaiting human approval and was just approved,
        // execute it immediately before calling the provider again.
        if let Some(deferred) = loop_state.deferred_tool_call.take() {
            let outcome = self
                .handle_tool_call(repo_root, &worktree_root, detail, loop_state, &deferred)
                .await?;
            match outcome {
                ToolStepOutcome::Continue(tool_msg) => {
                    loop_state.chat_history.push(tool_msg);
                }
                ToolStepOutcome::PauseForDecision | ToolStepOutcome::HaltNoProgress => {
                    return Ok(());
                }
            }
        }

        for _turn in 0..loop_state.max_turns {
            if cancelled.load(Ordering::Acquire) {
                return Err(anyhow!("run cancelled"));
            }

            let delta_tx = self.event_tx.clone();
            let delta_meta = DeltaMeta::from_detail(detail);
            let delta_cb: DeltaCallback = Arc::new(move |chunk: &str| {
                if chunk.is_empty() {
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
            let completion = self
                .provider
                .complete_with_options(
                    &loop_state.chat_history,
                    &tools,
                    cancelled,
                    Some(delta_cb),
                    &completion_opts,
                )
                .await?;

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
                self.emit(
                    repo_root,
                    detail,
                    loop_state,
                    event_types::ASSISTANT_MESSAGE,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    serde_json::json!({
                        "content": clean_content,
                        "tool_call_count": completion.tool_calls.len(),
                    }),
                )?;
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
                self.persist_state(repo_root, detail, loop_state)?;
                return Ok(());
            }

            for tc in &completion.tool_calls {
                if cancelled.load(Ordering::Acquire) {
                    return Err(anyhow!("run cancelled"));
                }
                let step = self
                    .handle_tool_call(repo_root, &worktree_root, detail, loop_state, tc)
                    .await?;
                match step {
                    ToolStepOutcome::Continue(msg) => {
                        loop_state.chat_history.push(msg);
                    }
                    ToolStepOutcome::PauseForDecision | ToolStepOutcome::HaltNoProgress => {
                        self.persist_state(repo_root, detail, loop_state)?;
                        return Ok(());
                    }
                }
            }

            detail.modified_files = list_modified_files(&worktree_root, &loop_state.base_branch);
            detail.summary.head_sha = git_rev_parse_head(&worktree_root).ok();
            self.persist_state(repo_root, detail, loop_state)?;
        }

        Err(anyhow!(
            "exceeded maximum governed turns ({}) without finishing",
            loop_state.max_turns
        ))
    }

    async fn handle_tool_call(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        detail: &mut RunDetail,
        loop_state: &mut PersistedLoopState,
        tc: &ModelToolCall,
    ) -> Result<ToolStepOutcome> {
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
                    target_path,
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
                        "admission_digest": admission_digest,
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
                    }),
                )?;

                let result_val = self
                    .execute_admitted_tool(
                        repo_root,
                        worktree_root,
                        canonical_target.as_deref(),
                        detail,
                        loop_state,
                        tc,
                    )
                    .await;

                let (ok, payload) = match result_val {
                    Ok(v) => (v.get("ok").and_then(|b| b.as_bool()).unwrap_or(true), v),
                    Err(err) => (
                        false,
                        serde_json::json!({
                            "ok": false,
                            "error": redact_secrets(&err.to_string()),
                        }),
                    ),
                };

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
                        "ok": ok,
                    }),
                )?;

                if payload
                    .get("no_progress")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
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
                    DEFAULT_COMMAND_TIMEOUT_SECS,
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
                    "stdout": out.stdout,
                    "stderr": out.stderr,
                }))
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
                let outcome = self.kernel.checkpoint_and_validate(
                    repo_root,
                    &canonical_wt,
                    &detail.summary.agent_id,
                    &task_id,
                    &args.commit_message,
                    &args.summary,
                    loop_state.run_project_tests,
                )?;

                detail.summary.head_sha = Some(outcome.candidate_sha.clone());
                detail.summary.candidate_tree_sha = outcome.candidate_tree_sha.clone();
                detail.summary.accepted_base_sha = outcome.accepted_base_sha.clone();
                detail.summary.authority_status = outcome.validation.authority_status;
                detail.summary.proof_applicability = outcome.proof.proof_applicability;
                detail.summary.publication_ready = outcome.validation.publication_ready;
                detail.summary.validation_scope = outcome.validation.validation_scope.clone();
                detail.summary.kernel_receipt_id = outcome.validation.kernel_receipt_id.clone();
                detail.summary.kernel_receipt_sha256 =
                    outcome.validation.kernel_receipt_sha256.clone();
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
                    Ok(serde_json::json!({
                        "ok": true,
                        "passed": true,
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
                    detail.summary.authoritative = true;
                    detail.summary.source_type = HostSourceType::Decapod;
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

                    let next_state =
                        if outcome.validation.authority_status == AuthorityStatus::Blocked {
                            HostRunState::Blocked
                        } else {
                            HostRunState::Active
                        };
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
                        "authority_status": outcome.validation.authority_status.as_str(),
                        "proof_applicability": outcome.proof.proof_applicability.as_str(),
                        "publication_ready": outcome.validation.publication_ready,
                        "candidate_sha": outcome.candidate_sha,
                        "failures": outcome.validation.failures,
                        "instruction": "Decapod validation did not pass. Inspect the exact Decapod failures, repair the root cause, and call validate_and_commit again."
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
                    )
                })))
        {
            detail.summary.authoritative = true;
            detail.summary.publication_ready = false;
            detail.summary.freshness = HostFreshness::Fresh;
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
        }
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
        Ok(serde_json::from_str(&raw)?)
    }

    fn persist_state(
        &self,
        repo_root: &Path,
        detail: &RunDetail,
        loop_state: &PersistedLoopState,
    ) -> Result<()> {
        self.event_store
            .save_observation_snapshot(repo_root, detail)?;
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
                 - When changes are ready, call `validate_and_commit` to checkpoint, commit, and run Decapod + project validation checks.\n\
                 - If validation fails, read the failure diagnostics, fix the root cause, and call `validate_and_commit` again.\n\
                 - Use `request_human_decision` whenever requirements are genuinely ambiguous or need human sign-off.\n\n",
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
    prompt
}
