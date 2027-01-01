use decapod_kernel::core::todo::{self, ClaimMode};
use pincher::governed_run::{MeteredValue, PoisonPolicy, RetryPolicy};
use pincher::host_contract::{
    AutonomousOutcomeState, EgressScope, HostRunState, ProviderErrorKind, RunEventStore,
    event_types,
};
use pincher::kernel_adapter::NativeDecapodAdapter;
use pincher::provider::{
    ChatMessage, DeltaCallback, ModelCompletion, ModelProvider, ModelToolCall, ProviderCallError,
    ProviderFuture, ProviderStatus, ProviderTokenUsage, ScriptedProvider, ScriptedTurn,
    ToolDefinition,
};
use pincher::runtime::{PincherRuntime, RuntimeActionError, StartIntentOptions};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

fn init_temp_git_repo() -> TempDir {
    let dir = TempDir::new().expect("temp git repo");
    let root = dir.path();
    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.name", "Pincher Test"]);
    run_git(root, &["config", "user.email", "test@pincher.local"]);
    run_git(root, &["config", "commit.gpgsign", "false"]);
    fs::write(root.join("README.md"), "# test repo\n").unwrap();
    fs::create_dir_all(root.join(".decapod")).unwrap();
    fs::write(
        root.join(".decapod/config.toml"),
        "schema_version = \"1.0.0\"\n\n[repo]\nproduct_name = \"pincher-test\"\nbackend = \"local\"\n\n[workspace]\nmin_free_bytes = 0\n",
    )
    .unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "initial commit"]);
    dir
}

fn run_git(cwd: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .status()
        .expect("git command");
    assert!(status.success(), "git {:?} failed", args);
}

fn native_adapter(agent_id: &str) -> Arc<NativeDecapodAdapter> {
    Arc::new(NativeDecapodAdapter::new(agent_id).with_worker_binary(env!("CARGO_BIN_EXE_pincher")))
}

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ModelToolCall {
    ModelToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments_json: args.to_string(),
    }
}

fn action_error_code(err: &anyhow::Error) -> Option<&str> {
    err.downcast_ref::<RuntimeActionError>()
        .map(|e| e.code.as_str())
}

