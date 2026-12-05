//! Autonomous governed multi-turn agent execution loop (`PincherRuntime`).
//!
//! Coordinates prompt admission, Decapod task creation/claim, isolated worktree
//! creation, bounded context resolution, streaming model inference, confined
//! tool execution, human decision pauses/resumes, cooperative cancellation,
//! validation & self-correction, and authoritative Decapod reconciliation.

use crate::host_contract::{
    ConversationMessage, DecisionOption, DecisionReceipt, DeniedActionRecord,
    HOST_CONTRACT_SCHEMA_VERSION, HostEvent, HostFreshness, HostRunState, HostSourceType,
    PendingDecision, RunDetail, RunEventStore, RunSummary, event_types, redact_secrets,
};
use crate::kernel_adapter::{
    ActionAdmissionOutcome, BoundedContextBundle, GovernanceKernel, ProposedAction,
    git_rev_parse_head, list_modified_files,
};
use crate::provider::{ChatMessage, DeltaCallback, ModelProvider, ModelToolCall};
use crate::tools::{
    DEFAULT_COMMAND_TIMEOUT_SECS, EditFileArgs, ListFilesArgs, ReadFileArgs,
    RequestHumanDecisionArgs, RunCommandArgs, SearchFilesArgs, ValidateAndCommitArgs,
    WriteFileArgs, execute_edit_file, execute_list_files, execute_read_file, execute_run_command,
    execute_search_files, execute_write_file, runtime_tool_definitions,
};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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
    deferred_tool_call: Option<ModelToolCall>,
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

    /// Start a governed run and await its completion, pause, block, or failure.
    pub async fn run_intent(&self, opts: StartIntentOptions) -> Result<RunDetail> {
        let (detail, loop_state, repo_root) = self.prepare_run(&opts)?;
        if detail.summary.state == HostRunState::Blocked
            || detail.summary.state == HostRunState::Failed
        {
            return Ok(detail);
        }
        self.execute_turns(&repo_root, detail, loop_state).await
    }

    /// Start a governed run in the background (used by `POST /v1/intents`),
    /// returning immediately after prompt admission and custody binding.
    pub async fn start_intent_background(&self, opts: StartIntentOptions) -> Result<RunDetail> {
        let (detail, loop_state, repo_root) = self.prepare_run(&opts)?;
        if detail.summary.state == HostRunState::Blocked
            || detail.summary.state == HostRunState::Failed
        {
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

        let normalized_action = action.trim().to_ascii_lowercase();
        let receipt = DecisionReceipt {
            receipt_id: format!("rcpt_{}", ulid::Ulid::new().to_string().to_lowercase()),
            decision_id: decision_id.to_string(),
            run_id: run_id.to_string(),
            action: normalized_action.clone(),
            comment: comment.as_ref().map(|c| redact_secrets(c)),
            actor: actor.to_string(),
            decided_at: Utc::now(),
        };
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
            let _ = self.kernel.record_action_effect(
                &repo_root,
                task_id,
                &format!("[decision:{decision_id}] action={normalized_action} actor={actor}"),
            );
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

        self.ensure_worktree_for_resume(&repo_root, &mut detail)?;
        self.transition_state(
            &repo_root,
            &mut detail,
            &mut loop_state,
            HostRunState::Active,
            HostSourceType::Pincher,
        )?;
        self.emit(
            &repo_root,
            &mut detail,
            &mut loop_state,
            event_types::RUN_RESUMED,
            HostSourceType::Decapod,
            HostFreshness::Fresh,
            serde_json::json!({ "trigger": "user_message" }),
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
        if let Some(msg) = optional_message {
            return self.send_message(repo_path, run_id, msg).await;
        }

        let repo_root = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let mut detail = self
            .load_and_reconcile_detail(&repo_root, run_id)?
            .ok_or_else(|| anyhow!("run `{run_id}` not found"))?;
        let mut loop_state = self.load_loop_state(&repo_root, run_id)?;

        self.ensure_worktree_for_resume(&repo_root, &mut detail)?;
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
                repo_path: repo_root.to_string_lossy().to_string(),
                worktree_path: None,
                branch: None,
                head_sha: None,
                agent_id: agent_id.clone(),
                todo_id: None,
                work_unit_id: None,
                transport,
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
            deferred_tool_call: None,
        };

        let intent_payload = serde_json::json!({
            "intent_id": intent_id,
            "repo_path": detail.summary.repo_path,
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
        detail.summary.worktree_path = Some(wt.worktree_path.to_string_lossy().to_string());
        detail.summary.branch = Some(wt.branch.clone());
        detail.summary.head_sha = Some(wt.head_sha.clone());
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
            .push(ChatMessage::system(build_system_prompt(&ctx_bundle)));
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
                if cancelled.load(Ordering::Acquire) {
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
                        serde_json::json!({ "error": safe_err }),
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
                ToolStepOutcome::PauseForDecision => {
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
                );
                let _ = delta_tx.send(ev);
            });

            let completion = self
                .provider
                .complete(&loop_state.chat_history, &tools, cancelled, Some(delta_cb))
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
                    ToolStepOutcome::PauseForDecision => {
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
                let res = execute_write_file(target, &args.content)?;
                if let Some(ref task_id) = detail.summary.todo_id {
                    let _ = self.kernel.record_action_effect(
                        repo_root,
                        task_id,
                        &format!("[write_file] {}", args.path),
                    );
                }
                Ok(res)
            }
            "edit_file" => {
                let args: EditFileArgs = serde_json::from_str(&tc.arguments_json)?;
                let target = canonical_target.ok_or_else(|| anyhow!("missing target"))?;
                let res = execute_edit_file(target, &args.old_text, &args.new_text)?;
                if let Some(ref task_id) = detail.summary.todo_id {
                    let _ = self.kernel.record_action_effect(
                        repo_root,
                        task_id,
                        &format!("[edit_file] {}", args.path),
                    );
                }
                Ok(res)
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
                detail.validations.push(outcome.validation.clone());
                detail.proofs.push(outcome.proof.clone());
                detail.summary.validation_passed = Some(outcome.validation.passed);
                detail.summary.proof_verified = Some(outcome.proof.verified);

                if outcome.validation.passed && outcome.proof.verified {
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
                            "checkpoint_id": outcome.checkpoint_id,
                            "authoritative": true,
                        }),
                    )?;
                    Ok(serde_json::json!({
                        "ok": true,
                        "passed": true,
                        "candidate_sha": outcome.candidate_sha,
                        "checkpoint_id": outcome.checkpoint_id,
                        "pass_count": outcome.validation.pass_count,
                    }))
                } else {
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
                    // Return to Active so the model can autonomously repair and re-validate.
                    self.transition_state(
                        repo_root,
                        detail,
                        loop_state,
                        HostRunState::Active,
                        HostSourceType::Decapod,
                    )?;
                    Ok(serde_json::json!({
                        "ok": false,
                        "passed": false,
                        "candidate_sha": outcome.candidate_sha,
                        "failures": outcome.validation.failures,
                        "instruction": "Validation failed. Inspect the exact failures, fix the root cause, and call validate_and_commit again."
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
        let wt = detail.summary.worktree_path.as_deref().map(Path::new);
        let rec = self.kernel.reconcile_run_authority(
            repo_root,
            wt,
            detail.summary.todo_id.as_deref(),
            detail.validations.last(),
            detail.proofs.last(),
        );
        detail.summary.authoritative = rec.authoritative;
        detail.summary.freshness = rec.freshness;
        if rec.head_sha.is_some() {
            detail.summary.head_sha = rec.head_sha;
        }
        // NEVER allow a stale observation to claim Ready unless Decapod confirms
        // exact-candidate validation + proof for the current HEAD!
        if detail.summary.state == HostRunState::Ready && !rec.ready_verified {
            detail.summary.state = HostRunState::Interrupted;
            detail.summary.authoritative = false;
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
        );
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
}

struct DeltaMeta {
    intent_id: String,
    run_id: String,
    correlation_id: String,
    agent_id: String,
    todo_id: Option<String>,
    work_unit_id: Option<String>,
    transport: String,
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
        }
    }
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

fn build_system_prompt(ctx: &BoundedContextBundle) -> String {
    let mut prompt = String::new();
    prompt.push_str(
        "You are Pincher, an intrinsically governed coding agent running inside an isolated Decapod git worktree.\n\
         Rules:\n\
         - Never attempt to access paths outside the isolated worktree or mutate machine-owned .decapod/ files.\n\
         - Inspect relevant files before editing, make clean minimal changes, and verify your work.\n\
         - When changes are ready, call `validate_and_commit` to checkpoint, commit, and run Decapod + project validation checks.\n\
         - If validation fails, read the failure diagnostics, fix the root cause, and call `validate_and_commit` again.\n\
         - Use `request_human_decision` whenever requirements are genuinely ambiguous or need human sign-off.\n\n",
    );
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
