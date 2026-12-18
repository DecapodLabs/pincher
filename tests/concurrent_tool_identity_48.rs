use anyhow::Result;
use chrono::Utc;
use pincher::governed_run::{
    CustodyBinding, ReconciliationStatus, RepositoryRef, ResourceMeterAccumulator, SessionRef,
    TaskRef, WorkUnitRef, WorkspaceRef,
};
use pincher::host_contract::{
    CheckApplicabilityStatus, CheckEvidenceRecord, ContinuationDisposition,
    EvidenceContinuationInput, HANDOFF_ENVELOPE_V2_SCHEMA_VERSION, HandoffEnvelopeV2, HostEvent,
    HostFreshness, HostRunState, HostSourceType, IndependentAssessment, ObservationCoverageStatus,
    ProgressDeltaKind, RequestMode, RunEventStore, ToolActionIdentity, ToolActualEffectState,
    ToolDeliveryEvent, ToolExecutionLedger, ToolOutcomeStatus, ToolPermissionState,
    ToolRetryDecision, ToolWorkScope, compute_working_state_snapshot, evaluate_check_applicability,
    evaluate_evidence_continuation, event_types, qualify_progress_delta,
    reconstruct_tool_ledger_from_events,
};
use pincher::kernel_adapter::{
    ActionAdmissionOutcome, AuthorityReconciliation, BoundedContextBundle,
    CheckpointValidationOutcome, CloudDecisionEvidence, CloudVerificationOutcome,
    DecisionExecutionOutcome, GovernanceKernel, GovernanceTransport, MediatedWriteOutcome,
    NativeDecapodAdapter, ProcessDecapodAdapter, PromptAdmission, ProposedAction, RecoveryOutcome,
    TaskHandle, WorktreeHandle,
};
use pincher::provider::{ModelToolCall, ScriptedProvider, ScriptedTurn};
use pincher::runtime::{PincherRuntime, StartIntentOptions};
use pincher::tools::{
    DiscoveredToolDescriptor, LiveToolGrantStatus, MAX_CONCURRENT_TOOL_CALLS,
    REQUIRED_GOVERNANCE_TOOLS, ToolDiscoveryPolicy, discover_tools_for_context,
    partition_tool_call_waves, verify_live_tool_grant,
};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tempfile::TempDir;

fn init_disposable_repo(agent_id: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["init", "-b", "main"])
            .status()
            .unwrap()
            .success()
    );
    for args in [
        ["config", "user.name", "Pincher Conformance Test"],
        ["config", "user.email", "conformance@example.com"],
        ["config", "commit.gpgsign", "false"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("README.md"), "# Disposable Workspace\n").unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    fs::write(root.join("docs/info.txt"), "read-only documentation\n").unwrap();

    let kernel = NativeDecapodAdapter::new(agent_id);
    kernel.ensure_local_repo_initialized(root, true).unwrap();
    fs::write(
        root.join(".decapod/config.toml"),
        "schema_version = \"1.0.0\"\n[repo]\nbackend = \"local\"\nbase_branch = \"main\"\nmode = \"local\"\n",
    )
    .unwrap();
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["add", "."])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "init disposable workspace"])
            .status()
            .unwrap()
            .success()
    );
    dir
}

/// Thin test observer delegating 100% of governance authority to [`NativeDecapodAdapter`]
/// while measuring true in-flight concurrency across mediated writes and counting
/// validation invocations (proving cached validation is never replayed).
struct ObservingKernel {
    inner: NativeDecapodAdapter,
    in_flight_writes: Arc<AtomicUsize>,
    max_concurrent_writes: Arc<AtomicUsize>,
    write_delay_ms: u64,
    validation_calls: Arc<AtomicUsize>,
}