// ---------------------------------------------------------------------------
// 1. One-turn allowance, verified edit, pending check, restart, continuation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn one_turn_allowance_preserves_verified_edit_and_restarts_without_fresh_budget() {
    let repo = init_temp_git_repo();
    let repo_canon = fs::canonicalize(repo.path()).unwrap();
    let state_dir = TempDir::new().unwrap();
    let kernel = native_adapter("pincher-100-main");

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1 (only allowed turn): verified edit, verification still pending.
        ScriptedTurn::ResponseWithUsage {
            deltas: vec!["Applying edit to notes.txt.".to_string()],
            tool_calls: vec![tool_call(
                "tc_write_1",
                "write_file",
                serde_json::json!({
                    "path": "notes.txt",
                    "content": "verified edit before turn limit\n"
                }),
            )],
            usage: ProviderTokenUsage {
                input_tokens: Some(420),
                output_tokens: Some(85),
                cached_input_tokens: Some(100),
                reasoning_tokens: Some(0),
            },
        },
        // Turn 2 (only reachable after newly authorized continuation):
        // finishes without repeating the already-confirmed write_file edit.
        ScriptedTurn::ResponseWithUsage {
            deltas: vec!["Continued only the unfinished work.".to_string()],
            tool_calls: Vec::new(),
            usage: ProviderTokenUsage {
                input_tokens: Some(200),
                output_tokens: Some(40),
                cached_input_tokens: Some(50),
                reasoning_tokens: Some(0),
            },
        },
    ]));

    let provider_dyn: Arc<dyn ModelProvider> = provider.clone();
    let runtime = PincherRuntime::new(
        kernel.clone(),
        provider_dyn,
        RunEventStore::new(state_dir.path()),
        "pincher-100-main",
    )
    .with_poison_policy(PoisonPolicy {
        max_consecutive_failures: 2,
        max_total_failures: 2,
        quarantine_on_uncertain_effect: true,
    });

    let mut opts = StartIntentOptions::new(&repo_canon, "Edit notes.txt and verify");
    opts.max_turns = 1;
    opts.run_project_tests = false;

    let detail = runtime
        .run_intent(opts)
        .await
        .expect("run_intent should persist turn-limit disposition cleanly");
    let run_id = detail.summary.run_id.clone();

    // Distinct limit-reached disposition; completion remains blocked.
    assert_eq!(detail.summary.state, HostRunState::Blocked);
    assert_eq!(
        detail.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );
    assert_eq!(
        detail.summary.outcome_state,
        Some(AutonomousOutcomeState::Pending)
    );
    assert!(!detail.summary.publication_ready);
    assert_ne!(detail.summary.validation_passed, Some(true));

    // Zero additional inference or tool calls for a farewell message.
    assert_eq!(provider.recorded_calls().len(), 1);
    assert_eq!(detail.tool_effect_receipts.len(), 1);

    // Reuses #60 resource accounting with exact observed tokens.
    assert_eq!(detail.resource_meters.len(), 1);
    assert_eq!(
        detail.resource_meters[0].input_tokens,
        MeteredValue::observed(420)
    );
    assert_eq!(
        detail.resource_meters[0].output_tokens,
        MeteredValue::observed(85)
    );

    // Exposes last confirmed change, remaining obligation, and allowed next step.
    let err_msg = detail
        .summary
        .error_message
        .as_deref()
        .expect("turn-limit summary should be recorded");
    assert!(err_msg.contains("turn_limit_reached"), "got: {err_msg}");
    assert!(err_msg.contains("notes.txt"), "got: {err_msg}");
    assert!(
        err_msg.contains("run_validation:validate_and_commit"),
        "got: {err_msg}"
    );
    assert!(
        err_msg.contains("authorize_continuation_turn_allowance"),
        "got: {err_msg}"
    );

    // User-visible concise lifecycle agrees with persisted summary.
    let lifecycle = detail
        .concise_lifecycle
        .as_ref()
        .expect("concise_lifecycle should be populated");
    assert!(
        lifecycle.summary.contains("turn_limit_reached"),
        "lifecycle summary should surface turn_limit_reached, got: {}",
        lifecycle.summary
    );
    assert!(
        lifecycle.summary.contains("notes.txt"),
        "lifecycle summary should include last confirmed change, got: {}",
        lifecycle.summary
    );

    // Zero run.failed events; handoff carries existing receipts and replays cleanly.
    let events = runtime.read_events(&repo_canon, &run_id, None).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| e.event_type == event_types::RUN_FAILED),
        "turn-limit stop must not emit run.failed"
    );
    let handoff = detail
        .handoff_envelopes
        .last()
        .expect("turn-limit stop must emit zero-transcript handoff");
    assert_eq!(handoff.terminal_state, "blocked");
    assert!(!handoff.raw_transcript_included);
    assert!(!handoff.grants_readiness);
    assert!(
        handoff
            .evidence_refs
            .iter()
            .any(|r| r.starts_with("tool_effect:") && r.contains("write_file")),
        "evidence_refs should anchor verified edit receipt: {:?}",
        handoff.evidence_refs
    );
    assert!(
        handoff
            .evidence_refs
            .iter()
            .any(|r| r.starts_with("resource_meter:")),
        "evidence_refs should anchor #60 resource meter receipt: {:?}",
        handoff.evidence_refs
    );
    assert!(
        handoff
            .open_obligations
            .iter()
            .any(|o| o == "verify_modified_file:notes.txt"),
        "open_obligations should include modified file verification: {:?}",
        handoff.open_obligations
    );
    assert!(
        handoff
            .open_obligations
            .iter()
            .any(|o| o == "run_validation:validate_and_commit"),
        "open_obligations should include pending validation: {:?}",
        handoff.open_obligations
    );
    assert!(
        handoff
            .open_obligations
            .iter()
            .any(|o| o == "next_step:authorize_continuation_turn_allowance"),
        "open_obligations should include allowed next step: {:?}",
        handoff.open_obligations
    );
    handoff.verify_replay().expect("handoff replays cleanly");

    // Simulate restart with a brand-new PincherRuntime reading persisted state.
    let restarted = PincherRuntime::new(
        kernel,
        provider.clone(),
        RunEventStore::new(state_dir.path()),
        "pincher-100-main",
    );

    // Persisted run, user-visible status, and handoff all agree after restart.
    let reloaded = restarted
        .get_run_detail(&repo_canon, &run_id)
        .unwrap()
        .expect("run should reload after restart");
    assert_eq!(reloaded.summary.state, HostRunState::Blocked);
    assert_eq!(
        reloaded.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );
    assert_eq!(
        reloaded.summary.outcome_state,
        Some(AutonomousOutcomeState::Pending)
    );
    assert_eq!(reloaded.summary.error_message, detail.summary.error_message);
    assert_eq!(
        reloaded
            .concise_lifecycle
            .as_ref()
            .map(|c| c.summary.as_str()),
        detail
            .concise_lifecycle
            .as_ref()
            .map(|c| c.summary.as_str())
    );
    assert_eq!(
        reloaded
            .handoff_envelopes
            .last()
            .map(|h| h.envelope_digest.as_str()),
        Some(handoff.envelope_digest.as_str())
    );

    // Restart with the same allowance: NO fresh budget, NO implicit retry, NO repeated edit.
    let resume_err = restarted
        .resume_run(&repo_canon, &run_id, None)
        .await
        .expect_err("resume_run without new turn allowance must fail closed");
    assert_eq!(action_error_code(&resume_err), Some("TURN_LIMIT_EXHAUSTED"));
    let msg_err = restarted
        .send_message(&repo_canon, &run_id, "please continue")
        .await
        .expect_err("send_message without new turn allowance must fail closed");
    assert_eq!(action_error_code(&msg_err), Some("TURN_LIMIT_EXHAUSTED"));
    assert_eq!(
        provider.recorded_calls().len(),
        1,
        "restart with same allowance must make zero provider calls"
    );

    // With a newly authorized continuation, revalidate ownership + revision and
    // continue only the unfinished work without repeating the edit.
    let continued = restarted
        .continue_run_with_additional_turns(&repo_canon, &run_id, 1)
        .await
        .expect("authorized continuation should resume cleanly");
    assert_eq!(provider.recorded_calls().len(), 2);
    assert_eq!(
        continued.tool_effect_receipts.len(),
        1,
        "verified edit from turn 1 must not be repeated"
    );
    let wt = PathBuf::from(continued.summary.worktree_path.as_deref().unwrap());
    assert_eq!(
        fs::read_to_string(wt.join("notes.txt")).unwrap(),
        "verified edit before turn limit\n"
    );
    assert_ne!(
        continued.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );
}

// ---------------------------------------------------------------------------
// 2. Repeated turn-limit stops never quarantine; real failures preserved
// ---------------------------------------------------------------------------

struct MixedFailureAndTurnLimitProvider {
    calls: AtomicUsize,
    outcomes: Mutex<Vec<Result<ModelCompletion, ProviderCallError>>>,
}

impl MixedFailureAndTurnLimitProvider {
    fn new(outcomes: Vec<Result<ModelCompletion, ProviderCallError>>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            outcomes: Mutex::new(outcomes),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ModelProvider for MixedFailureAndTurnLimitProvider {
    fn status(&self) -> ProviderStatus {
        ProviderStatus {
            configured: true,
            provider_name: "mixed-test".to_string(),
            model: "mixed-model".to_string(),
            endpoint_host: "127.0.0.1".to_string(),
            key_source: "fixture".to_string(),
            is_fixture: true,
            reasoning_effort: None,
            egress_scope: EgressScope::LocalOnly,
            config_revision: "mixed-v1".to_string(),
        }
    }

    fn is_fixture(&self) -> bool {
        true
    }

    fn complete<'a>(
        &'a self,
        _messages: &'a [ChatMessage],
        _tools: &'a [ToolDefinition],
        _cancelled: &'a AtomicBool,
        _on_delta: Option<DeltaCallback>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            let guard = self.outcomes.lock().unwrap();
            let outcome = guard.get(idx).cloned().unwrap_or_else(|| {
                Ok(ModelCompletion {
                    content: "done".to_string(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".to_string()),
                    model: "mixed-model".to_string(),
                    usage: None,
                })
            });
            outcome.map_err(anyhow::Error::new)
        })
    }
}