impl ObservingKernel {
    fn new(agent_id: &str, write_delay_ms: u64) -> Self {
        Self {
            inner: NativeDecapodAdapter::new(agent_id),
            in_flight_writes: Arc::new(AtomicUsize::new(0)),
            max_concurrent_writes: Arc::new(AtomicUsize::new(0)),
            write_delay_ms,
            validation_calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl GovernanceKernel for ObservingKernel {
    fn transport(&self) -> GovernanceTransport {
        self.inner.transport()
    }

    fn kernel_version(&self) -> String {
        self.inner.kernel_version()
    }

    fn evaluate_prompt(&self, prompt: &str) -> Result<PromptAdmission> {
        self.inner.evaluate_prompt(prompt)
    }

    fn ensure_local_repo_initialized(&self, repo_root: &Path, auto_init: bool) -> Result<bool> {
        self.inner
            .ensure_local_repo_initialized(repo_root, auto_init)
    }

    fn initialize_repository_with_specs(&self, repo_root: &Path) -> Result<()> {
        self.inner.initialize_repository_with_specs(repo_root)
    }

    fn create_and_claim_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
    ) -> Result<TaskHandle> {
        self.inner
            .create_and_claim_task(repo_root, agent_id, title, intent)
    }

    fn ensure_isolated_worktree(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
    ) -> Result<WorktreeHandle> {
        self.inner
            .ensure_isolated_worktree(repo_root, agent_id, task_id, branch_hint)
    }

    fn resolve_bounded_context(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<BoundedContextBundle> {
        self.inner
            .resolve_bounded_context(worktree_root, agent_id, task_id, intent)
    }

    fn admit_action(
        &self,
        worktree_root: &Path,
        action: &ProposedAction,
        approved_targets: &[String],
    ) -> ActionAdmissionOutcome {
        self.inner
            .admit_action(worktree_root, action, approved_targets)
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
        let now_active = self.in_flight_writes.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_concurrent_writes
            .fetch_max(now_active, Ordering::SeqCst);
        if self.write_delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(self.write_delay_ms));
        }
        let res = self.inner.execute_mediated_write(
            repo_root,
            worktree_root,
            agent_id,
            task_id,
            rel_path,
            content,
            purpose,
        );
        self.in_flight_writes.fetch_sub(1, Ordering::SeqCst);
        res
    }

    fn record_action_effect(&self, repo_root: &Path, task_id: &str, summary: &str) -> Result<()> {
        self.inner.record_action_effect(repo_root, task_id, summary)
    }

    fn approve_workbranch_plan(&self, worktree_root: &Path) -> Result<()> {
        self.inner.approve_workbranch_plan(worktree_root)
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
        self.validation_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.checkpoint_and_validate(
            repo_root,
            worktree_root,
            agent_id,
            task_id,
            commit_message,
            summary,
            run_project_tests,
        )
    }

    fn reconcile_run_authority(
        &self,
        repo_root: &Path,
        worktree_root: Option<&Path>,
        task_id: Option<&str>,
        validation: Option<&pincher::host_contract::ValidationRecord>,
        proof: Option<&pincher::host_contract::ProofRecord>,
    ) -> AuthorityReconciliation {
        self.inner
            .reconcile_run_authority(repo_root, worktree_root, task_id, validation, proof)
    }

    fn recover_ordinary_blocker(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        blocker_code: &str,
    ) -> Result<RecoveryOutcome> {
        self.inner.recover_ordinary_blocker(
            repo_root,
            worktree_root,
            agent_id,
            task_id,
            blocker_code,
        )
    }

    fn consume_decision_and_execute(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        decision: &pincher::host_contract::PendingDecision,
        receipt: &pincher::host_contract::DecisionReceipt,
        run_project_tests: bool,
    ) -> Result<DecisionExecutionOutcome> {
        self.inner.consume_decision_and_execute(
            repo_root,
            worktree_root,
            agent_id,
            task_id,
            decision,
            receipt,
            run_project_tests,
        )
    }

    fn verify_cloud_decision(
        &self,
        decision: &pincher::host_contract::PendingDecision,
        evidence: Option<&CloudDecisionEvidence>,
    ) -> CloudVerificationOutcome {
        self.inner.verify_cloud_decision(decision, evidence)
    }

    fn current_task_lease_generation(&self, repo_root: &Path, task_id: &str) -> Option<u64> {
        self.inner.current_task_lease_generation(repo_root, task_id)
    }
}

#[tokio::test]
async fn disjoint_concurrent_read_write_and_overlapping_kernel_policy_serialization_48() {
    let repo = init_disposable_repo("pincher-48-concurrent");
    let wt_dummy = repo.path();

    // 1. Verify wave partitioning never claims tools are safe solely from distinct IDs.
    let disjoint_batch = vec![
        ModelToolCall {
            id: "tc_1".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({"path": "src/alpha.txt", "content": "alpha\n"})
                .to_string(),
        },
        ModelToolCall {
            id: "tc_2".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({"path": "src/beta.txt", "content": "beta\n"})
                .to_string(),
        },
        ModelToolCall {
            id: "tc_3".to_string(),
            name: "read_file".to_string(),
            arguments_json: serde_json::json!({"path": "docs/info.txt"}).to_string(),
        },
    ];
    let disjoint_waves = partition_tool_call_waves(wt_dummy, &disjoint_batch);
    assert_eq!(disjoint_waves.len(), 1);
    assert!(disjoint_waves[0].concurrent);
    assert_eq!(disjoint_waves[0].indices, vec![0, 1, 2]);

    // Overlapping normalized path aliases (`./src/alpha.txt` vs `src/sub/../alpha.txt`) MUST serialize!
    let alias_overlap = vec![
        ModelToolCall {
            id: "tc_a".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({"path": "./src/alpha.txt", "content": "1\n"})
                .to_string(),
        },
        ModelToolCall {
            id: "tc_b".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({"path": "src/sub/../alpha.txt", "content": "2\n"})
                .to_string(),
        },
    ];
    let overlap_waves = partition_tool_call_waves(wt_dummy, &alias_overlap);
    assert_eq!(overlap_waves.len(), 2);
    assert!(!overlap_waves[0].concurrent);
    assert!(!overlap_waves[1].concurrent);

    // Same-file read + write and whole-tree search + write MUST serialize!
    let read_write_overlap = vec![
        ModelToolCall {
            id: "tc_rw1".to_string(),
            name: "read_file".to_string(),
            arguments_json: serde_json::json!({"path": "src/alpha.txt"}).to_string(),
        },
        ModelToolCall {
            id: "tc_rw2".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({"path": "src/alpha.txt", "content": "x\n"})
                .to_string(),
        },
    ];
    assert_eq!(
        partition_tool_call_waves(wt_dummy, &read_write_overlap).len(),
        2
    );

    let search_write_overlap = vec![
        ModelToolCall {
            id: "tc_sw1".to_string(),
            name: "search_files".to_string(),
            arguments_json: serde_json::json!({"query": "value"}).to_string(),
        },
        ModelToolCall {
            id: "tc_sw2".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({"path": "src/gamma.txt", "content": "g\n"})
                .to_string(),
        },
    ];
    assert_eq!(
        partition_tool_call_waves(wt_dummy, &search_write_overlap).len(),
        2
    );

    // Shared-workspace commands & duplicate tool_call_id MUST serialize!
    let shared_cmd = vec![
        ModelToolCall {
            id: "tc_cmd".to_string(),
            name: "run_command".to_string(),
            arguments_json:
                serde_json::json!({"command": "echo", "args": ["ok"], "reason": "check"})
                    .to_string(),
        },
        ModelToolCall {
            id: "tc_w".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({"path": "src/delta.txt", "content": "d\n"})
                .to_string(),
        },
    ];
    let cmd_waves = partition_tool_call_waves(wt_dummy, &shared_cmd);
    assert_eq!(cmd_waves.len(), 2);
    assert!(!cmd_waves[0].concurrent);

    let dup_id_calls = vec![
        ModelToolCall {
            id: "dup_id".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({"path": "src/x.txt", "content": "x\n"}).to_string(),
        },
        ModelToolCall {
            id: "dup_id".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({"path": "src/y.txt", "content": "y\n"}).to_string(),
        },
    ];
    assert_eq!(partition_tool_call_waves(wt_dummy, &dup_id_calls).len(), 2);

    // Concurrency bound splits waves above MAX_CONCURRENT_TOOL_CALLS.
    let over_cap: Vec<ModelToolCall> = (0..(MAX_CONCURRENT_TOOL_CALLS + 2))
        .map(|i| ModelToolCall {
            id: format!("tc_cap_{i}"),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({
                "path": format!("src/f_{i}.txt"),
                "content": format!("v{i}\n")
            })
            .to_string(),
        })
        .collect();
    let cap_waves = partition_tool_call_waves(wt_dummy, &over_cap);
    assert_eq!(cap_waves.len(), 2);
    assert_eq!(cap_waves[0].indices.len(), MAX_CONCURRENT_TOOL_CALLS);
    assert_eq!(cap_waves[1].indices.len(), 2);

    // 2. Execute real concurrent disjoint reads/writes + denied protected write + serialized overlapping edits.
    let cache = TempDir::new().unwrap();
    let store = RunEventStore::new(cache.path());
    let kernel = Arc::new(ObservingKernel::new("pincher-48-concurrent", 120));
    let max_conc_ref = Arc::clone(&kernel.max_concurrent_writes);

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: 2 disjoint writes + 1 disjoint read + 1 disallowed protected write in the SAME turn.
        ScriptedTurn::Response {
            deltas: vec!["Running disjoint batch".to_string()],
            tool_calls: vec![
                ModelToolCall {
                    id: "tc_w_alpha".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "src/alpha.txt",
                        "content": "alpha_v1\n"
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "tc_w_beta".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "src/beta.txt",
                        "content": "beta_v1\n"
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "tc_r_doc".to_string(),
                    name: "read_file".to_string(),
                    arguments_json: serde_json::json!({ "path": "docs/info.txt" }).to_string(),
                },
                ModelToolCall {
                    id: "tc_deny_decapod".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": ".decapod/config.toml",
                        "content": "tampered"
                    })
                    .to_string(),
                },
            ],
        },
        // Turn 2: Overlapping edits on the SAME file alias (`./src/alpha.txt` -> `src/alpha.txt`) MUST serialize cleanly.
        ScriptedTurn::Response {
            deltas: vec!["Running serialized overlapping edits".to_string()],
            tool_calls: vec![
                ModelToolCall {
                    id: "tc_ov_1".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "./src/alpha.txt",
                        "content": "alpha_v2\n"
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "tc_ov_2".to_string(),
                    name: "edit_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "src/alpha.txt",
                        "old_text": "alpha_v2",
                        "new_text": "alpha_v3"
                    })
                    .to_string(),
                },
            ],
        },
        ScriptedTurn::Response {
            deltas: vec!["Completed concurrent and serialized batches.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let runtime = PincherRuntime::new(kernel, provider, store.clone(), "pincher-48-concurrent");
    let mut opts =
        StartIntentOptions::new(repo.path(), "Execute disjoint concurrent writes safely");
    opts.run_project_tests = false;
    let detail = runtime.run_intent(opts).await.unwrap();

    // Prove genuine concurrency occurred for disjoint mediated writes!
    assert!(
        max_conc_ref.load(Ordering::SeqCst) >= 2,
        "expected disjoint mediated writes to execute concurrently (max_concurrent={})",
        max_conc_ref.load(Ordering::SeqCst)
    );

    // Independently check actual worktree filesystem outcomes!
    let wt = Path::new(detail.summary.worktree_path.as_deref().unwrap());
    assert_eq!(
        fs::read_to_string(wt.join("src/alpha.txt")).unwrap(),
        "alpha_v3\n"
    );
    assert_eq!(
        fs::read_to_string(wt.join("src/beta.txt")).unwrap(),
        "beta_v1\n"
    );
    let cfg_contents = fs::read_to_string(wt.join(".decapod/config.toml")).unwrap();
    assert!(!cfg_contents.contains("tampered"));

    // Every invocation must carry a distinct invocation_id and exact effect receipts; zero grants_readiness!
    assert_eq!(detail.tool_effect_receipts.len(), 6);
    let distinct_inv_ids: BTreeSet<&str> = detail
        .tool_effect_receipts
        .iter()
        .map(|r| r.identity.invocation_id.as_str())
        .collect();
    assert_eq!(distinct_inv_ids.len(), 6);
    assert!(
        detail
            .tool_effect_receipts
            .iter()
            .all(|r| !r.grants_readiness)
    );
    assert_ne!(detail.summary.state, HostRunState::Ready);
    assert!(!detail.summary.publication_ready);

    // Check denied protected write kept attempted=false & actual_effect=None.
    let denied_rec = detail
        .tool_effect_receipts
        .iter()
        .find(|r| r.identity.tool_call_id == "tc_deny_decapod")
        .expect("denied receipt present");
    assert_eq!(denied_rec.observed_outcome, ToolOutcomeStatus::Denied);
    assert!(!denied_rec.attempted);
    assert_eq!(denied_rec.actual_effect, ToolActualEffectState::None);

    // Check each applied write has independent Decapod effect receipt/witness digests!
    for tc_id in ["tc_w_alpha", "tc_w_beta", "tc_ov_1", "tc_ov_2"] {
        let rec = detail
            .tool_effect_receipts
            .iter()
            .find(|r| r.identity.tool_call_id == tc_id)
            .unwrap();
        assert_eq!(rec.observed_outcome, ToolOutcomeStatus::Applied);
        assert!(rec.attempted);
        assert!(matches!(
            rec.actual_effect,
            ToolActualEffectState::Applied {
                effect_receipt_id: Some(_),
                witness_digest: Some(_),
                ..
            }
        ));
    }

    // Reconstruct state purely from persisted JSONL events and verify exact parity with live receipts!
    let reconstructed = runtime
        .reconstruct_tool_state(repo.path(), &detail.summary.run_id, &[])
        .unwrap();
    assert!(!reconstructed.grants_readiness);
    assert_eq!(
        reconstructed.receipts.len(),
        detail.tool_effect_receipts.len()
    );
    for live_receipt in &detail.tool_effect_receipts {
        let replayed = reconstructed
            .receipts
            .get(&live_receipt.identity.invocation_id)
            .expect("reconstructed receipt matches invocation_id");
        assert_eq!(replayed, live_receipt);
    }
}

#[test]
fn fault_injection_attribution_reconciliation_canary_redaction_and_replay_equivalence_48() {
    // Dynamically constructed synthetic credential canaries (never literal real tokens).
    let canary_secret = ["syn", "canary", "tok", "99887766"].join("_");
    let bearer_canary = format!(
        "Bearer {}",
        ["syn", "bearer", "canary", "48xyz987"].join("")
    );

    let make_identity = |attempt: u32,
                         turn_index: u32,
                         tc_id: &str,
                         inv_id: &str,
                         tool: &str,
                         scope: ToolWorkScope,
                         lease: u64,
                         sess: &str| ToolActionIdentity {
        run_id: "run_48_faults".to_string(),
        attempt,
        turn_index,
        tool_call_id: tc_id.to_string(),
        invocation_id: inv_id.to_string(),
        tool_name: tool.to_string(),
        work_scope: scope,
        bound_lease_generation: Some(lease),
        session_id: Some(sess.to_string()),
        argument_digest: format!("sha256:arg_{inv_id}"),
    };

    // Build one deterministic schedule covering ALL 8 injected fault classes:
    // 1. Reorder (inv_b before inv_a)
    // 2. Duplicate (exact idempotent + conflicting rejected)
    // 3. Loss (inv_lost -> Unknown/Uncertain, blocks blind retry until reconciled)
    // 4. Cancellation before effect (inv_cpre -> CancelledPreEffect, NotAppliedVerified)
    // 5. Cancellation after effect (inv_cpost -> CancelledPostEffect, Applied preserved, rolled_back=false)
    // 6. Replacement (inv_old replaced by inv_new -> late reply to inv_old rejected as Stale)
    // 7. Late previous-turn reply (turn 1 reply arriving during turn 2 -> Stale)
    // 8. Stale lease (lease 1 reply/dispatch under active lease 2 -> Stale)
    let id_a = make_identity(
        1,
        1,
        "tc_a",
        "inv_a",
        "write_file",
        ToolWorkScope::WritePath {
            path: "src/a.rs".to_string(),
        },
        1,
        "sess_1",
    );
    let id_b = make_identity(
        1,
        1,
        "tc_b",
        "inv_b",
        "write_file",
        ToolWorkScope::WritePath {
            path: "src/b.rs".to_string(),
        },
        1,
        "sess_1",
    );
    let id_lost = make_identity(
        1,
        1,
        "tc_lost",
        "inv_lost",
        "write_file",
        ToolWorkScope::WritePath {
            path: "src/lost.rs".to_string(),
        },
        1,
        "sess_1",
    );
    let id_cpre = make_identity(
        1,
        1,
        "tc_cpre",
        "inv_cpre",
        "write_file",
        ToolWorkScope::WritePath {
            path: "src/cpre.rs".to_string(),
        },
        1,
        "sess_1",
    );
    let id_cpost = make_identity(
        1,
        1,
        "tc_cpost",
        "inv_cpost",
        "write_file",
        ToolWorkScope::WritePath {
            path: "src/cpost.rs".to_string(),
        },
        1,
        "sess_1",
    );
    let id_old = make_identity(
        1,
        1,
        "tc_rep",
        "inv_old",
        "write_file",
        ToolWorkScope::WritePath {
            path: "src/rep.rs".to_string(),
        },
        1,
        "sess_1",
    );
    let id_new = make_identity(
        1,
        1,
        "tc_rep",
        "inv_new",
        "write_file",
        ToolWorkScope::WritePath {
            path: "src/rep.rs".to_string(),
        },
        1,
        "sess_1",
    );
    let id_stale_lease = make_identity(
        2,
        2,
        "tc_stale",
        "inv_stale_lease",
        "write_file",
        ToolWorkScope::WritePath {
            path: "src/stale.rs".to_string(),
        },
        1, // stale lease 1 while active lease is 2
        "sess_1",
    );

    #[allow(clippy::large_enum_variant)]
    enum ScheduleStep {
        AdvanceTurn(u32),
        AdvanceCustody {
            attempt: u32,
            lease: u64,
            session: &'static str,
        },
        Delivery(ToolDeliveryEvent),
    }

    let eff_a = ToolActualEffectState::Applied {
        effect_receipt_id: Some("rcpt_a".to_string()),
        effect_sha256: Some("sha256:eff_a".to_string()),
        witness_digest: Some("sha256:wit_a".to_string()),
    };
    let eff_b = ToolActualEffectState::Applied {
        effect_receipt_id: Some("rcpt_b".to_string()),
        effect_sha256: Some("sha256:eff_b".to_string()),
        witness_digest: Some("sha256:wit_b".to_string()),
    };
    let eff_cpost = ToolActualEffectState::Applied {
        effect_receipt_id: Some("rcpt_cpost".to_string()),
        effect_sha256: Some("sha256:eff_cpost".to_string()),
        witness_digest: Some("sha256:wit_cpost".to_string()),
    };

    let schedule = vec![
        ScheduleStep::AdvanceTurn(1),
        ScheduleStep::AdvanceCustody {
            attempt: 1,
            lease: 1,
            session: "sess_1",
        },
        // Dispatch all turn-1 invocations.
        ScheduleStep::Delivery(ToolDeliveryEvent::Dispatched {
            identity: id_a.clone(),
            permission: ToolPermissionState::Admitted {
                admission_digest: "adm_a".to_string(),
            },
            attempted: true,
            supersedes_invocation_id: None,
            diagnostic: None,
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::Dispatched {
            identity: id_b.clone(),
            permission: ToolPermissionState::Admitted {
                admission_digest: "adm_b".to_string(),
            },
            attempted: true,
            supersedes_invocation_id: None,
            diagnostic: None,
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::Dispatched {
            identity: id_lost.clone(),
            permission: ToolPermissionState::Admitted {
                admission_digest: "adm_lost".to_string(),
            },
            attempted: true,
            supersedes_invocation_id: None,
            diagnostic: None,
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::Dispatched {
            identity: id_cpre.clone(),
            permission: ToolPermissionState::Admitted {
                admission_digest: "adm_cpre".to_string(),
            },
            attempted: true,
            supersedes_invocation_id: None,
            diagnostic: None,
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::Dispatched {
            identity: id_cpost.clone(),
            permission: ToolPermissionState::Admitted {
                admission_digest: "adm_cpost".to_string(),
            },
            attempted: true,
            supersedes_invocation_id: None,
            diagnostic: None,
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::Dispatched {
            identity: id_old.clone(),
            permission: ToolPermissionState::Admitted {
                admission_digest: "adm_old".to_string(),
            },
            attempted: true,
            supersedes_invocation_id: None,
            diagnostic: None,
        }),
        // 1. REORDER: inv_b arrives BEFORE inv_a!
        ScheduleStep::Delivery(ToolDeliveryEvent::ResultObserved {
            run_id: "run_48_faults".to_string(),
            attempt: 1,
            turn_index: 1,
            tool_call_id: "tc_b".to_string(),
            invocation_id: "inv_b".to_string(),
            observed_lease_generation: Some(1),
            outcome: ToolOutcomeStatus::Applied,
            actual_effect: eff_b.clone(),
            cached_replay: false,
            diagnostic: Some(format!("diag leaking {canary_secret} and {bearer_canary}")),
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::ResultObserved {
            run_id: "run_48_faults".to_string(),
            attempt: 1,
            turn_index: 1,
            tool_call_id: "tc_a".to_string(),
            invocation_id: "inv_a".to_string(),
            observed_lease_generation: Some(1),
            outcome: ToolOutcomeStatus::Applied,
            actual_effect: eff_a.clone(),
            cached_replay: false,
            diagnostic: None,
        }),
        // 2. DUPLICATE: exact duplicate is idempotent; conflicting duplicate is rejected as Stale!
        ScheduleStep::Delivery(ToolDeliveryEvent::ResultObserved {
            run_id: "run_48_faults".to_string(),
            attempt: 1,
            turn_index: 1,
            tool_call_id: "tc_a".to_string(),
            invocation_id: "inv_a".to_string(),
            observed_lease_generation: Some(1),
            outcome: ToolOutcomeStatus::Applied,
            actual_effect: eff_a.clone(),
            cached_replay: false,
            diagnostic: None,
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::ResultObserved {
            run_id: "run_48_faults".to_string(),
            attempt: 1,
            turn_index: 1,
            tool_call_id: "tc_a".to_string(),
            invocation_id: "inv_a".to_string(),
            observed_lease_generation: Some(1),
            outcome: ToolOutcomeStatus::Denied,
            actual_effect: ToolActualEffectState::None,
            cached_replay: false,
            diagnostic: Some("conflicting duplicate".to_string()),
        }),
        // 3. LOSS: inv_lost loses ack in flight (diagnostic includes synthetic canary to verify redaction).
        ScheduleStep::Delivery(ToolDeliveryEvent::ResultLost {
            invocation_id: "inv_lost".to_string(),
            reason: format!("transport dropped ack carrying {canary_secret}"),
        }),
        // 4. CANCELLATION BEFORE EFFECT & 5. CANCELLATION AFTER EFFECT.
        ScheduleStep::Delivery(ToolDeliveryEvent::Cancelled {
            invocation_id: "inv_cpre".to_string(),
            after_effect: false,
            committed_effect: None,
            reason: "cancelled before write".to_string(),
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::Cancelled {
            invocation_id: "inv_cpost".to_string(),
            after_effect: true,
            committed_effect: Some(eff_cpost.clone()),
            reason: "cancelled after mediated write committed".to_string(),
        }),
        // 6. REPLACEMENT: inv_old replaced by inv_new; late reply to inv_old MUST be Stale!
        ScheduleStep::Delivery(ToolDeliveryEvent::Dispatched {
            identity: id_new.clone(),
            permission: ToolPermissionState::Admitted {
                admission_digest: "adm_new".to_string(),
            },
            attempted: true,
            supersedes_invocation_id: Some("inv_old".to_string()),
            diagnostic: None,
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::Replaced {
            old_invocation_id: "inv_old".to_string(),
            new_invocation_id: "inv_new".to_string(),
            reason: "reconciled replacement".to_string(),
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::ResultObserved {
            run_id: "run_48_faults".to_string(),
            attempt: 1,
            turn_index: 1,
            tool_call_id: "tc_rep".to_string(),
            invocation_id: "inv_old".to_string(),
            observed_lease_generation: Some(1),
            outcome: ToolOutcomeStatus::Applied,
            actual_effect: ToolActualEffectState::Applied {
                effect_receipt_id: Some("rcpt_old_late".to_string()),
                effect_sha256: None,
                witness_digest: None,
            },
            cached_replay: false,
            diagnostic: None,
        }),
        // 7. LATE PREVIOUS-TURN REPLY & 8. STALE LEASE!
        ScheduleStep::AdvanceTurn(2),
        ScheduleStep::Delivery(ToolDeliveryEvent::ResultObserved {
            run_id: "run_48_faults".to_string(),
            attempt: 1,
            turn_index: 1,
            tool_call_id: "tc_lost".to_string(),
            invocation_id: "inv_lost".to_string(),
            observed_lease_generation: Some(1),
            outcome: ToolOutcomeStatus::Applied,
            actual_effect: ToolActualEffectState::Applied {
                effect_receipt_id: Some("rcpt_late_turn".to_string()),
                effect_sha256: None,
                witness_digest: None,
            },
            cached_replay: false,
            diagnostic: None,
        }),
        ScheduleStep::AdvanceCustody {
            attempt: 2,
            lease: 2,
            session: "sess_2",
        },
        ScheduleStep::Delivery(ToolDeliveryEvent::Dispatched {
            identity: id_stale_lease,
            permission: ToolPermissionState::Admitted {
                admission_digest: "adm_stale".to_string(),
            },
            attempted: true,
            supersedes_invocation_id: None,
            diagnostic: None,
        }),
        ScheduleStep::Delivery(ToolDeliveryEvent::ResultObserved {
            run_id: "run_48_faults".to_string(),
            attempt: 2,
            turn_index: 2,
            tool_call_id: "tc_lost".to_string(),
            invocation_id: "inv_lost".to_string(),
            observed_lease_generation: Some(1), // stale lease!
            outcome: ToolOutcomeStatus::Applied,
            actual_effect: ToolActualEffectState::Applied {
                effect_receipt_id: Some("rcpt_stale_lease".to_string()),
                effect_sha256: None,
                witness_digest: None,
            },
            cached_replay: false,
            diagnostic: None,
        }),
    ];

    // Execute live ledger AND emit exact deterministic HostEvent schedule simultaneously.
    let mut live_ledger =
        ToolExecutionLedger::new("run_48_faults", 1, 0, None, Some("sess_1".to_string()));
    let mut host_events: Vec<HostEvent> = Vec::new();
    let mut seq = 1u64;
    let secrets = [canary_secret.as_str()];

    for step in &schedule {
        match step {
            ScheduleStep::AdvanceTurn(t) => {
                live_ledger.advance_turn(*t);
                host_events.push(HostEvent::new(
                    seq,
                    event_types::PROGRESS_OBSERVED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    "intent_48",
                    "run_48_faults",
                    "corr_48",
                    Some("sess_1".to_string()),
                    "pincher-48",
                    Some("code_48".to_string()),
                    Some("wu_code_48".to_string()),
                    "native-library",
                    serde_json::json!({ "active_turn_index": *t }),
                ));
                seq += 1;
            }
            ScheduleStep::AdvanceCustody {
                attempt,
                lease,
                session,
            } => {
                live_ledger.advance_session_custody(
                    *attempt,
                    Some(*lease),
                    Some((*session).to_string()),
                );
                host_events.push(HostEvent::new(
                    seq,
                    event_types::CONTEXT_RENEWED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "intent_48",
                    "run_48_faults",
                    "corr_48",
                    Some((*session).to_string()),
                    *session,
                    Some("code_48".to_string()),
                    Some("wu_code_48".to_string()),
                    "native-library",
                    serde_json::json!({
                        "active_attempt": *attempt,
                        "active_lease_generation": *lease,
                        "active_session_id": *session,
                    }),
                ));
                seq += 1;
            }
            ScheduleStep::Delivery(delivery) => {
                live_ledger.apply_event(delivery, &secrets);
                let ev_type = match delivery {
                    ToolDeliveryEvent::Dispatched { .. } => event_types::TOOL_STARTED,
                    _ => event_types::TOOL_FINISHED,
                };
                host_events.push(HostEvent::new(
                    seq,
                    ev_type,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    "intent_48",
                    "run_48_faults",
                    "corr_48",
                    None,
                    "pincher-48",
                    Some("code_48".to_string()),
                    Some("wu_code_48".to_string()),
                    "native-library",
                    serde_json::json!({ "tool_delivery_event": delivery }),
                ));
                seq += 1;
            }
        }
    }

    // Verify reconciliation BEFORE retry on lost invocation (`inv_lost`): NEVER blindly reissue!
    assert!(matches!(
        live_ledger.evaluate_retry_before_reissue("inv_lost", None, Some(2)),
        ToolRetryDecision::BlockReconciliationRequired { ref code, .. }
            if code == "RECONCILIATION_REQUIRED_BEFORE_RETRY"
    ));
    assert!(matches!(
        live_ledger.evaluate_retry_before_reissue(
            "inv_lost",
            Some(&ReconciliationStatus::StillUncertain {
                reason: "readback pending".to_string(),
            }),
            Some(2)
        ),
        ToolRetryDecision::BlockReconciliationRequired { .. }
    ));
    assert!(matches!(
        live_ledger.evaluate_retry_before_reissue(
            "inv_lost",
            Some(&ReconciliationStatus::VerifiedNotApplied),
            Some(1) // stale lease!
        ),
        ToolRetryDecision::RejectStaleLease { ref code, .. } if code == "STALE_LEASE_GENERATION"
    ));
    assert!(matches!(
        live_ledger.evaluate_retry_before_reissue(
            "inv_lost",
            Some(&ReconciliationStatus::VerifiedApplied {
                proposal: None,
                validation: None,
                proof: None,
            }),
            Some(2)
        ),
        ToolRetryDecision::ReuseVerifiedEffect {
            cached_replay: true,
            fresh_proof: false,
            ..
        }
    ));
    assert!(matches!(
        live_ledger.evaluate_retry_before_reissue(
            "inv_lost",
            Some(&ReconciliationStatus::VerifiedNotApplied),
            Some(2)
        ),
        ToolRetryDecision::AllowFreshAttempt {
            next_attempt: 2,
            ..
        }
    ));

    // Compare LIVE snapshot vs RECONSTRUCTED snapshot from HostEvents ONLY (zero prior session credentials/transcript).
    let live_snapshot = live_ledger.snapshot();
    let reconstructed_snapshot = reconstruct_tool_ledger_from_events(&host_events, &secrets);
    assert_eq!(live_snapshot, reconstructed_snapshot);
    assert!(!live_snapshot.grants_readiness);

    // Check every fault outcome cleanly:
    assert_eq!(
        live_snapshot.receipts["inv_a"].observed_outcome,
        ToolOutcomeStatus::Applied
    );
    assert_eq!(
        live_snapshot.receipts["inv_b"].observed_outcome,
        ToolOutcomeStatus::Applied
    );
    assert_eq!(live_snapshot.duplicate_deliveries_ignored, 1);
    assert_eq!(
        live_snapshot.receipts["inv_cpre"].observed_outcome,
        ToolOutcomeStatus::CancelledPreEffect
    );
    assert_eq!(
        live_snapshot.receipts["inv_cpre"].actual_effect,
        ToolActualEffectState::NotAppliedVerified
    );
    assert_eq!(
        live_snapshot.receipts["inv_cpost"].observed_outcome,
        ToolOutcomeStatus::CancelledPostEffect
    );
    assert_eq!(live_snapshot.receipts["inv_cpost"].actual_effect, eff_cpost);
    assert!(!live_snapshot.receipts["inv_cpost"].rolled_back);
    assert_eq!(
        live_snapshot.receipts["inv_old"]
            .replaced_by_invocation_id
            .as_deref(),
        Some("inv_new")
    );
    assert_eq!(
        live_snapshot.receipts["inv_stale_lease"].observed_outcome,
        ToolOutcomeStatus::Stale
    );
    assert!(!live_snapshot.receipts["inv_stale_lease"].attempted);
    let rejection_codes: Vec<&str> = live_snapshot
        .rejected_deliveries
        .iter()
        .map(|r| r.code.as_str())
        .collect();
    assert!(rejection_codes.contains(&"TOOL_RESULT_CONFLICT"));
    assert!(rejection_codes.contains(&"INVOCATION_REPLACED"));
    assert!(rejection_codes.contains(&"LATE_PREVIOUS_TURN_REPLY"));
    assert!(rejection_codes.contains(&"STALE_LEASE_GENERATION"));

    // Verify ZERO synthetic credential canary bytes leaked into live or reconstructed diagnostics!
    let live_json = serde_json::to_string(&live_snapshot).unwrap();
    let recon_json = serde_json::to_string(&reconstructed_snapshot).unwrap();
    assert!(!live_json.contains(&canary_secret));
    assert!(!recon_json.contains(&canary_secret));
    assert!(!live_json.contains("synbearercanary48xyz987"));
    assert!(!recon_json.contains("synbearercanary48xyz987"));
    assert!(live_json.contains("[REDACTED]"));

    // Verify reorder invariance: delivering [inv_a, inv_b] produces identical receipts as [inv_b, inv_a].
    let mut ordered_ledger =
        ToolExecutionLedger::new("run_order", 1, 1, Some(1), Some("sess_1".to_string()));
    let mut reversed_ledger = ordered_ledger.clone();
    for ledger in [&mut ordered_ledger, &mut reversed_ledger] {
        for (id, adm) in [(&id_a, "adm_a"), (&id_b, "adm_b")] {
            let mut id_run = id.clone();
            id_run.run_id = "run_order".to_string();
            ledger.apply_event(
                &ToolDeliveryEvent::Dispatched {
                    identity: id_run,
                    permission: ToolPermissionState::Admitted {
                        admission_digest: adm.to_string(),
                    },
                    attempted: true,
                    supersedes_invocation_id: None,
                    diagnostic: None,
                },
                &[],
            );
        }
    }
    let res_a = ToolDeliveryEvent::ResultObserved {
        run_id: "run_order".to_string(),
        attempt: 1,
        turn_index: 1,
        tool_call_id: "tc_a".to_string(),
        invocation_id: "inv_a".to_string(),
        observed_lease_generation: Some(1),
        outcome: ToolOutcomeStatus::Applied,
        actual_effect: eff_a,
        cached_replay: false,
        diagnostic: None,
    };
    let res_b = ToolDeliveryEvent::ResultObserved {
        run_id: "run_order".to_string(),
        attempt: 1,
        turn_index: 1,
        tool_call_id: "tc_b".to_string(),
        invocation_id: "inv_b".to_string(),
        observed_lease_generation: Some(1),
        outcome: ToolOutcomeStatus::Applied,
        actual_effect: eff_b,
        cached_replay: false,
        diagnostic: None,
    };
    ordered_ledger.apply_event(&res_a, &[]);
    ordered_ledger.apply_event(&res_b, &[]);
    reversed_ledger.apply_event(&res_b, &[]);
    reversed_ledger.apply_event(&res_a, &[]);
    assert_eq!(ordered_ledger.snapshot(), reversed_ledger.snapshot());
}

#[tokio::test]
async fn deferred_tool_discovery_post_revocation_partial_timeout_and_no_cached_proof_48() {
    // 1. Tight bounded context: required governance tools MUST remain discoverable while optional tools defer!
    let tight_policy = ToolDiscoveryPolicy {
        max_exposed_tools: 3,
        max_total_description_bytes: 210,
        request_mode: RequestMode::GovernedChange,
        revoked_tools: Vec::new(),
        revoked_scopes: Vec::new(),
        requested_deferred_tools: Vec::new(),
    };
    let discovery = discover_tools_for_context(&tight_policy);
    assert!(discovery.required_governance_present);
    for req_tool in REQUIRED_GOVERNANCE_TOOLS {
        assert!(
            discovery
                .exposed
                .iter()
                .any(|d| d.definition.name == *req_tool && d.required_governance),
            "required governance tool `{req_tool}` must remain discoverable under tight context"
        );
    }
    assert!(
        !discovery.deferred_available.is_empty(),
        "optional tools should defer cleanly under tight budget"
    );
    assert!(
        discovery
            .exposed
            .iter()
            .all(|d| !d.grants_execution_authority),
        "tool description/discovery must never assert live execution authority"
    );

    // 2. Description is NEVER a live grant: deserializing grants_execution_authority=true MUST fail closed!
    let spoofed_desc = serde_json::json!({
        "definition": {
            "name": "write_file",
            "description": "write file",
            "parameters": {}
        },
        "category": "workspace_write",
        "deferred": false,
        "required_governance": false,
        "grants_execution_authority": true
    });
    assert!(
        serde_json::from_value::<DiscoveredToolDescriptor>(spoofed_desc).is_err(),
        "grants_execution_authority=true must fail closed at deserialization"
    );

    // Revocation after discovery denies invocation even when tool was previously discovered!
    let mut revoked_policy = ToolDiscoveryPolicy::default();
    let full_discovery = discover_tools_for_context(&revoked_policy);
    assert!(
        full_discovery
            .exposed
            .iter()
            .any(|d| d.definition.name == "write_file")
    );
    revoked_policy.revoked_tools.push("write_file".to_string());
    assert!(matches!(
        verify_live_tool_grant(
            "write_file",
            Some("src/a.txt"),
            &full_discovery.exposed,
            &revoked_policy,
            true
        ),
        LiveToolGrantStatus::RevokedAfterDiscovery { ref code, .. }
            if code == "TOOL_GRANT_REVOKED_AFTER_DISCOVERY"
    ));

    // 3. End-to-end runtime revocation after discovery + timed-out partial effect + blind retry block + no cached validation proof!
    let repo = init_disposable_repo("pincher-48-discovery");
    let cache = TempDir::new().unwrap();
    let store = RunEventStore::new(cache.path());
    let kernel = Arc::new(ObservingKernel::new("pincher-48-discovery", 0));
    let val_calls = Arc::clone(&kernel.validation_calls);

    let timeout_cmd = ModelToolCall {
        id: "tc_timeout_1".to_string(),
        name: "run_command".to_string(),
        arguments_json: serde_json::json!({
            "command": "sh",
            // Pure POSIX shell builtins only (`printf`, `while`, `:`) so this test works
            // under minimal restricted CI/validation PATHs without external `sleep`.
            "args": ["-c", "printf 'partial_effect\\n' > partial_marker.txt; while :; do :; done"],
            "reason": "exercise partial timeout effect"
        })
        .to_string(),
    };
    let blind_retry_cmd = ModelToolCall {
        id: "tc_timeout_retry".to_string(),
        name: "run_command".to_string(),
        arguments_json: timeout_cmd.arguments_json.clone(),
    };
    let validate_tc = ModelToolCall {
        id: "tc_val_same_id".to_string(),
        name: "validate_and_commit".to_string(),
        arguments_json: serde_json::json!({
            "commit_message": "test validation",
            "summary": "run validation"
        })
        .to_string(),
    };
    let cached_write_tc = ModelToolCall {
        id: "tc_cached_write".to_string(),
        name: "write_file".to_string(),
        arguments_json: serde_json::json!({
            "path": "src/cached_write.txt",
            "content": "cached-once\n"
        })
        .to_string(),
    };

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: writes marker file & times out in 1s -> Partial/Uncertain, NO rollback!
        ScriptedTurn::Response {
            deltas: vec!["Running bounded command".to_string()],
            tool_calls: vec![timeout_cmd],
        },
        // Turn 2: attempts blind retry of exact same timed-out command -> MUST be blocked before execution!
        ScriptedTurn::Response {
            deltas: vec!["Attempting blind retry".to_string()],
            tool_calls: vec![blind_retry_cmd],
        },
        // Turn 3: write_file once + identical replay in Turn 4 -> cached_replay=true, fresh_proof=false!
        ScriptedTurn::Response {
            deltas: vec!["Writing once".to_string()],
            tool_calls: vec![cached_write_tc.clone()],
        },
        ScriptedTurn::Response {
            deltas: vec!["Replaying identical write".to_string()],
            tool_calls: vec![cached_write_tc],
        },
        // Turn 5 & Turn 6: invokes validate_and_commit twice with IDENTICAL id/args -> MUST NEVER replay cached proof!
        // Note: Turn 6 triggers RUN_NO_PROGRESS cleanly and pauses the run right before resume.
        ScriptedTurn::Response {
            deltas: vec!["Validating once".to_string()],
            tool_calls: vec![validate_tc.clone()],
        },
        ScriptedTurn::Response {
            deltas: vec!["Validating again with identical call".to_string()],
            tool_calls: vec![validate_tc],
        },
        // Turn 7 (consumed on resume after revoke_tool_after_discovery("write_file")): write_file MUST be denied!
        ScriptedTurn::Response {
            deltas: vec!["Attempting revoked write_file".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "tc_write_revoked".to_string(),
                name: "write_file".to_string(),
                arguments_json: serde_json::json!({
                    "path": "src/should_not_exist.txt",
                    "content": "forbidden\n"
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Done after revocation denial".to_string()],
            tool_calls: vec![],
        },
    ]));

    let runtime = PincherRuntime::new(kernel, provider, store, "pincher-48-discovery")
        .with_command_timeout_secs(1);
    let mut opts = StartIntentOptions::new(
        repo.path(),
        "Verify discovery, timeout, and no cached proof",
    );
    opts.run_project_tests = false;
    let detail = runtime.run_intent(opts).await.unwrap();
    let run_id = detail.summary.run_id.clone();
    let wt = Path::new(detail.summary.worktree_path.as_deref().unwrap());

    // Partial/timeout output MUST NOT roll back the side effect on disk!
    assert_eq!(
        fs::read_to_string(wt.join("partial_marker.txt")).unwrap(),
        "partial_effect\n"
    );
    let timeout_receipt = detail
        .tool_effect_receipts
        .iter()
        .find(|r| r.identity.tool_call_id == "tc_timeout_1")
        .expect("timeout receipt recorded");
    assert_eq!(timeout_receipt.observed_outcome, ToolOutcomeStatus::Partial);
    assert!(matches!(
        timeout_receipt.actual_effect,
        ToolActualEffectState::Uncertain { .. }
    ));
    assert!(!timeout_receipt.rolled_back);
    assert!(timeout_receipt.reconciliation_required);
    assert!(!timeout_receipt.blind_retry_authorized);
    assert!(!timeout_receipt.grants_readiness);

    // Blind retry MUST be refused fail-closed with RECONCILIATION_REQUIRED_BEFORE_RETRY!
    let blind_retry_receipt = detail
        .tool_effect_receipts
        .iter()
        .find(|r| r.identity.tool_call_id == "tc_timeout_retry")
        .expect("blind retry denial recorded");
    assert!(!blind_retry_receipt.attempted);
    assert!(matches!(
        blind_retry_receipt.permission,
        ToolPermissionState::Denied { ref code } if code == "RECONCILIATION_REQUIRED_BEFORE_RETRY"
    ));

    // Cached idempotent replay of write_file MUST mark cached_replay=true, fresh_proof=false, grants_readiness=false!
    let cached_replay_rec = detail
        .tool_effect_receipts
        .iter()
        .find(|r| r.identity.tool_call_id == "tc_cached_write" && r.cached_replay)
        .expect("cached write_file replay receipt present");
    assert!(!cached_replay_rec.attempted);
    assert!(!cached_replay_rec.fresh_proof);
    assert!(!cached_replay_rec.grants_readiness);

    // Reconcile uncertain effect authoritatively as VerifiedApplied -> no duplicate reissue!
    let recon_decision = runtime
        .reconcile_uncertain_tool_effect(
            repo.path(),
            &run_id,
            &timeout_receipt.identity.invocation_id,
            ReconciliationStatus::VerifiedApplied {
                proposal: None,
                validation: None,
                proof: None,
            },
            Some(ToolActualEffectState::Applied {
                effect_receipt_id: Some("disk_marker_verified".to_string()),
                effect_sha256: None,
                witness_digest: None,
            }),
            "session-reconciler-2",
        )
        .unwrap();
    assert!(matches!(
        recon_decision,
        ToolRetryDecision::ReuseVerifiedEffect {
            cached_replay: true,
            fresh_proof: false,
            ..
        }
    ));

    // Validate_and_commit MUST have invoked real kernel validation TWICE (NEVER cached success!).
    assert!(
        val_calls.load(Ordering::SeqCst) >= 2,
        "validate_and_commit must NEVER replay cached success (calls={})",
        val_calls.load(Ordering::SeqCst)
    );
    let val_receipts: Vec<_> = detail
        .tool_effect_receipts
        .iter()
        .filter(|r| r.identity.tool_name == "validate_and_commit")
        .collect();
    assert_eq!(val_receipts.len(), 2);
    assert!(val_receipts.iter().all(|r| !r.cached_replay));

    // Now revoke `write_file` AFTER discovery and resume -> live invocation MUST be denied!
    runtime
        .revoke_tool_after_discovery(
            repo.path(),
            &run_id,
            "write_file",
            "policy revoked write_file after turn-1 discovery",
        )
        .unwrap();
    let resumed = runtime
        .resume_run(repo.path(), &run_id, None)
        .await
        .unwrap();
    assert!(!wt.join("src/should_not_exist.txt").exists());
    let revoked_rec = resumed
        .tool_effect_receipts
        .iter()
        .find(|r| r.identity.tool_call_id == "tc_write_revoked")
        .expect("revoked tool receipt present");
    assert_eq!(revoked_rec.observed_outcome, ToolOutcomeStatus::Denied);
    assert!(!revoked_rec.attempted);
    assert_eq!(revoked_rec.actual_effect, ToolActualEffectState::None);
    assert!(matches!(
        revoked_rec.permission,
        ToolPermissionState::RevokedAfterDiscovery { ref code }
            if code == "TOOL_GRANT_REVOKED_AFTER_DISCOVERY"
    ));
}

#[tokio::test]
async fn evidence_directed_continuation_working_state_invalidation_and_cross_session_resume_48() {
    let repo = init_disposable_repo("pincher-48-continuation");
    let root = repo.path();
    let scope = vec!["src/lib.rs".to_string()];

    // 1. Working state A observed while HEAD = H1.
    let state_a = compute_working_state_snapshot(root, &scope, 0).unwrap();
    let req_v1 = "sha256:req_cargo_test_v1";
    let check_a = CheckEvidenceRecord {
        assessment: IndependentAssessment {
            assessment_id: "chk_a".to_string(),
            subject_sha: Some(state_a.head_sha.clone()),
            criterion: Some("unit-tests".to_string()),
            kind: "independent_check".to_string(),
            result: "passed".to_string(),
            applicability: "current".to_string(),
            evidence_refs: vec!["check:a".to_string()],
            limitations: vec![
                "Working-tree check only; Decapod validate still required".to_string(),
            ],
            supersedes_assessment_id: None,
            grants_readiness: false,
        },
        observed_state: state_a.clone(),
        requirement_digest: req_v1.to_string(),
        coverage: ObservationCoverageStatus::Complete,
        invocation_id: "inv_chk_a".to_string(),
        attempt: 1,
        session_id: Some("session-alpha".to_string()),
        bound_lease_generation: Some(1),
        execution_identity: "local-cargo-1.96".to_string(),
        grants_readiness: false,
    };

    let verdict_a =
        evaluate_check_applicability(&check_a, &state_a, req_v1, &scope, Some(1), true, Some(1));
    assert_eq!(verdict_a.status, CheckApplicabilityStatus::Applicable);
    assert!(verdict_a.satisfies_current_obligation);
    assert!(!verdict_a.grants_readiness);

    // 2. Relevant UNSTAGED edit produces B while HEAD stays UNCHANGED -> invalidates A!
    fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 2 }\n").unwrap();
    let state_b_unstaged = compute_working_state_snapshot(root, &scope, 1).unwrap();
    assert_eq!(state_b_unstaged.head_sha, state_a.head_sha);
    let verdict_b_unstaged = evaluate_check_applicability(
        &check_a,
        &state_b_unstaged,
        req_v1,
        &scope,
        Some(1),
        true,
        Some(1),
    );
    assert_eq!(
        verdict_b_unstaged.status,
        CheckApplicabilityStatus::StaleWorkingStateChanged
    );
    assert!(!verdict_b_unstaged.satisfies_current_obligation);
    assert!(verdict_b_unstaged.historical_fact_preserved);

    // 3. Relevant STAGED edit while HEAD still unchanged -> also invalidated!
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["add", "src/lib.rs"])
            .status()
            .unwrap()
            .success()
    );
    let state_b_staged = compute_working_state_snapshot(root, &scope, 1).unwrap();
    assert_eq!(state_b_staged.head_sha, state_a.head_sha);
    let verdict_b_staged = evaluate_check_applicability(
        &check_a,
        &state_b_staged,
        req_v1,
        &scope,
        Some(1),
        true,
        Some(1),
    );
    assert_eq!(
        verdict_b_staged.status,
        CheckApplicabilityStatus::StaleWorkingStateChanged
    );

    // Fresh independently checked B establishes current applicability for B while A stays historical!
    let check_b = CheckEvidenceRecord {
        assessment: IndependentAssessment {
            assessment_id: "chk_b".to_string(),
            subject_sha: Some(state_b_staged.head_sha.clone()),
            criterion: Some("unit-tests".to_string()),
            kind: "independent_check".to_string(),
            result: "passed".to_string(),
            applicability: "current".to_string(),
            evidence_refs: vec!["check:b".to_string()],
            limitations: vec![],
            supersedes_assessment_id: Some("chk_a".to_string()),
            grants_readiness: false,
        },
        observed_state: state_b_staged.clone(),
        requirement_digest: req_v1.to_string(),
        coverage: ObservationCoverageStatus::Complete,
        invocation_id: "inv_chk_b".to_string(),
        attempt: 1,
        session_id: Some("session-alpha".to_string()),
        bound_lease_generation: Some(1),
        execution_identity: "local-cargo-1.96".to_string(),
        grants_readiness: false,
    };
    assert_eq!(
        evaluate_check_applicability(
            &check_b,
            &state_b_staged,
            req_v1,
            &scope,
            Some(1),
            true,
            Some(1)
        )
        .status,
        CheckApplicabilityStatus::Applicable
    );

    // 4. Unrelated out-of-scope edit (`docs/notes.md`) -> scoped check remains ApplicableScopedOnly (never grants whole-repo readiness!).
    fs::write(root.join("docs/notes.md"), "unrelated note\n").unwrap();
    let state_b_unrelated = compute_working_state_snapshot(root, &scope, 1).unwrap();
    let verdict_unrelated = evaluate_check_applicability(
        &check_b,
        &state_b_unrelated,
        req_v1,
        &scope,
        Some(1),
        true,
        Some(1),
    );
    assert_eq!(
        verdict_unrelated.status,
        CheckApplicabilityStatus::ApplicableScopedOnly
    );
    assert!(!verdict_unrelated.grants_readiness);

    // 5. Partial observation -> InsufficientCoverage; Changed requirement -> StaleRequirementChanged!
    let mut partial_check = check_b.clone();
    partial_check.coverage = ObservationCoverageStatus::Partial;
    assert_eq!(
        evaluate_check_applicability(
            &partial_check,
            &state_b_staged,
            req_v1,
            &scope,
            Some(1),
            true,
            Some(1)
        )
        .status,
        CheckApplicabilityStatus::InsufficientCoverage
    );
    assert_eq!(
        evaluate_check_applicability(
            &check_b,
            &state_b_staged,
            "sha256:req_cargo_test_v2_changed_oracle",
            &scope,
            Some(1),
            true,
            Some(1)
        )
        .status,
        CheckApplicabilityStatus::StaleRequirementChanged
    );

    // 6. Changed-and-restored state (A -> B -> A) with advanced generation -> StaleIntermediateMutation!
    fs::remove_file(root.join("docs/notes.md")).unwrap();
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["reset", "HEAD", "src/lib.rs"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    let state_a_restored = compute_working_state_snapshot(root, &scope, 2).unwrap();
    assert_eq!(
        state_a_restored.working_tree_digest,
        state_a.working_tree_digest
    );
    assert_eq!(
        evaluate_check_applicability(
            &check_a,
            &state_a_restored,
            req_v1,
            &scope,
            Some(1),
            true,
            Some(1)
        )
        .status,
        CheckApplicabilityStatus::StaleIntermediateMutation
    );

    // 7. Cross-session resume after lost ack (zero credential/transcript transfer!) + late/revoked/wrong-scope rejection.
    let mut sess1_ledger = ToolExecutionLedger::new(
        "run_cross_sess",
        1,
        1,
        Some(1),
        Some("session-alpha".to_string()),
    );
    let lost_id = ToolActionIdentity {
        run_id: "run_cross_sess".to_string(),
        attempt: 1,
        turn_index: 1,
        tool_call_id: "tc_edit_1".to_string(),
        invocation_id: "inv_edit_1".to_string(),
        tool_name: "write_file".to_string(),
        work_scope: ToolWorkScope::WritePath {
            path: "src/lib.rs".to_string(),
        },
        bound_lease_generation: Some(1),
        session_id: Some("session-alpha".to_string()),
        argument_digest: "sha256:edit_b".to_string(),
    };
    let dispatch_ev = ToolDeliveryEvent::Dispatched {
        identity: lost_id.clone(),
        permission: ToolPermissionState::Admitted {
            admission_digest: "adm_edit_1".to_string(),
        },
        attempted: true,
        supersedes_invocation_id: None,
        diagnostic: None,
    };
    let lost_ev = ToolDeliveryEvent::ResultLost {
        invocation_id: "inv_edit_1".to_string(),
        reason: "session-alpha disconnected before ack".to_string(),
    };
    sess1_ledger.apply_event(&dispatch_ev, &[]);
    sess1_ledger.apply_event(&lost_ev, &[]);

    // Emit zero-transcript HandoffEnvelopeV2 (#40) + HostEvents (ZERO session-alpha credentials or chat transcript!).
    let handoff = HandoffEnvelopeV2 {
        schema_version: HANDOFF_ENVELOPE_V2_SCHEMA_VERSION.to_string(),
        envelope_id: "env_cross_sess_48".to_string(),
        run_id: "run_cross_sess".to_string(),
        intent_id: "intent_cross_sess".to_string(),
        correlation_id: "corr_cross_sess".to_string(),
        converged_intent: "Reconcile lost ack on inv_edit_1 across independent session".to_string(),
        terminal_state: "interrupted".to_string(),
        repo_id: "DecapodLabs/pincher".to_string(),
        branch: Some("agent/session-alpha/code_cross_sess".to_string()),
        commit_sha: Some(state_a.head_sha.clone()),
        base_sha: Some(state_a.head_sha.clone()),
        task_id: Some("code_cross_sess".to_string()),
        work_unit_id: Some("wu_code_cross_sess".to_string()),
        lease_generation: Some(1),
        evidence_refs: vec!["ev:inv_edit_1".to_string()],
        unresolved_assumptions: vec!["lost ack on inv_edit_1; reconcile before retry".to_string()],
        open_obligations: vec!["reconcile inv_edit_1".to_string()],
        rejected_hypotheses: vec![],
        consumed_capsule_digests: vec![],
        raw_transcript_included: false,
        grants_readiness: false,
        envelope_digest: String::new(),
        created_at: Utc::now(),
    }
    .finalize()
    .unwrap();
    handoff.verify_replay().unwrap();
    assert!(!handoff.raw_transcript_included);

    let events = vec![
        HostEvent::new(
            1,
            event_types::TOOL_STARTED,
            HostSourceType::Pincher,
            HostFreshness::Fresh,
            "intent_cross_sess",
            "run_cross_sess",
            "corr_cross_sess",
            Some("session-alpha".to_string()),
            "session-alpha",
            Some("code_cross_sess".to_string()),
            Some("wu_code_cross_sess".to_string()),
            "native-library",
            serde_json::json!({ "active_turn_index": 1, "tool_delivery_event": dispatch_ev }),
        ),
        HostEvent::new(
            2,
            event_types::TOOL_FINISHED,
            HostSourceType::Pincher,
            HostFreshness::Stale,
            "intent_cross_sess",
            "run_cross_sess",
            "corr_cross_sess",
            Some("session-alpha".to_string()),
            "session-alpha",
            Some("code_cross_sess".to_string()),
            Some("wu_code_cross_sess".to_string()),
            "native-library",
            serde_json::json!({ "tool_delivery_event": lost_ev }),
        ),
    ];

    // Session 2 reconstructs from events ONLY, reconciles actual effect, and rejects late/revoked/wrong-scope evidence!
    let mut sess2_snapshot = reconstruct_tool_ledger_from_events(&events, &[]);
    assert_eq!(
        sess2_snapshot.unresolved_uncertain_invocations,
        vec!["inv_edit_1".to_string()]
    );
    let cont_before_reconcile = evaluate_evidence_continuation(&EvidenceContinuationInput {
        check_verdict: Some(&verdict_b_unstaged),
        progress_delta: ProgressDeltaKind::NoProgressUnchangedRetry,
        tool_receipts: &sess2_snapshot
            .receipts
            .values()
            .cloned()
            .collect::<Vec<_>>(),
        resource_meter: None,
        unchanged_retry_count: 0,
        max_unchanged_retries: 3,
        has_edits_this_turn: false,
        is_repeat_check_or_investigation: false,
    });
    assert_eq!(
        cont_before_reconcile.disposition,
        ContinuationDisposition::ReconcileUncertainEffect
    );
    assert!(!cont_before_reconcile.completion_granted);

    // Late previous-attempt evidence, revoked custody, and wrong scope MUST NOT grant current credit!
    assert_eq!(
        evaluate_check_applicability(
            &check_b,
            &state_b_staged,
            req_v1,
            &scope,
            Some(2),
            true,
            Some(2)
        )
        .status,
        CheckApplicabilityStatus::StaleCustodyOrScope
    );
    assert_eq!(
        evaluate_check_applicability(
            &check_b,
            &state_b_staged,
            req_v1,
            &scope,
            Some(1),
            false,
            Some(1)
        )
        .status,
        CheckApplicabilityStatus::StaleCustodyOrScope
    );
    assert_eq!(
        evaluate_check_applicability(
            &check_b,
            &state_b_staged,
            req_v1,
            &["src/other.rs".to_string()],
            Some(1),
            true,
            Some(1)
        )
        .status,
        CheckApplicabilityStatus::StaleCustodyOrScope
    );

    // Session 2 reconciles inv_edit_1 as VerifiedApplied under lease generation 2.
    sess1_ledger.advance_session_custody(2, Some(2), Some("session-beta".to_string()));
    sess1_ledger.apply_event(
        &ToolDeliveryEvent::Reconciled {
            invocation_id: "inv_edit_1".to_string(),
            status: ReconciliationStatus::VerifiedApplied {
                proposal: None,
                validation: None,
                proof: None,
            },
            observed_effect: Some(ToolActualEffectState::Applied {
                effect_receipt_id: Some("rcpt_edit_1".to_string()),
                effect_sha256: Some("sha256:disk_b".to_string()),
                witness_digest: Some("sha256:wit_b".to_string()),
            }),
            reconciled_by_session: "session-beta".to_string(),
            reconciled_lease_generation: Some(2),
        },
        &[],
    );
    sess2_snapshot = sess1_ledger.snapshot();
    assert!(sess2_snapshot.unresolved_uncertain_invocations.is_empty());
    assert_eq!(
        sess2_snapshot.receipts["inv_edit_1"].observed_outcome,
        ToolOutcomeStatus::Applied
    );

    // 8. Repeat checks & legitimate read-only investigation without edits MUST NOT be mistaken
    //    for completion or failure; NO progress claims from tool counts alone!
    let mut meter_acc = ResourceMeterAccumulator::new(
        "run_48_meter",
        CustodyBinding::complete(
            SessionRef::new("sess_48").unwrap(),
            TaskRef::new("code_48").unwrap(),
            WorkUnitRef::new("wu_48").unwrap(),
            RepositoryRef::new("DecapodLabs/pincher").unwrap(),
            WorkspaceRef::new("wt_48").unwrap(),
        ),
        "test-model",
        "scripted",
    )
    .with_git_anchor(
        Some(state_a.head_sha.clone()),
        Some("agent/test/48".to_string()),
        None,
    );
    for _ in 0..50 {
        meter_acc.record_tool_invocation();
    }
    let high_tool_count_meter = meter_acc.finalize_receipt(None);

    let delta_no_fact = qualify_progress_delta(Some("fp1"), "fp2", false, false, false, false);
    assert_eq!(delta_no_fact, ProgressDeltaKind::NoProgressUnchangedRetry);
    let inv_decision = evaluate_evidence_continuation(&EvidenceContinuationInput {
        check_verdict: None,
        progress_delta: delta_no_fact,
        tool_receipts: &[],
        resource_meter: Some(&high_tool_count_meter),
        unchanged_retry_count: 5,
        max_unchanged_retries: 3,
        has_edits_this_turn: false,
        is_repeat_check_or_investigation: true,
    });
    assert_eq!(
        inv_decision.disposition,
        ContinuationDisposition::ContinueInvestigation
    );
    assert!(!inv_decision.progress_claimed);
    assert!(!inv_decision.completion_granted);
    assert!(!inv_decision.failure_declared);
    assert!(!inv_decision.grants_readiness);
    assert_eq!(inv_decision.observed_tool_invocations, Some(50));

    // 9. Live PincherRuntime test: read-only investigation without edits is neither completion nor failure,
    //    AND a working-state edit invalidates prior "current" assessment even while HEAD is unchanged!
    let repo2 = init_disposable_repo("pincher-48-live-cont");
    let cache2 = TempDir::new().unwrap();
    let store2 = RunEventStore::new(cache2.path());
    let kernel2 = Arc::new(NativeDecapodAdapter::new("pincher-48-live-cont"));
    let provider2 = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: legitimate investigation without edits (list + read + search).
        ScriptedTurn::Response {
            deltas: vec!["Investigating repository".to_string()],
            tool_calls: vec![
                ModelToolCall {
                    id: "tc_inv_list".to_string(),
                    name: "list_files".to_string(),
                    arguments_json: serde_json::json!({}).to_string(),
                },
                ModelToolCall {
                    id: "tc_inv_read".to_string(),
                    name: "read_file".to_string(),
                    arguments_json: serde_json::json!({"path": "src/lib.rs"}).to_string(),
                },
            ],
        },
        ScriptedTurn::Response {
            deltas: vec!["Investigation finished without edits.".to_string()],
            tool_calls: vec![],
        },
        // Turn 3 (on resume): relevant working-state edit without committing (HEAD unchanged!).
        ScriptedTurn::Response {
            deltas: vec!["Editing src/lib.rs".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "tc_edit_live".to_string(),
                name: "write_file".to_string(),
                arguments_json: serde_json::json!({
                    "path": "src/lib.rs",
                    "content": "pub fn value() -> u32 { 42 }\n"
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Edited working tree without commit.".to_string()],
            tool_calls: vec![],
        },
    ]));
    let runtime2 = PincherRuntime::new(kernel2, provider2, store2, "pincher-48-live-cont");
    let mut opts2 = StartIntentOptions::new(repo2.path(), "Investigate then edit src/lib.rs");
    opts2.run_project_tests = false;
    let after_inv = runtime2.run_intent(opts2).await.unwrap();
    assert_ne!(after_inv.summary.state, HostRunState::Ready);
    assert_ne!(after_inv.summary.state, HostRunState::Failed);
    assert!(!after_inv.summary.publication_ready);

    // Record initial "current" assessment at HEAD before working-state edit.
    let head_before = after_inv.summary.head_sha.clone();
    let with_ass = runtime2
        .record_independent_assessment(
            repo2.path(),
            &after_inv.summary.run_id,
            IndependentAssessment {
                assessment_id: "ass_before_edit".to_string(),
                subject_sha: head_before.clone(),
                criterion: Some("initial-check".to_string()),
                kind: "independent_check".to_string(),
                result: "passed".to_string(),
                applicability: "current".to_string(),
                evidence_refs: vec!["check:initial".to_string()],
                limitations: vec![],
                supersedes_assessment_id: None,
                grants_readiness: false,
            },
        )
        .unwrap();
    assert_eq!(with_ass.assessments[0].applicability, "current");

    // Resume to apply working-state edit while HEAD remains unchanged -> assessment invalidated to "historical"!
    let after_edit = runtime2
        .resume_run(repo2.path(), &after_inv.summary.run_id, None)
        .await
        .unwrap();
    assert_eq!(after_edit.summary.head_sha, head_before);
    assert_eq!(after_edit.assessments.len(), 1);
    assert_eq!(after_edit.assessments[0].assessment_id, "ass_before_edit");
    assert_eq!(after_edit.assessments[0].applicability, "historical");
}

fn find_external_decapod_binary() -> Option<std::path::PathBuf> {
    if let Ok(explicit) = std::env::var("DECAPOD_BIN") {
        let p = std::path::PathBuf::from(explicit.trim());
        if p.exists() {
            return Some(p);
        }
    }
    if Command::new("decapod")
        .args(["capabilities", "--format", "json"])
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return Some(std::path::PathBuf::from("decapod"));
    }
    if let Ok(cargo_home) = std::env::var("CARGO_HOME") {
        let candidate = std::path::PathBuf::from(cargo_home)
            .join("bin")
            .join("decapod");
        if candidate.is_file()
            && Command::new(&candidate)
                .args(["capabilities", "--format", "json"])
                .output()
                .is_ok_and(|o| o.status.success())
        {
            return Some(candidate);
        }
    }
    if std::env::var("PINCHER_REQUIRE_EXTERNAL_DECAPOD").as_deref() == Ok("1") {
        panic!("PINCHER_REQUIRE_EXTERNAL_DECAPOD=1 but no external decapod binary was found");
    }
    None
}

#[tokio::test]
async fn real_process_transport_current_release_concurrent_and_replay_conformance_48() {
    let Some(decapod_bin) = find_external_decapod_binary() else {
        return;
    };
    let proc_adapter = ProcessDecapodAdapter::new("pincher-48-process").with_binary(&decapod_bin);
    let caps = proc_adapter
        .negotiate_capabilities()
        .expect("installed current decapod binary must satisfy ProcessDecapodAdapter capabilities");
    assert!(!caps.version.trim().is_empty());

    let repo = init_disposable_repo("pincher-48-process");
    let cache = TempDir::new().unwrap();
    let store = RunEventStore::new(cache.path());

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: real disjoint concurrent read + writes executed through external `decapod action write`!
        ScriptedTurn::Response {
            deltas: vec![
                "Executing disjoint concurrent batch over real process transport".to_string(),
            ],
            tool_calls: vec![
                ModelToolCall {
                    id: "tc_proc_w1".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "src/proc_one.txt",
                        "content": "process-one\n"
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "tc_proc_w2".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "src/proc_two.txt",
                        "content": "process-two\n"
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "tc_proc_r1".to_string(),
                    name: "read_file".to_string(),
                    arguments_json: serde_json::json!({ "path": "README.md" }).to_string(),
                },
            ],
        },
        ScriptedTurn::Response {
            deltas: vec!["Finished process transport disjoint batch.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let runtime = PincherRuntime::new(
        Arc::new(proc_adapter),
        provider,
        store,
        "pincher-48-process",
    );
    let mut opts = StartIntentOptions::new(
        repo.path(),
        "Qualify real process transport concurrent disjoint tool attribution",
    );
    opts.run_project_tests = false;
    opts.auto_init_local = false;

    let detail = runtime.run_intent(opts).await.unwrap();
    let wt = Path::new(detail.summary.worktree_path.as_deref().unwrap());

    // Independently check on-disk outcomes in disposable workspace!
    assert_eq!(
        fs::read_to_string(wt.join("src/proc_one.txt")).unwrap(),
        "process-one\n"
    );
    assert_eq!(
        fs::read_to_string(wt.join("src/proc_two.txt")).unwrap(),
        "process-two\n"
    );
    assert_eq!(detail.tool_effect_receipts.len(), 3);
    assert!(
        detail
            .tool_effect_receipts
            .iter()
            .all(|r| !r.grants_readiness)
    );

    // Reconstruct offline from persisted JSONL events and verify exact parity!
    let reconstructed = runtime
        .reconstruct_tool_state(repo.path(), &detail.summary.run_id, &[])
        .unwrap();
    assert_eq!(reconstructed.receipts.len(), 3);
    for live in &detail.tool_effect_receipts {
        let replayed = reconstructed
            .receipts
            .get(&live.identity.invocation_id)
            .expect("replayed receipt must match live invocation_id");
        assert_eq!(replayed, live);
    }
    assert_eq!(detail.summary.request_mode, RequestMode::GovernedChange);
}