#[tokio::test]
async fn repeated_turn_limit_stops_do_not_quarantine_and_real_failures_are_preserved() {
    let repo = init_temp_git_repo();
    let repo_canon = fs::canonicalize(repo.path()).unwrap();
    let state_dir = TempDir::new().unwrap();
    let poison_policy = PoisonPolicy {
        max_consecutive_failures: 2,
        max_total_failures: 2,
        quarantine_on_uncertain_effect: true,
    };

    // Part A: 3 consecutive ordinary turn-limit stops exceed max_total_failures=2,
    // yet NEVER quarantine the healthy worker.
    let provider_repeat = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["edit 1".to_string()],
            tool_calls: vec![tool_call(
                "tc_r1",
                "write_file",
                serde_json::json!({"path": "a.txt", "content": "1\n"}),
            )],
        },
        ScriptedTurn::Response {
            deltas: vec!["edit 2".to_string()],
            tool_calls: vec![tool_call(
                "tc_r2",
                "write_file",
                serde_json::json!({"path": "b.txt", "content": "2\n"}),
            )],
        },
        ScriptedTurn::Response {
            deltas: vec!["edit 3".to_string()],
            tool_calls: vec![tool_call(
                "tc_r3",
                "write_file",
                serde_json::json!({"path": "c.txt", "content": "3\n"}),
            )],
        },
        ScriptedTurn::Response {
            deltas: vec!["finished cleanly on 4th turn".to_string()],
            tool_calls: Vec::new(),
        },
    ]));
    let runtime_repeat = PincherRuntime::new(
        native_adapter("pincher-100-repeat"),
        provider_repeat.clone(),
        RunEventStore::new(state_dir.path()),
        "pincher-100-repeat",
    )
    .with_poison_policy(poison_policy.clone());

    let mut opts = StartIntentOptions::new(&repo_canon, "Repeated turn-limit stops");
    opts.max_turns = 1;
    opts.run_project_tests = false;

    let d1 = runtime_repeat.run_intent(opts).await.unwrap();
    let run_id = d1.summary.run_id.clone();
    assert_eq!(
        d1.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );

    let d2 = runtime_repeat
        .continue_run_with_additional_turns(&repo_canon, &run_id, 1)
        .await
        .expect("2nd turn-limit stop must not be quarantined");
    assert_eq!(
        d2.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );

    let d3 = runtime_repeat
        .continue_run_with_additional_turns(&repo_canon, &run_id, 1)
        .await
        .expect("3rd turn-limit stop (exceeding max_total_failures=2) must not be quarantined");
    assert_eq!(
        d3.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );

    let d4 = runtime_repeat
        .continue_run_with_additional_turns(&repo_canon, &run_id, 1)
        .await
        .expect("4th authorized continuation must still succeed without quarantine");
    assert_ne!(d4.summary.state, HostRunState::Failed);
    assert_eq!(provider_repeat.recorded_calls().len(), 4);

    // Part B: A real provider failure preceding a turn-limit stop is preserved;
    // the turn-limit stop consumes NO failure quota; a subsequent real provider
    // failure hits max_total_failures=2 and quarantines the run.
    let provider_mixed = Arc::new(MixedFailureAndTurnLimitProvider::new(vec![
        Err(
            ProviderCallError::new(ProviderErrorKind::ModelUnavailable, "real upstream 503")
                .with_retryable(false),
        ),
        Ok(ModelCompletion {
            content: "editing after recovering from real error".to_string(),
            tool_calls: vec![tool_call(
                "tc_after_real_err",
                "write_file",
                serde_json::json!({"path": "preserved.txt", "content": "ok\n"}),
            )],
            finish_reason: Some("tool_calls".to_string()),
            model: "mixed-model".to_string(),
            usage: None,
        }),
        Err(
            ProviderCallError::new(ProviderErrorKind::Timeout, "second real provider timeout")
                .with_retryable(false),
        ),
    ]));
    let runtime_mixed = PincherRuntime::new(
        native_adapter("pincher-100-mixed"),
        provider_mixed.clone(),
        RunEventStore::new(state_dir.path()),
        "pincher-100-mixed",
    )
    .with_retry_policy(RetryPolicy::no_retry())
    .with_poison_policy(poison_policy);

    let mut opts_mixed = StartIntentOptions::new(&repo_canon, "Preserve real failure across limit");
    opts_mixed.max_turns = 1;
    opts_mixed.run_project_tests = false;

    // 1st real failure -> total_failures=1 (not yet quarantined).
    let f1 = runtime_mixed.run_intent(opts_mixed).await.unwrap();
    let mixed_id = f1.summary.run_id.clone();
    assert_eq!(f1.summary.state, HostRunState::Failed);

    // Resume -> verified edit hits turn_limit_reached, consuming 0 failure quota
    // while preserving prior_total_failures=1.
    let paused = runtime_mixed
        .resume_run(&repo_canon, &mixed_id, None)
        .await
        .expect("resume after 1st real failure should reach turn limit cleanly");
    assert_eq!(paused.summary.state, HostRunState::Blocked);
    assert_eq!(
        paused.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );
    let mixed_events = runtime_mixed
        .read_events(&repo_canon, &mixed_id, None)
        .unwrap();
    let tl_handoff_ev = mixed_events
        .iter()
        .rev()
        .find(|e| {
            e.event_type == event_types::HANDOFF_ENVELOPE_EMITTED
                && e.payload.get("disposition").and_then(|v| v.as_str())
                    == Some("turn_limit_reached")
        })
        .expect("turn-limit handoff event must be present");
    assert_eq!(
        tl_handoff_ev
            .payload
            .get("failure_quota_consumed")
            .and_then(|v| v.as_bool()),
        Some(false)
    );
    assert_eq!(
        tl_handoff_ev
            .payload
            .get("prior_total_failures")
            .and_then(|v| v.as_u64()),
        Some(1)
    );

    // 2nd real provider error on continuation -> brings total_failures to 2 -> quarantined!
    let f2 = runtime_mixed
        .continue_run_with_additional_turns(&repo_canon, &mixed_id, 1)
        .await
        .unwrap();
    assert_eq!(f2.summary.state, HostRunState::Failed);

    let poisoned_err = runtime_mixed
        .continue_run_with_additional_turns(&repo_canon, &mixed_id, 1)
        .await
        .expect_err("quarantined run must fail closed");
    assert_eq!(action_error_code(&poisoned_err), Some("RUN_POISONED"));
    assert!(
        poisoned_err.to_string().contains("real upstream 503"),
        "original real error must be preserved across turn-limit stop: {poisoned_err}"
    );
    assert_eq!(provider_mixed.call_count(), 3);
}

// ---------------------------------------------------------------------------
// 3. Authorized continuation revalidates current revision (drift rejected)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn authorized_continuation_rejects_worktree_revision_drift() {
    let repo = init_temp_git_repo();
    let repo_canon = fs::canonicalize(repo.path()).unwrap();
    let state_dir = TempDir::new().unwrap();

    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["editing file".to_string()],
            tool_calls: vec![tool_call(
                "tc_drift_1",
                "write_file",
                serde_json::json!({"path": "drift.txt", "content": "v1\n"}),
            )],
        },
        ScriptedTurn::Response {
            deltas: vec!["should never execute on drifted head".to_string()],
            tool_calls: Vec::new(),
        },
    ]));
    let runtime = PincherRuntime::new(
        native_adapter("pincher-100-drift"),
        provider.clone(),
        RunEventStore::new(state_dir.path()),
        "pincher-100-drift",
    );

    let mut opts = StartIntentOptions::new(&repo_canon, "Edit drift.txt");
    opts.max_turns = 1;
    opts.run_project_tests = false;

    let paused = runtime.run_intent(opts).await.unwrap();
    assert_eq!(
        paused.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );

    // Externally advance the worktree HEAD commit while paused.
    let wt = PathBuf::from(paused.summary.worktree_path.as_deref().unwrap());
    fs::write(wt.join("external.txt"), "external commit\n").unwrap();
    run_git(&wt, &["add", "external.txt"]);
    run_git(&wt, &["commit", "-m", "external drift commit"]);

    let err = runtime
        .continue_run_with_additional_turns(&repo_canon, &paused.summary.run_id, 1)
        .await
        .expect_err("drifted worktree revision must be rejected before continuing");
    assert_eq!(action_error_code(&err), Some("STALE_CONTEXT_REJECTED"));
    assert_eq!(
        provider.recorded_calls().len(),
        1,
        "provider must not be invoked when revision revalidation fails"
    );
}

// ---------------------------------------------------------------------------
// 4. Stronger stop reasons: completion on last turn, cancellation,
//    lost ownership, and failed final checkpoint
// ---------------------------------------------------------------------------

struct CancellingProvider {
    called: AtomicUsize,
}

impl ModelProvider for CancellingProvider {
    fn status(&self) -> ProviderStatus {
        ProviderStatus {
            configured: true,
            provider_name: "cancel-test".to_string(),
            model: "cancel-model".to_string(),
            endpoint_host: "127.0.0.1".to_string(),
            key_source: "fixture".to_string(),
            is_fixture: true,
            reasoning_effort: None,
            egress_scope: EgressScope::LocalOnly,
            config_revision: "cancel-v1".to_string(),
        }
    }

    fn is_fixture(&self) -> bool {
        true
    }

    fn complete<'a>(
        &'a self,
        _messages: &'a [ChatMessage],
        _tools: &'a [ToolDefinition],
        cancelled: &'a AtomicBool,
        _on_delta: Option<DeltaCallback>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.called.fetch_add(1, Ordering::SeqCst);
            // Simulate cooperative cancellation arriving right on the final turn.
            cancelled.store(true, Ordering::Release);
            Ok(ModelCompletion {
                content: "mid-turn before cancel".to_string(),
                tool_calls: vec![tool_call(
                    "tc_cancelled",
                    "write_file",
                    serde_json::json!({"path": "never.txt", "content": "x\n"}),
                )],
                finish_reason: Some("tool_calls".to_string()),
                model: "cancel-model".to_string(),
                usage: None,
            })
        })
    }
}

struct SabotageFinalCheckpointProvider {
    state_dir: PathBuf,
    repo_canon: PathBuf,
}

impl ModelProvider for SabotageFinalCheckpointProvider {
    fn status(&self) -> ProviderStatus {
        ProviderStatus {
            configured: true,
            provider_name: "checkpoint-fail-test".to_string(),
            model: "checkpoint-fail-model".to_string(),
            endpoint_host: "127.0.0.1".to_string(),
            key_source: "fixture".to_string(),
            is_fixture: true,
            reasoning_effort: None,
            egress_scope: EgressScope::LocalOnly,
            config_revision: "cp-v1".to_string(),
        }
    }

    fn is_fixture(&self) -> bool {
        true
    }

    fn complete<'a>(
        &'a self,
        _messages: &'a [ChatMessage],
        _tools: &'a [ToolDefinition],
        _cancelled: &'a AtomicBool,
        _on_delta: Option<DeltaCallback>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            // Find the persisted run_id in the event store and place a directory
            // at `<run_id>.loop.json.tmp` so `persist_state` fails at the final
            // checkpoint right after `write_file` succeeds.
            let store = RunEventStore::new(&self.state_dir);
            let run_ids = store.list_run_ids(&self.repo_canon).unwrap_or_default();
            if let Some(run_id) = run_ids.last() {
                let tmp_path = store
                    .repo_runs_dir(&self.repo_canon)
                    .join(format!("{run_id}.loop.json"))
                    .with_extension("loop.json.tmp");
                let _ = fs::create_dir_all(&tmp_path);
            }
            Ok(ModelCompletion {
                content: "editing before checkpoint failure".to_string(),
                tool_calls: vec![tool_call(
                    "tc_cp_fail",
                    "write_file",
                    serde_json::json!({"path": "cp.txt", "content": "edited\n"}),
                )],
                finish_reason: Some("tool_calls".to_string()),
                model: "checkpoint-fail-model".to_string(),
                usage: None,
            })
        })
    }
}

#[tokio::test]
async fn stronger_stop_reasons_and_failed_final_checkpoint_are_never_masked() {
    let repo = init_temp_git_repo();
    let repo_canon = fs::canonicalize(repo.path()).unwrap();
    let state_dir = TempDir::new().unwrap();

    // Case A: Completion on the last turn (no pending tool calls) is NOT turn_limit_reached.
    let provider_complete = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["Completed directly on the final allowed turn.".to_string()],
        tool_calls: Vec::new(),
    }]));
    let runtime_complete = PincherRuntime::new(
        native_adapter("pincher-100-complete"),
        provider_complete,
        RunEventStore::new(state_dir.path()),
        "pincher-100-complete",
    );
    let mut opts_complete = StartIntentOptions::new(&repo_canon, "Complete on last turn");
    opts_complete.max_turns = 1;
    opts_complete.run_project_tests = false;
    let done = runtime_complete.run_intent(opts_complete).await.unwrap();
    assert_ne!(
        done.summary.disposition.as_deref(),
        Some("turn_limit_reached"),
        "completion on the last turn must not be marked turn_limit_reached"
    );
    assert_ne!(done.summary.state, HostRunState::Failed);

    // Case B: Cancellation on the last turn is NOT masked by turn_limit_reached.
    let runtime_cancel = PincherRuntime::new(
        native_adapter("pincher-100-cancel"),
        Arc::new(CancellingProvider {
            called: AtomicUsize::new(0),
        }),
        RunEventStore::new(state_dir.path()),
        "pincher-100-cancel",
    );
    let mut opts_cancel = StartIntentOptions::new(&repo_canon, "Cancel on last turn");
    opts_cancel.max_turns = 1;
    opts_cancel.run_project_tests = false;
    let cancelled = runtime_cancel.run_intent(opts_cancel).await.unwrap();
    assert_eq!(cancelled.summary.state, HostRunState::Interrupted);
    assert_ne!(
        cancelled.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );
    let cancel_events = runtime_cancel
        .read_events(&repo_canon, &cancelled.summary.run_id, None)
        .unwrap();
    assert!(
        cancel_events
            .iter()
            .any(|e| e.event_type == event_types::RUN_INTERRUPTED)
    );

    // Case C: Failed final checkpoint must return Err and MUST NOT imply a usable handoff.
    let cp_state_dir = TempDir::new().unwrap();
    let runtime_cp_fail = PincherRuntime::new(
        native_adapter("pincher-100-cp-fail"),
        Arc::new(SabotageFinalCheckpointProvider {
            state_dir: cp_state_dir.path().to_path_buf(),
            repo_canon: repo_canon.clone(),
        }),
        RunEventStore::new(cp_state_dir.path()),
        "pincher-100-cp-fail",
    );
    let mut opts_cp = StartIntentOptions::new(&repo_canon, "Fail final checkpoint");
    opts_cp.max_turns = 1;
    opts_cp.run_project_tests = false;
    let cp_err = runtime_cp_fail
        .run_intent(opts_cp)
        .await
        .expect_err("failed final checkpoint must return Err rather than implying usable handoff");
    assert!(
        cp_err.to_string().contains("checkpoint persistence failed"),
        "expected checkpoint persistence error, got: {cp_err}"
    );
    let store = RunEventStore::new(cp_state_dir.path());
    let cp_run_ids = store.list_run_ids(&repo_canon).unwrap();
    assert_eq!(cp_run_ids.len(), 1);
    let cp_events = runtime_cp_fail
        .read_events(&repo_canon, &cp_run_ids[0], None)
        .unwrap();
    assert!(
        !cp_events
            .iter()
            .any(|e| e.event_type == event_types::HANDOFF_ENVELOPE_EMITTED),
        "failed final checkpoint must not emit a usable handoff envelope"
    );
    let cp_snapshot = runtime_cp_fail
        .get_run_detail(&repo_canon, &cp_run_ids[0])
        .unwrap()
        .expect("initial snapshot exists");
    assert!(
        cp_snapshot.handoff_envelopes.is_empty(),
        "failed final checkpoint must not persist a handoff envelope"
    );
    assert_ne!(
        cp_snapshot.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );
}

// ---------------------------------------------------------------------------
// 5. Lost ownership: rejected on continuation AND never masked at turn limit
// ---------------------------------------------------------------------------

struct DisplaceLeaseProvider {
    repo_canon: PathBuf,
    state_dir: PathBuf,
    actor_a: String,
    actor_b: String,
}

impl ModelProvider for DisplaceLeaseProvider {
    fn status(&self) -> ProviderStatus {
        ProviderStatus {
            configured: true,
            provider_name: "displace-test".to_string(),
            model: "displace-model".to_string(),
            endpoint_host: "127.0.0.1".to_string(),
            key_source: "fixture".to_string(),
            is_fixture: true,
            reasoning_effort: None,
            egress_scope: EgressScope::LocalOnly,
            config_revision: "displace-v1".to_string(),
        }
    }

    fn is_fixture(&self) -> bool {
        true
    }

    fn complete<'a>(
        &'a self,
        _messages: &'a [ChatMessage],
        _tools: &'a [ToolDefinition],
        _cancelled: &'a AtomicBool,
        _on_delta: Option<DeltaCallback>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            let store = RunEventStore::new(&self.state_dir);
            if let Some(run_id) = store
                .list_run_ids(&self.repo_canon)
                .unwrap_or_default()
                .last()
                && let Ok(Some(detail)) = store.load_observation_snapshot(&self.repo_canon, run_id)
                && let Some(task_id) = detail.summary.todo_id.as_deref()
            {
                let store_root = self.repo_canon.join(".decapod").join("data");
                let _ = todo::release_task_as_actor(&store_root, task_id, &self.actor_a);
                let _ = todo::claim_task_with_lease(
                    &store_root,
                    task_id,
                    &self.actor_b,
                    ClaimMode::Exclusive,
                    Some(3600),
                    Some("intent:competing-session-b".to_string()),
                );
            }
            Ok(ModelCompletion {
                content: "attempting edit as ownership is lost".to_string(),
                tool_calls: vec![tool_call(
                    "tc_lost_owner",
                    "read_file",
                    serde_json::json!({"path": "README.md"}),
                )],
                finish_reason: Some("tool_calls".to_string()),
                model: "displace-model".to_string(),
                usage: None,
            })
        })
    }
}

#[tokio::test]
async fn lost_ownership_is_rejected_on_continuation_and_never_masked_at_turn_limit() {
    let repo = init_temp_git_repo();
    let repo_canon = fs::canonicalize(repo.path()).unwrap();
    let state_dir = TempDir::new().unwrap();

    // Part A: Run pauses at turn_limit_reached; competing session steals lease before
    // authorized continuation -> continue_run_with_additional_turns fails closed with
    // COMPETING_SESSION_CONFLICT and zero additional provider calls.
    let actor_a = "pincher-100-owner-a";
    let actor_b = "pincher-100-owner-b";
    let provider_a = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["editing before ownership takeover".to_string()],
            tool_calls: vec![tool_call(
                "tc_owner_a_1",
                "write_file",
                serde_json::json!({"path": "owned.txt", "content": "by a\n"}),
            )],
        },
        ScriptedTurn::Response {
            deltas: vec!["must not execute after losing ownership".to_string()],
            tool_calls: Vec::new(),
        },
    ]));
    let runtime_a = PincherRuntime::new(
        native_adapter(actor_a),
        provider_a.clone(),
        RunEventStore::new(state_dir.path()),
        actor_a,
    );
    let mut opts_a = StartIntentOptions::new(&repo_canon, "Edit owned.txt");
    opts_a.agent_id = Some(actor_a.to_string());
    opts_a.max_turns = 1;
    opts_a.run_project_tests = false;

    let paused = runtime_a.run_intent(opts_a).await.unwrap();
    assert_eq!(
        paused.summary.disposition.as_deref(),
        Some("turn_limit_reached")
    );
    let task_id = paused.summary.todo_id.as_deref().unwrap();

    // Competing Session B displaces Session A's lease.
    let store_root = repo_canon.join(".decapod").join("data");
    todo::release_task_as_actor(&store_root, task_id, actor_a).expect("release lease");
    todo::claim_task_with_lease(
        &store_root,
        task_id,
        actor_b,
        ClaimMode::Exclusive,
        Some(3600),
        Some("intent:competing-session-b".to_string()),
    )
    .expect("competing claim");

    let err = runtime_a
        .continue_run_with_additional_turns(&repo_canon, &paused.summary.run_id, 1)
        .await
        .expect_err("lost ownership must be rejected before authorized continuation");
    assert_eq!(action_error_code(&err), Some("COMPETING_SESSION_CONFLICT"));
    assert_eq!(
        provider_a.recorded_calls().len(),
        1,
        "provider must not be called when ownership was lost"
    );

    // Part B: Ownership is lost DURING the final turn -> stronger stop reason
    // (competing_session_conflict / Uncertain) is NOT masked by turn_limit_reached.
    let repo2 = init_temp_git_repo();
    let repo2_canon = fs::canonicalize(repo2.path()).unwrap();
    let state_dir2 = TempDir::new().unwrap();
    let runtime_b = PincherRuntime::new(
        native_adapter(actor_a),
        Arc::new(DisplaceLeaseProvider {
            repo_canon: repo2_canon.clone(),
            state_dir: state_dir2.path().to_path_buf(),
            actor_a: actor_a.to_string(),
            actor_b: actor_b.to_string(),
        }),
        RunEventStore::new(state_dir2.path()),
        actor_a,
    );
    let mut opts_b = StartIntentOptions::new(&repo2_canon, "Read while lease displaced");
    opts_b.agent_id = Some(actor_a.to_string());
    opts_b.max_turns = 1;
    opts_b.run_project_tests = false;

    let displaced = runtime_b.run_intent(opts_b).await.unwrap();
    assert_eq!(displaced.summary.state, HostRunState::Blocked);
    assert_eq!(
        displaced.summary.disposition.as_deref(),
        Some("competing_session_conflict")
    );
    assert_eq!(
        displaced.summary.outcome_state,
        Some(AutonomousOutcomeState::Uncertain)
    );
}
