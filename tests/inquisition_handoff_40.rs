//! Horizon-1 Wave 1 (#40) test suite:
//! - Inquisition-hydrated context capsules (`grants_readiness == false`, truthful `Unavailable`/`Stale`)
//! - SDLC freshness verification (`fresh | stale | missing | mismatch`, TTL & revision anchor checks)
//! - Cross-repo preconditions (pass, fail, intra-request conflict, fail-closed abstention, authority-spoofing denial)
//! - Zero-transcript `decapod.handoff-envelope.v2` emission, replay verification, tamper & transcript-bloat rejection

use chrono::{Duration, Utc};
use pincher::adapter_envelopes::{
    hydrate_inquisition_context_capsule, translate_cross_repo_precondition_envelope,
    translate_inquisition_handoff_envelope, translate_inquisition_impact_envelope,
    translate_sdlc_observations_envelope,
};
use pincher::governed_run::{
    ApprovalStatus, BlockedReason, ContextEvidence, ContextEvidenceRef, ContractIdentity,
    CorrelationId, CrossRepoPrecondition, CrossRepoPreconditionOutcome, CustodyBinding,
    CustodyEvidence, CustodyReceiptRef, DecapodControlPlane, DecapodPortError,
    GovernedInferenceRequest, GovernedRunEngine, HandoffEmissionReceipt, IdempotencyKey,
    InMemoryEventSink, IntentId, InterlockDecision, ProofEvidence, ProofEvidenceRef, ProviderError,
    ProviderProposal, ProviderProposalRef, ProviderTurn, RepositoryRef, RunId, RunRequest,
    RunState, SessionRef, TaskRef, UnsupportedDecapodControlPlane, ValidationEvidence,
    ValidationEvidenceRef, WorkUnitRef, WorkspaceRef, evaluate_cross_repo_preconditions,
};
use pincher::host_contract::{
    HANDOFF_ENVELOPE_V2_SCHEMA_VERSION, HandoffEnvelopeV2, HandoffVerificationError, HostFreshness,
    HostRunState, INQUISITION_CAPSULE_SCHEMA_VERSION, InquisitionContextCapsule,
    InquisitionHandoffSummary, InquisitionImpactSummary, InquisitionSurfaceStatus,
    MAX_HANDOFF_ENVELOPE_BYTES, MAX_INQUISITION_OBSERVATIONS, MAX_INQUISITION_ORIENTATION_CHARS,
    RejectedHypothesisRecord, RunEventStore, STALE_ORIENTATION_TAG, SdlcFreshnessExpectation,
    SdlcFreshnessStatus, SdlcObservationEntry, SdlcRevisionAnchor, event_types,
    reconcile_context_renewal_with_sdlc, verify_sdlc_freshness,
};
use pincher::kernel_adapter::{
    ActionAdmissionOutcome, AuthorityReconciliation, BoundedContextBundle,
    CheckpointValidationOutcome, CloudDecisionEvidence, CloudVerificationOutcome,
    DecisionExecutionOutcome, GovernanceKernel, GovernanceTransport, MediatedWriteOutcome,
    NativeDecapodAdapter, PromptAdmission, ProposedAction, RecoveryOutcome, TaskHandle,
    WorktreeHandle,
};
use pincher::provider::{ModelToolCall, ScriptedProvider, ScriptedTurn};
use pincher::runtime::{PincherRuntime, StartIntentOptions};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn init_temp_git_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    let run = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .expect("git command");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run(&["init", "-b", "main"]);
    run(&["config", "user.name", "Pincher Test"]);
    run(&["config", "user.email", "test@pincher.local"]);
    fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
    fs::write(root.join("notes.txt"), "initial\n").unwrap();
    let bootstrap = NativeDecapodAdapter::new("bootstrap-init");
    bootstrap.ensure_local_repo_initialized(root, true).unwrap();
    fs::write(
        root.join(".decapod/config.toml"),
        r#"schema_version = "1.0.0"

[init]
specs = false
ci = false
diagram_style = "ascii"
entrypoints = ["AGENTS.md", "CLAUDE.md", "GEMINI.md", "CODEX.md"]

[repo]
product_name = "demo"
product_summary = "Demo repo for Wave 1 verification"
architecture_direction = "Minimal test repository"
product_type = "service_or_library"
done_criteria = "checks pass"
base_branch = "main"
container_workspaces = false
mode = "local"

[custody]
isolation = "worktree"

[security]
enforcement_profile = "host_mediated"
"#,
    )
    .unwrap();
    run(&["add", "-A"]);
    let _ = Command::new("git")
        .current_dir(root)
        .args(["reset", "-q", "HEAD", "--", ".decapod/data"])
        .output();
    run(&["commit", "-m", "initial commit"]);
    dir
}

fn git_head(root: &Path) -> String {
    let out = Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("git rev-parse");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn make_custody() -> CustodyBinding {
    CustodyBinding {
        repository: Some(RepositoryRef::new("repo-alpha").unwrap()),
        session: Some(SessionRef::new("sess-1").unwrap()),
        task: Some(TaskRef::new("task-40").unwrap()),
        work_unit: Some(WorkUnitRef::new("wu-40").unwrap()),
        workspace: Some(WorkspaceRef::new("/tmp/ws-40").unwrap()),
    }
}

fn make_custody_evidence() -> CustodyEvidence {
    CustodyEvidence {
        session: SessionRef::new("sess-1").unwrap(),
        task: TaskRef::new("task-40").unwrap(),
        work_unit: WorkUnitRef::new("wu-40").unwrap(),
        repository: RepositoryRef::new("repo-alpha").unwrap(),
        workspace: WorkspaceRef::new("/tmp/ws-40").unwrap(),
        receipt: CustodyReceiptRef::new("custody-rcpt-1").unwrap(),
        workspace_allowed: true,
    }
}

fn make_run_request(preconditions: Vec<CrossRepoPrecondition>) -> RunRequest {
    RunRequest {
        contract: ContractIdentity::v1(),
        run_id: RunId::new("run-40-1").unwrap(),
        intent_id: IntentId::new("intent-40-1").unwrap(),
        correlation_id: CorrelationId::new("corr-40-1").unwrap(),
        idempotency_key: IdempotencyKey::new("idem-40-1").unwrap(),
        custody: make_custody(),
        cross_repo_preconditions: preconditions,
        resource_budget_cap: None,
    }
}

fn make_rpc_ok(op: &str, result: serde_json::Value) -> String {
    serde_json::json!({
        "id": "01M9TESTENVELOPE0000000001",
        "success": true,
        "receipt": {
            "op": op,
            "timestamp": "1796922100Z",
            "inputs_hash": "1111111111111111111111111111111111111111111111111111111111111111",
            "outputs_hash": "2222222222222222222222222222222222222222222222222222222222222222",
            "touched_paths": [],
            "governing_anchors": []
        },
        "allowed_next_ops": [],
        "blocked_by": [],
        "result": result
    })
    .to_string()
}

fn make_rpc_unsupported(op: &str) -> String {
    serde_json::json!({
        "id": "01M9TESTENVELOPE0000000002",
        "success": false,
        "receipt": {
            "op": op,
            "timestamp": "1796922100Z",
            "inputs_hash": "1111111111111111111111111111111111111111111111111111111111111111",
            "outputs_hash": "3333333333333333333333333333333333333333333333333333333333333333",
            "touched_paths": [],
            "governing_anchors": []
        },
        "allowed_next_ops": [],
        "blocked_by": [],
        "error": {
            "code": "unknown_op",
            "message": format!("Unknown operation: {op}")
        }
    })
    .to_string()
}

type MockPreconditionFn = Box<
    dyn Fn(&CrossRepoPrecondition) -> Result<CrossRepoPreconditionOutcome, DecapodPortError>
        + Send
        + Sync,
>;

type TestKernelPreconditionFn = Arc<
    dyn Fn(&CrossRepoPrecondition) -> anyhow::Result<CrossRepoPreconditionOutcome> + Send + Sync,
>;

struct MockControlPlane {
    capsule: Option<InquisitionContextCapsule>,
    precondition_fn: MockPreconditionFn,
}

impl DecapodControlPlane for MockControlPlane {
    fn validate_custody(
        &self,
        _custody: &CustodyBinding,
    ) -> Result<CustodyEvidence, DecapodPortError> {
        Ok(make_custody_evidence())
    }

    fn resolve_context(
        &self,
        _custody: &CustodyEvidence,
        _intent: &IntentId,
    ) -> Result<ContextEvidence, DecapodPortError> {
        Ok(ContextEvidence {
            reference: ContextEvidenceRef::new("ctx-ref-1").unwrap(),
            resolved: true,
        })
    }

    fn evaluate_interlocks(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<InterlockDecision, DecapodPortError> {
        Ok(InterlockDecision::Allow { advisory: None })
    }

    fn approval_status(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<ApprovalStatus, DecapodPortError> {
        Ok(ApprovalStatus::NotRequired)
    }

    fn validate(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
        _proposal: &ProviderProposal,
    ) -> Result<ValidationEvidence, DecapodPortError> {
        Ok(ValidationEvidence {
            reference: ValidationEvidenceRef::new("val-ref-1").unwrap(),
            passed: true,
        })
    }

    fn obtain_proof(
        &self,
        _custody: &CustodyEvidence,
        _validation: &ValidationEvidence,
    ) -> Result<ProofEvidence, DecapodPortError> {
        Ok(ProofEvidence {
            reference: ProofEvidenceRef::new("proof-ref-1").unwrap(),
            backed: true,
        })
    }

    fn hydrate_inquisition_capsule(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<Option<InquisitionContextCapsule>, DecapodPortError> {
        Ok(self.capsule.clone())
    }

    fn verify_cross_repo_precondition(
        &self,
        _custody: &CustodyEvidence,
        precondition: &CrossRepoPrecondition,
    ) -> Result<CrossRepoPreconditionOutcome, DecapodPortError> {
        (self.precondition_fn)(precondition)
    }
}

struct CountingProvider {
    calls: Arc<AtomicUsize>,
}

impl ProviderTurn for CountingProvider {
    fn infer(&self, _request: GovernedInferenceRequest) -> Result<ProviderProposal, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ProviderProposal {
            reference: ProviderProposalRef::new("prop-1").unwrap(),
            output_digest: "sha256:prop1".to_string(),
        })
    }
}

/// Delegating kernel wrapper for end-to-end `PincherRuntime` tests that injects
/// controlled Inquisition capsules and cross-repo precondition outcomes without
/// weakening any real NativeDecapodAdapter governance checks.
struct TestInquisitionKernel {
    inner: NativeDecapodAdapter,
    capsule_override: Option<InquisitionContextCapsule>,
    precondition_override: Option<TestKernelPreconditionFn>,
}

impl GovernanceKernel for TestInquisitionKernel {
    fn transport(&self) -> GovernanceTransport {
        self.inner.transport()
    }
    fn kernel_version(&self) -> String {
        self.inner.kernel_version()
    }
    fn evaluate_prompt(&self, prompt: &str) -> anyhow::Result<PromptAdmission> {
        self.inner.evaluate_prompt(prompt)
    }
    fn ensure_local_repo_initialized(
        &self,
        repo_root: &Path,
        auto_init: bool,
    ) -> anyhow::Result<bool> {
        self.inner
            .ensure_local_repo_initialized(repo_root, auto_init)
    }
    fn initialize_repository_with_specs(&self, repo_root: &Path) -> anyhow::Result<()> {
        self.inner.initialize_repository_with_specs(repo_root)
    }
    fn resolve_accepted_base(&self, repo_root: &Path) -> anyhow::Result<(String, String)> {
        self.inner.resolve_accepted_base(repo_root)
    }
    fn create_and_claim_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
    ) -> anyhow::Result<TaskHandle> {
        self.inner
            .create_and_claim_task(repo_root, agent_id, title, intent)
    }
    fn ensure_isolated_worktree(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        topic: &str,
    ) -> anyhow::Result<WorktreeHandle> {
        self.inner
            .ensure_isolated_worktree(repo_root, agent_id, task_id, topic)
    }
    fn approve_workbranch_plan(&self, worktree_root: &Path) -> anyhow::Result<()> {
        self.inner.approve_workbranch_plan(worktree_root)
    }
    fn resolve_bounded_context(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> anyhow::Result<BoundedContextBundle> {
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
        reason: &str,
    ) -> anyhow::Result<MediatedWriteOutcome> {
        self.inner.execute_mediated_write(
            repo_root,
            worktree_root,
            agent_id,
            task_id,
            rel_path,
            content,
            reason,
        )
    }
    fn record_action_effect(
        &self,
        repo_root: &Path,
        task_id: &str,
        summary: &str,
    ) -> anyhow::Result<()> {
        self.inner.record_action_effect(repo_root, task_id, summary)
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
    ) -> anyhow::Result<CheckpointValidationOutcome> {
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
        last_validation: Option<&pincher::host_contract::ValidationRecord>,
        last_proof: Option<&pincher::host_contract::ProofRecord>,
    ) -> AuthorityReconciliation {
        self.inner.reconcile_run_authority(
            repo_root,
            worktree_root,
            task_id,
            last_validation,
            last_proof,
        )
    }
    fn recover_ordinary_blocker(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        blocker_code: &str,
    ) -> anyhow::Result<RecoveryOutcome> {
        self.inner.recover_ordinary_blocker(
            repo_root,
            worktree_root,
            agent_id,
            task_id,
            blocker_code,
        )
    }
    fn verify_cloud_decision(
        &self,
        decision: &pincher::host_contract::PendingDecision,
        evidence: Option<&CloudDecisionEvidence>,
    ) -> CloudVerificationOutcome {
        self.inner.verify_cloud_decision(decision, evidence)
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
    ) -> anyhow::Result<DecisionExecutionOutcome> {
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
    fn hydrate_inquisition_capsule(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
    ) -> anyhow::Result<InquisitionContextCapsule> {
        if let Some(ref cap) = self.capsule_override {
            return Ok(cap.clone());
        }
        GovernanceKernel::hydrate_inquisition_capsule(&self.inner, worktree_root, agent_id, task_id)
    }
    fn verify_cross_repo_precondition(
        &self,
        repo_root: &Path,
        precondition: &CrossRepoPrecondition,
    ) -> anyhow::Result<CrossRepoPreconditionOutcome> {
        if let Some(ref f) = self.precondition_override {
            return f(precondition);
        }
        GovernanceKernel::verify_cross_repo_precondition(&self.inner, repo_root, precondition)
    }
    fn emit_handoff_envelope(
        &self,
        repo_root: &Path,
        worktree_root: Option<&Path>,
        envelope: &HandoffEnvelopeV2,
    ) -> anyhow::Result<HandoffEmissionReceipt> {
        GovernanceKernel::emit_handoff_envelope(&self.inner, repo_root, worktree_root, envelope)
    }
}

// ---------------------------------------------------------------------------
// 1. Inquisition context capsule hydration, truthfulness & grants_readiness=false
// ---------------------------------------------------------------------------

#[test]
fn portable_handoff_rpc_preserves_rule_and_pending_check() {
    let custody = make_custody_evidence();
    let mut result = serde_json::json!({
        "schema_version": "decapod.inquisition.v1",
        "grants_current_readiness": false,
        "receipt": {
            "query_digest": "query-1",
            "snapshot_revision": "snapshot-1",
            "result_digest": "result-1"
        },
        "result": {
            "bundle": {
                "schema_version": "decapod.portable-context-bundle.v2",
                "grants_current_readiness": false,
                "transcript_included": false,
                "converged_intent": {
                    "original_intent": "Format the greeting",
                    "refined_intent": "Keep the greeting plain"
                },
                "open_obligations": [{
                    "obligation_id": "check-plain",
                    "status": "open",
                    "detail": "Verify exact greeting"
                }],
                "rejected_alternatives": [{ "option": "Add punctuation" }],
                "unresolved_assumptions": [{ "statement": "Locale is unknown" }],
                "risk_and_abstention_signals": ["No recorded output"]
            }
        }
    });
    let decode = |result| {
        translate_inquisition_handoff_envelope(
            &custody,
            "process-cli-rpc",
            "0.194.1",
            &make_rpc_ok("inquisition.handoff", result),
            &[],
        )
        .unwrap()
        .0
    };

    let summary = decode(result.clone());
    assert_eq!(summary.status, InquisitionSurfaceStatus::Hydrated);
    assert_eq!(
        summary.converged_intent.as_deref(),
        Some("Keep the greeting plain")
    );
    assert_eq!(
        summary.open_obligations,
        ["check-plain (open): Verify exact greeting"]
    );
    assert_eq!(summary.rejected_alternatives, ["Add punctuation"]);
    assert_eq!(
        summary.epistemic_unknowns,
        ["Locale is unknown", "No recorded output"]
    );
    assert_eq!(summary.snapshot_revision.as_deref(), Some("snapshot-1"));
    assert!(!summary.grants_readiness);

    for intent in [
        serde_json::json!({}),
        serde_json::json!({"refined_intent": " ", "original_intent": null}),
        serde_json::json!({"refined_intent": 12}),
    ] {
        let mut incomplete = result.clone();
        incomplete["result"]["bundle"]["converged_intent"] = intent;
        let missing = decode(incomplete);
        assert_eq!(missing.status, InquisitionSurfaceStatus::Unavailable);
        assert!(missing.unavailable_reason.is_some());
        assert!(missing.open_obligations.is_empty());
        assert!(!missing.grants_readiness);
    }
    let mut fallback = result.clone();
    fallback["result"]["bundle"]["converged_intent"]["refined_intent"] = serde_json::Value::Null;
    assert_eq!(
        decode(fallback).converged_intent.as_deref(),
        Some("Format the greeting")
    );
    let mut unbound = result.clone();
    unbound["result"]["bundle"]["risk_and_abstention_signals"] =
        serde_json::json!(["handoff_task_intent_unavailable"]);
    assert_eq!(
        decode(unbound).status,
        InquisitionSurfaceStatus::Unavailable
    );
    for legacy in [
        serde_json::json!({}),
        serde_json::json!({"converged_intent": " "}),
    ] {
        assert_eq!(decode(legacy).status, InquisitionSurfaceStatus::Unavailable);
    }

    result["result"]["bundle"]["schema_version"] = serde_json::json!("future-bundle");
    assert_eq!(decode(result).status, InquisitionSurfaceStatus::Unavailable);
    let (unsupported, _) = translate_inquisition_handoff_envelope(
        &custody,
        "native-library",
        "0.185.0",
        &make_rpc_unsupported("inquisition.handoff"),
        &[],
    )
    .unwrap();
    assert_eq!(unsupported.status, InquisitionSurfaceStatus::Unavailable);
}

#[test]
fn inquisition_capsule_truthfully_handles_unavailable_partial_and_grants_readiness_rejection() {
    let now = Utc::now();
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let anchor = SdlcRevisionAnchor::new("repo-alpha", sha, "sha1");
    let custody = make_custody_evidence();

    // 1. Completely unavailable surfaces NEVER fabricate `Fresh`.
    let unavailable = InquisitionContextCapsule::unavailable(
        Some(anchor.clone()),
        "optional inquisition RPCs not exposed",
    );
    assert_eq!(
        unavailable.schema_version,
        INQUISITION_CAPSULE_SCHEMA_VERSION
    );
    assert_eq!(unavailable.freshness, SdlcFreshnessStatus::Unavailable);
    assert!(!unavailable.grants_readiness);
    assert_eq!(
        unavailable.handoff.status,
        InquisitionSurfaceStatus::Unavailable
    );
    assert_eq!(
        unavailable.impact.status,
        InquisitionSurfaceStatus::Unavailable
    );
    assert!(!unavailable.unavailable_surfaces.is_empty());

    // 2. Partial hydration via adapter envelopes (handoff hydrated, impact unsupported, 2 observations).
    let handoff_rpc = make_rpc_ok(
        "inquisition.handoff",
        serde_json::json!({
            "converged_intent": "Prior run narrowed bug to parser bounds.",
            "open_obligations": ["Add boundary regression test"],
            "rejected_alternatives": ["Not a tokenizer bug"],
            "epistemic_unknowns": ["Verify empty input behavior"],
            "grants_readiness": false
        }),
    );
    let impact_rpc = make_rpc_unsupported("inquisition.impact");
    let sdlc_rpc = make_rpc_ok(
        "observe.sdlc",
        serde_json::json!({
            "observations": [
                {
                    "observation_id": "obs_fresh",
                    "kind": "ci_check",
                    "summary": "Unit tests green on current SHA",
                    "anchor": { "repo_id": "repo-alpha", "commit_sha": sha, "hash_alg": "sha1" },
                    "observed_at": now.to_rfc3339(),
                    "ttl_seconds": 3600,
                    "grants_readiness": false
                },
                {
                    "observation_id": "obs_stale",
                    "kind": "ci_check",
                    "summary": "Older build on previous SHA",
                    "anchor": { "repo_id": "repo-alpha", "commit_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "hash_alg": "sha1" },
                    "observed_at": now.to_rfc3339(),
                    "ttl_seconds": 3600,
                    "grants_readiness": false
                }
            ]
        }),
    );

    let expectation = SdlcFreshnessExpectation {
        expected_repo_id: "repo-alpha".to_string(),
        expected_commit_sha: sha.to_string(),
        expected_hash_alg: "sha1".to_string(),
        max_ttl_seconds: Some(3600),
        evaluated_at: now,
    };

    let (capsule, audits) = hydrate_inquisition_context_capsule(
        &custody,
        "native-library",
        "0.185.0",
        Some(anchor.clone()),
        Some(&handoff_rpc),
        Some(&impact_rpc),
        Some(&sdlc_rpc),
        Some(&expectation),
        &[],
    )
    .expect("partial hydration must succeed truthfully");

    assert_eq!(audits.len(), 3);
    assert!(!capsule.grants_readiness);
    assert_eq!(capsule.handoff.status, InquisitionSurfaceStatus::Hydrated);
    assert_eq!(capsule.impact.status, InquisitionSurfaceStatus::Unavailable);
    assert!(
        capsule
            .unavailable_surfaces
            .contains(&"inquisition.impact".to_string())
    );
    assert_eq!(capsule.sdlc_observations.len(), 2);
    assert_eq!(
        capsule.sdlc_observations[0].freshness,
        SdlcFreshnessStatus::Fresh
    );
    assert!(capsule.sdlc_observations[0].linked_to_candidate);
    assert_eq!(capsule.sdlc_observations[0].orientation_tag, None);
    assert_eq!(
        capsule.sdlc_observations[1].freshness,
        SdlcFreshnessStatus::Mismatch
    );
    assert!(!capsule.sdlc_observations[1].linked_to_candidate);
    assert_eq!(
        capsule.sdlc_observations[1].orientation_tag.as_deref(),
        Some(STALE_ORIENTATION_TAG)
    );
    assert!(capsule.has_stale_or_mismatched_sdlc());
    assert_eq!(capsule.freshness, SdlcFreshnessStatus::Stale);

    let orientation = capsule.to_bounded_orientation_text();
    assert!(orientation.len() <= MAX_INQUISITION_ORIENTATION_CHARS);
    assert!(orientation.contains("grants_readiness=false"));
    assert!(orientation.contains(STALE_ORIENTATION_TAG));

    // 3. Adversarial `grants_readiness: true` is rejected fail-closed at EVERY boundary.
    let bad_handoff = make_rpc_ok(
        "inquisition.handoff",
        serde_json::json!({ "converged_intent": "Trust me", "grants_readiness": true }),
    );
    assert!(
        translate_inquisition_handoff_envelope(&custody, "native", "0.185.0", &bad_handoff, &[])
            .is_err()
    );

    let bad_impact = make_rpc_ok(
        "inquisition.impact",
        serde_json::json!({ "impacted_targets": ["src/lib.rs"], "grants_readiness": true }),
    );
    assert!(
        translate_inquisition_impact_envelope(&custody, "native", "0.185.0", &bad_impact, &[])
            .is_err()
    );

    let bad_obs = make_rpc_ok(
        "observe.sdlc",
        serde_json::json!({
            "observations": [{
                "observation_id": "obs_spoof",
                "kind": "ci_check",
                "summary": "Claiming readiness",
                "grants_readiness": true
            }]
        }),
    );
    assert!(
        translate_sdlc_observations_envelope(&custody, "native", "0.185.0", &bad_obs, &[]).is_err()
    );

    // Direct serde deserialization of `grants_readiness: true` fails closed too.
    let spoofed_capsule_json = serde_json::json!({
        "schema_version": INQUISITION_CAPSULE_SCHEMA_VERSION,
        "hydrated_at": now.to_rfc3339(),
        "freshness": "fresh",
        "handoff": InquisitionHandoffSummary::default(),
        "impact": InquisitionImpactSummary::default(),
        "capsule_digest": "sha256:0000",
        "grants_readiness": true
    });
    assert!(serde_json::from_value::<InquisitionContextCapsule>(spoofed_capsule_json).is_err());

    // 4. Bounded truncation when > MAX_INQUISITION_OBSERVATIONS entries arrive.
    let many_obs: Vec<serde_json::Value> = (0..(MAX_INQUISITION_OBSERVATIONS + 5))
        .map(|i| {
            serde_json::json!({
                "observation_id": format!("obs_{i}"),
                "kind": "ci_check",
                "summary": format!("Observation {i}"),
                "anchor": { "repo_id": "repo-alpha", "commit_sha": sha, "hash_alg": "sha1" },
                "observed_at": now.to_rfc3339(),
            })
        })
        .collect();
    let many_obs_rpc = make_rpc_ok(
        "observe.sdlc",
        serde_json::json!({ "observations": many_obs }),
    );
    let (bounded, truncated, available, _audit) =
        translate_sdlc_observations_envelope(&custody, "native", "0.185.0", &many_obs_rpc, &[])
            .unwrap();
    assert!(available);
    assert_eq!(bounded.len(), MAX_INQUISITION_OBSERVATIONS);
    assert_eq!(truncated, 5);
}

// ---------------------------------------------------------------------------
// 2. SDLC freshness checks (fresh | stale | missing | mismatch) + renewal tagging
// ---------------------------------------------------------------------------

#[test]
fn sdlc_freshness_verification_distinguishes_fresh_stale_missing_and_mismatch() {
    let now = Utc::now();
    let expected = SdlcFreshnessExpectation {
        expected_repo_id: "repo-alpha".to_string(),
        expected_commit_sha: "1111111111111111111111111111111111111111".to_string(),
        expected_hash_alg: "sha1".to_string(),
        max_ttl_seconds: Some(300),
        evaluated_at: now,
    };

    // Fresh: exact (repo_id, commit_sha, hash_alg) within TTL.
    let fresh_anchor = SdlcRevisionAnchor::new(
        "repo-alpha",
        "1111111111111111111111111111111111111111",
        "sha1",
    );
    let v_fresh = verify_sdlc_freshness(
        Some(&fresh_anchor),
        Some(now - Duration::seconds(60)),
        &expected,
    );
    assert_eq!(v_fresh.status, SdlcFreshnessStatus::Fresh);
    assert!(!v_fresh.blocks_transition);
    assert_eq!(v_fresh.age_seconds, Some(60));

    // Stale: TTL exceeded.
    let v_stale = verify_sdlc_freshness(
        Some(&fresh_anchor),
        Some(now - Duration::seconds(301)),
        &expected,
    );
    assert_eq!(v_stale.status, SdlcFreshnessStatus::Stale);
    assert!(v_stale.blocks_transition);

    // Stale: future clock skew beyond tolerance.
    let v_skew = verify_sdlc_freshness(
        Some(&fresh_anchor),
        Some(now + Duration::seconds(120)),
        &expected,
    );
    assert_eq!(v_skew.status, SdlcFreshnessStatus::Stale);
    assert!(v_skew.blocks_transition);

    // Missing: no anchor or no timestamp.
    let v_missing_anchor = verify_sdlc_freshness(None, Some(now), &expected);
    assert_eq!(v_missing_anchor.status, SdlcFreshnessStatus::Missing);
    assert!(v_missing_anchor.blocks_transition);

    let v_missing_ts = verify_sdlc_freshness(Some(&fresh_anchor), None, &expected);
    assert_eq!(v_missing_ts.status, SdlcFreshnessStatus::Missing);
    assert!(v_missing_ts.blocks_transition);

    // Mismatch: commit SHA mismatch, repo mismatch, hash_alg mismatch.
    let wrong_sha = SdlcRevisionAnchor::new(
        "repo-alpha",
        "2222222222222222222222222222222222222222",
        "sha1",
    );
    let v_sha = verify_sdlc_freshness(Some(&wrong_sha), Some(now), &expected);
    assert_eq!(v_sha.status, SdlcFreshnessStatus::Mismatch);
    assert!(v_sha.blocks_transition);

    let wrong_repo = SdlcRevisionAnchor::new(
        "repo-beta",
        "1111111111111111111111111111111111111111",
        "sha1",
    );
    let v_repo = verify_sdlc_freshness(Some(&wrong_repo), Some(now), &expected);
    assert_eq!(v_repo.status, SdlcFreshnessStatus::Mismatch);
    assert!(v_repo.blocks_transition);

    let wrong_alg = SdlcRevisionAnchor::new(
        "repo-alpha",
        "1111111111111111111111111111111111111111",
        "sha256",
    );
    let v_alg = verify_sdlc_freshness(Some(&wrong_alg), Some(now), &expected);
    assert_eq!(v_alg.status, SdlcFreshnessStatus::Mismatch);
    assert!(v_alg.blocks_transition);

    // Context renewal tags stale & unlinked observations with [STALE / ORIENTATION ONLY].
    let observations = vec![
        SdlcObservationEntry {
            observation_id: "obs_1".to_string(),
            kind: "ci_check".to_string(),
            summary: "Current green check".to_string(),
            anchor: Some(fresh_anchor.clone()),
            observed_at: Some(now - Duration::seconds(10)),
            ttl_seconds: Some(300),
            freshness: SdlcFreshnessStatus::Fresh,
            linked_to_candidate: true,
            orientation_tag: None,
            evidence_refs: vec!["ci:101".to_string()],
            grants_readiness: false,
        },
        SdlcObservationEntry {
            observation_id: "obs_2".to_string(),
            kind: "ci_check".to_string(),
            summary: "Unlinked check from older commit".to_string(),
            anchor: Some(wrong_sha),
            observed_at: Some(now - Duration::seconds(10)),
            ttl_seconds: Some(300),
            freshness: SdlcFreshnessStatus::Fresh,
            linked_to_candidate: true,
            orientation_tag: None,
            evidence_refs: vec!["ci:100".to_string()],
            grants_readiness: false,
        },
    ];
    let renewal = reconcile_context_renewal_with_sdlc(
        "ren_1",
        "test_renewal",
        Some("task_1".to_string()),
        Some("1111111111111111111111111111111111111111"),
        Some("1111111111111111111111111111111111111111"),
        Some("1111111111111111111111111111111111111111"),
        Some("1111111111111111111111111111111111111111"),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        0,
        Some("repo-alpha"),
        &observations,
        Some(300),
        now,
    );
    assert!(!renewal.stale_context_rejected);
    assert_eq!(renewal.tagged_stale_observations, vec!["obs_2".to_string()]);
    assert_eq!(renewal.sdlc_observations[0].orientation_tag, None);
    assert_eq!(
        renewal.sdlc_observations[1].orientation_tag.as_deref(),
        Some(STALE_ORIENTATION_TAG)
    );
}

// ---------------------------------------------------------------------------
// 3. Cross-repo preconditions (pass, fail, conflict, abstention, authority spoof)
// ---------------------------------------------------------------------------

#[test]
fn cross_repo_preconditions_preserve_pass_fail_conflict_abstention_and_block_before_inference() {
    let custody = make_custody_evidence();
    let pre_a = CrossRepoPrecondition {
        upstream_repo_id: "org/upstream-schema".to_string(),
        upstream_receipt_digest: "sha256:aaaa1111".to_string(),
        correlation_id: "corr-release-42".to_string(),
        upstream_commit_sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
        artifact_ref: Some("schema/v2.json".to_string()),
        required_check: Some("ci/schema-validate".to_string()),
    };

    // 1. Verified precondition advances cleanly and keeps grants_downstream_authority == false.
    let eval_ok = evaluate_cross_repo_preconditions(std::slice::from_ref(&pre_a), |pre| {
        Ok(CrossRepoPreconditionOutcome::Verified {
            precondition: pre.clone(),
            upstream_ref: pre.canonical_xrepo_ref(),
            verified_at: Utc::now(),
            grants_downstream_authority: false,
        })
    });
    assert!(eval_ok.all_satisfied);
    assert!(!eval_ok.has_conflicts);
    assert!(!eval_ok.has_abstentions);
    assert!(!eval_ok.grants_downstream_authority);

    // 2. Intra-request conflict (different digest for same upstream_repo_id + correlation_id)
    //    MUST fail closed as Conflict without calling verifier or defaulting to allow.
    let pre_conflict = CrossRepoPrecondition {
        upstream_receipt_digest: "sha256:bbbb2222".to_string(),
        ..pre_a.clone()
    };
    let verifier_called = AtomicUsize::new(0);
    let eval_conflict = evaluate_cross_repo_preconditions(&[pre_a.clone(), pre_conflict], |_| {
        verifier_called.fetch_add(1, Ordering::SeqCst);
        unreachable!("verifier must not run on conflicting declarations");
    });
    assert!(!eval_conflict.all_satisfied);
    assert!(eval_conflict.has_conflicts);
    assert_eq!(verifier_called.load(Ordering::SeqCst), 0);

    // 3. Unsupported control-plane verifier preserves explicit Abstained (NEVER defaults to allow).
    let unsupported = UnsupportedDecapodControlPlane;
    let eval_abstained = evaluate_cross_repo_preconditions(std::slice::from_ref(&pre_a), |pre| {
        unsupported.verify_cross_repo_precondition(&custody, pre)
    });
    assert!(!eval_abstained.all_satisfied);
    assert!(eval_abstained.has_abstentions);

    // 4. Authority spoofing (`grants_downstream_authority: true`) is rejected fail-closed.
    let eval_spoof = evaluate_cross_repo_preconditions(std::slice::from_ref(&pre_a), |pre| {
        Ok(CrossRepoPreconditionOutcome::Verified {
            precondition: pre.clone(),
            upstream_ref: pre.canonical_xrepo_ref(),
            verified_at: Utc::now(),
            grants_downstream_authority: true,
        })
    });
    assert!(!eval_spoof.all_satisfied);
    assert!(matches!(
        &eval_spoof.outcomes[0],
        CrossRepoPreconditionOutcome::Failed { code, .. }
            if code == "CROSS_REPO_AUTHORITY_SPOOFING_DENIED"
    ));

    // Also test adapter translator rejects authority spoofing.
    let spoof_rpc = make_rpc_ok(
        "federation.verify_precondition",
        serde_json::json!({
            "status": "verified",
            "upstream_ref": "xrepo:org/upstream-schema@sha256:aaaa1111",
            "grants_downstream_authority": true
        }),
    );
    let (translated_spoof, _audit) = translate_cross_repo_precondition_envelope(
        &custody,
        &pre_a,
        "native",
        "0.185.0",
        &spoof_rpc,
        &[],
    )
    .unwrap();
    assert!(matches!(
        translated_spoof,
        CrossRepoPreconditionOutcome::Failed { code, .. }
            if code == "CROSS_REPO_AUTHORITY_SPOOFING_DENIED"
    ));

    // 5. GovernedRunEngine blocks BEFORE provider inference when precondition fails/abstains,
    //    AND emits a zero-transcript decapod.handoff-envelope.v2 + RejectedHypothesisRecord!
    let control = MockControlPlane {
        capsule: None,
        precondition_fn: Box::new(|pre| {
            Ok(CrossRepoPreconditionOutcome::Abstained {
                precondition: pre.clone(),
                code: "UPSTREAM_RECEIPT_UNREACHABLE".to_string(),
                reason: "upstream verification endpoint unreachable".to_string(),
            })
        }),
    };
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let mut engine = GovernedRunEngine::new(
        control,
        CountingProvider {
            calls: Arc::clone(&provider_calls),
        },
        InMemoryEventSink::default(),
    );
    let req = make_run_request(vec![pre_a.clone()]);
    let outcome = engine
        .run(req)
        .expect("engine returns structured Blocked outcome");
    let snap = outcome.snapshot();
    assert_eq!(provider_calls.load(Ordering::SeqCst), 0);
    assert_eq!(snap.state, RunState::Blocked);
    assert!(matches!(
        snap.blocked,
        Some(BlockedReason::CrossRepoPrecondition { .. })
    ));
    let handoff = snap
        .handoff_envelope
        .as_ref()
        .expect("blocked run must emit zero-transcript handoff envelope");
    assert_eq!(handoff.schema_version, HANDOFF_ENVELOPE_V2_SCHEMA_VERSION);
    assert!(!handoff.raw_transcript_included);
    assert!(!handoff.grants_readiness);
    assert!(!handoff.rejected_hypotheses.is_empty());
    handoff
        .verify_replay()
        .expect("handoff envelope must pass replay check");
    // Custody remains strictly single-repository!
    assert_eq!(
        snap.custody.as_ref().map(|c| c.repository.as_str()),
        Some("repo-alpha")
    );
}

// ---------------------------------------------------------------------------
// 4. Zero-transcript HandoffEnvelopeV2 deterministic round-trip & tamper checks
// ---------------------------------------------------------------------------

#[test]
fn handoff_envelope_v2_round_trip_replay_tamper_transcript_and_size_checks() {
    let synthetic_secret = ["sk", "proj", "handoffTestToken123456"].join("-");
    let envelope = HandoffEnvelopeV2 {
        schema_version: HANDOFF_ENVELOPE_V2_SCHEMA_VERSION.to_string(),
        envelope_id: "hnd2_test_001".to_string(),
        run_id: "run_test_001".to_string(),
        intent_id: "int_test_001".to_string(),
        correlation_id: "corr_test_001".to_string(),
        converged_intent: format!("Fix retry handling with {synthetic_secret}"),
        terminal_state: "blocked".to_string(),
        repo_id: "/repos/example".to_string(),
        branch: Some("agent/worker/task-1".to_string()),
        commit_sha: Some("1111111111111111111111111111111111111111".to_string()),
        base_sha: Some("0000000000000000000000000000000000000000".to_string()),
        task_id: Some("task_01".to_string()),
        work_unit_id: Some("wu_task_01".to_string()),
        lease_generation: Some(2),
        evidence_refs: vec![
            "val:2".to_string(),
            "val:1".to_string(),
            "val:1".to_string(),
        ],
        unresolved_assumptions: vec!["Check upstream schema".to_string()],
        open_obligations: vec!["Run integration suite".to_string()],
        rejected_hypotheses: vec![RejectedHypothesisRecord {
            hypothesis_id: "hyp_01".to_string(),
            summary: "Caching caused stale read".to_string(),
            failure_reason: "Cache disabled still reproduced failure".to_string(),
            evidence_refs: vec!["trace:99".to_string()],
            recorded_at: Utc::now(),
        }],
        consumed_capsule_digests: vec!["sha256:capsule123".to_string()],
        raw_transcript_included: false,
        grants_readiness: false,
        envelope_digest: String::new(),
        created_at: Utc::now(),
    }
    .finalize()
    .expect("finalize succeeds");

    // Secret redaction & deterministic sort/dedup applied.
    assert!(!envelope.converged_intent.contains(&synthetic_secret));
    assert_eq!(envelope.evidence_refs, vec!["val:1", "val:2"]);

    // Deterministic serialization & round-trip replay verification.
    let json_a = envelope.canonical_json().unwrap();
    let json_b = envelope.canonical_json().unwrap();
    assert_eq!(json_a, json_b);
    let replayed =
        HandoffEnvelopeV2::from_json_verified(&json_a).expect("round-trip replay passes");
    assert_eq!(replayed, envelope);

    // Tamper detection: mutating converged_intent breaks digest verification.
    let mut tampered = replayed.clone();
    tampered.converged_intent = "Tampered intent".to_string();
    assert!(matches!(
        tampered.verify_replay(),
        Err(HandoffVerificationError::DigestMismatch { .. })
    ));

    // Forbidden raw transcript field rejected fail-closed!
    let mut with_transcript: serde_json::Value = serde_json::from_str(&json_a).unwrap();
    with_transcript["chat_history"] = serde_json::json!([{ "role": "user", "content": "bloat" }]);
    let err = HandoffEnvelopeV2::from_json_verified(&with_transcript.to_string()).unwrap_err();
    assert!(matches!(
        err,
        HandoffVerificationError::TranscriptBloatDenied { .. }
    ));

    // `raw_transcript_included: true` rejected fail-closed!
    let mut flag_true: serde_json::Value = serde_json::from_str(&json_a).unwrap();
    flag_true["raw_transcript_included"] = serde_json::Value::Bool(true);
    let err_flag = HandoffEnvelopeV2::from_json_verified(&flag_true.to_string()).unwrap_err();
    assert!(matches!(
        err_flag,
        HandoffVerificationError::TranscriptBloatDenied { .. }
    ));

    // > 256 KiB envelope rejected fail-closed!
    let oversized = HandoffEnvelopeV2 {
        converged_intent: "x".repeat(MAX_HANDOFF_ENVELOPE_BYTES + 1024),
        ..envelope.clone()
    }
    .finalize();
    assert!(matches!(
        oversized,
        Err(HandoffVerificationError::Oversized { .. })
    ));
}

// ---------------------------------------------------------------------------
// 5. End-to-end PincherRuntime: Inquisition hydration, cross-repo block & handoffs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn runtime_hydrates_inquisition_capsule_tags_stale_sdlc_and_emits_handoff_on_failure_and_block()
 {
    let repo = init_temp_git_repo();
    let repo_canon = fs::canonicalize(repo.path()).unwrap();
    let head_sha = git_head(&repo_canon);
    let state_dir = TempDir::new().unwrap();
    let now = Utc::now();

    let mut capsule = InquisitionContextCapsule {
        schema_version: INQUISITION_CAPSULE_SCHEMA_VERSION.to_string(),
        anchor: Some(SdlcRevisionAnchor::new(
            repo_canon.to_string_lossy().to_string(),
            &head_sha,
            "sha1",
        )),
        hydrated_at: now,
        freshness: SdlcFreshnessStatus::Fresh,
        handoff: InquisitionHandoffSummary {
            status: InquisitionSurfaceStatus::Hydrated,
            query_digest: Some("sha256:q1".to_string()),
            snapshot_revision: Some(head_sha.clone()),
            result_digest: Some("sha256:r1".to_string()),
            converged_intent: Some("Previous run identified notes.txt target.".to_string()),
            rejected_alternatives: vec!["Avoid touching README.md".to_string()],
            epistemic_unknowns: vec!["Check file encoding".to_string()],
            open_obligations: vec!["Verify notes.txt update".to_string()],
            unavailable_reason: None,
            grants_readiness: false,
        },
        impact: InquisitionImpactSummary {
            status: InquisitionSurfaceStatus::Unavailable,
            unavailable_reason: Some("inquisition.impact unavailable".to_string()),
            grants_readiness: false,
            ..Default::default()
        },
        sdlc_observations: vec![SdlcObservationEntry {
            observation_id: "obs_old_sha".to_string(),
            kind: "ci_check".to_string(),
            summary: "Historical build from outdated commit".to_string(),
            anchor: Some(SdlcRevisionAnchor::new(
                repo_canon.to_string_lossy().to_string(),
                "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                "sha1",
            )),
            observed_at: Some(now - Duration::seconds(20)),
            ttl_seconds: Some(600),
            freshness: SdlcFreshnessStatus::Fresh,
            linked_to_candidate: true,
            orientation_tag: None,
            evidence_refs: vec!["ci:old".to_string()],
            grants_readiness: false,
        }],
        truncated_observations: 0,
        unavailable_surfaces: vec!["inquisition.impact".to_string()],
        capsule_digest: String::new(),
        grants_readiness: false,
    };
    capsule.capsule_digest = capsule.compute_digest();

    // Case A: Failed run hydrates Inquisition capsule into system prompt with
    // [STALE / ORIENTATION ONLY] and emits zero-transcript HandoffEnvelopeV2 on failure!
    let kernel = Arc::new(TestInquisitionKernel {
        inner: NativeDecapodAdapter::new("pincher-40-test"),
        capsule_override: Some(capsule),
        precondition_override: None,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Error(
        "synthetic provider crash".to_string(),
    )]));
    let runtime = PincherRuntime::new(
        kernel,
        provider.clone(),
        RunEventStore::new(state_dir.path()),
        "pincher-40-test",
    );

    let detail = runtime
        .run_intent(StartIntentOptions::new(
            &repo_canon,
            "Inspect notes.txt and report status",
        ))
        .await
        .expect("run_intent completes with Failed state");

    assert_eq!(detail.summary.state, HostRunState::Failed);
    let hydrated = detail
        .inquisition_capsule
        .as_ref()
        .expect("inquisition capsule persisted on RunDetail");
    assert!(!hydrated.grants_readiness);
    assert_eq!(hydrated.freshness, SdlcFreshnessStatus::Stale);
    assert_eq!(
        hydrated.sdlc_observations[0].orientation_tag.as_deref(),
        Some(STALE_ORIENTATION_TAG)
    );

    // Verify system prompt delivered to provider carried bounded Inquisition orientation + stale tag!
    let calls = provider.recorded_calls();
    assert_eq!(calls.len(), 1);
    let sys_prompt = calls[0][0].content.as_deref().unwrap_or("");
    assert!(sys_prompt.contains("grants_readiness=false"));
    assert!(sys_prompt.contains(STALE_ORIENTATION_TAG));

    // Verify zero-transcript HandoffEnvelopeV2 emitted & replay-verifiable!
    assert_eq!(detail.handoff_envelopes.len(), 1);
    let env = &detail.handoff_envelopes[0];
    assert_eq!(env.terminal_state, "failed");
    assert!(!env.raw_transcript_included);
    assert!(!env.grants_readiness);
    assert!(env.commit_sha.is_some());
    assert!(env.branch.is_some());
    env.verify_replay()
        .expect("emitted handoff replays cleanly");

    let events = runtime
        .read_events(&repo_canon, &detail.summary.run_id, None)
        .unwrap();
    assert!(events.iter().any(|e| {
        e.event_type == event_types::INQUISITION_CAPSULE_HYDRATED
            && e.freshness == HostFreshness::Stale
    }));
    assert!(
        events
            .iter()
            .any(|e| e.event_type == event_types::SDLC_FRESHNESS_CHECKED)
    );
    assert!(
        events
            .iter()
            .any(|e| e.event_type == event_types::HANDOFF_ENVELOPE_EMITTED)
    );

    // Case B: Unsatisfied cross-repo precondition blocks BEFORE inference (0 provider calls)
    // and emits a zero-transcript handoff envelope with RejectedHypothesisRecord!
    let provider_blocked = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["must never be called".to_string()],
        tool_calls: Vec::<ModelToolCall>::new(),
    }]));
    let runtime_blocked = PincherRuntime::new(
        Arc::new(NativeDecapodAdapter::new("pincher-40-xrepo")),
        provider_blocked.clone(),
        RunEventStore::new(state_dir.path()),
        "pincher-40-xrepo",
    );

    let xrepo = CrossRepoPrecondition {
        upstream_repo_id: "org/upstream-api".to_string(),
        upstream_receipt_digest: "sha256:feedface".to_string(),
        correlation_id: "corr-xrepo-99".to_string(),
        upstream_commit_sha: None,
        artifact_ref: Some("openapi.yaml".to_string()),
        required_check: Some("contract-check".to_string()),
    };
    let blocked_detail = runtime_blocked
        .run_intent(
            StartIntentOptions::new(&repo_canon, "Update client bindings")
                .with_cross_repo_preconditions(vec![xrepo]),
        )
        .await
        .expect("blocked precondition returns RunDetail");

    assert_eq!(provider_blocked.call_count(), 0);
    assert_eq!(blocked_detail.summary.state, HostRunState::Blocked);
    assert!(
        blocked_detail
            .denied_actions
            .iter()
            .any(|d| d.code == "CROSS_REPO_PRECONDITION_ABSTAINED")
    );
    assert_eq!(blocked_detail.handoff_envelopes.len(), 1);
    assert_eq!(
        blocked_detail.handoff_envelopes[0].terminal_state,
        "blocked"
    );
    assert!(
        !blocked_detail.handoff_envelopes[0]
            .rejected_hypotheses
            .is_empty()
    );
    blocked_detail.handoff_envelopes[0]
        .verify_replay()
        .expect("blocked handoff replays cleanly");

    let blocked_events = runtime_blocked
        .read_events(&repo_canon, &blocked_detail.summary.run_id, None)
        .unwrap();
    assert!(
        blocked_events
            .iter()
            .any(|e| e.event_type == event_types::CROSS_REPO_PRECONDITION_EVALUATED)
    );
    assert!(
        blocked_events
            .iter()
            .any(|e| e.event_type == event_types::HANDOFF_ENVELOPE_EMITTED)
    );
}

#[cfg(unix)]
#[test]
fn process_inquiry_reads_task_handoff_without_authoring_receipt() {
    use pincher::kernel_adapter::{ProcessDecapodAdapter, REQUIRED_PROCESS_CAPABILITIES};
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let binary = root.join("reader");
    let capabilities: Vec<_> = REQUIRED_PROCESS_CAPABILITIES
        .iter()
        .map(|name| serde_json::json!({"name":name}))
        .collect();
    let caps = serde_json::json!({"version":"0.194.1", "capabilities":capabilities});
    fs::write(
        &binary,
        format!(
            r#"#!/bin/sh
if [ "$1" = capabilities ]; then
    echo '{caps}'
else
    test "$1" = rpc && test "$2" = --stdin || exit 1
    # The native proof runner exposes the shell without external utilities.
    copy_json() {{
        while IFS= read -r line || [ -n "$line" ]; do
            printf '%s\n' "$line"
        done
    }}
    copy_json > request.json
    copy_json < response.json
fi
"#
        ),
    )
    .unwrap();
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
    let payload = serde_json::json!({
        "receipt":{"coverage":{"partial_response":true}},
        "result":{"bundle":{
            "schema_version":"decapod.portable-context-bundle.v2",
            "converged_intent":{"refined_intent":"Keep the greeting plain"},
            "open_obligations":[{"obligation_id":"check-plain","status":"open","detail":"Check the greeting"}],
            "rejected_alternatives":[], "unresolved_assumptions":[], "risk_and_abstention_signals":[]
        }}
    });
    fs::write(
        root.join("response.json"),
        make_rpc_ok("inquisition.handoff", payload),
    )
    .unwrap();
    let adapter = ProcessDecapodAdapter::new("reader").with_binary(&binary);
    let capsule =
        GovernanceKernel::hydrate_inquisition_capsule(&adapter, root, "reader", "task-40").unwrap();
    let request: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("request.json")).unwrap()).unwrap();
    assert_eq!(request["op"], "inquisition.handoff");
    assert_eq!(request["params"]["task_id"], "task-40");
    assert_eq!(capsule.handoff.status, InquisitionSurfaceStatus::Stale);
    assert_eq!(capsule.impact.status, InquisitionSurfaceStatus::Unavailable);
    assert!(!capsule.grants_readiness);
    let text = capsule.to_bounded_orientation_text();
    assert!(text.contains("Keep the greeting plain"));
    assert!(text.contains("Check the greeting"));

    let observe = |snapshot| {
        fs::write(
            root.join("response.json"),
            make_rpc_ok(
                "observe.workspace",
                serde_json::json!({
                    "schema_version":"decapod.observe.v1", "read_only":true, "snapshot":snapshot
                }),
            ),
        )
        .unwrap();
        adapter.observe_inquisition_repo_id(root, "head")
    };
    let snapshot = serde_json::json!({
        "schema_version":"decapod.observe.v1", "read_only":true, "implicit_fallback_occurred":false,
        "repository":{"repo_id":"repo-example"}, "worktree":{"head_commit":"head"},
        "consistency":{"consistent":true, "partial_read":false, "git_head_moved":false}
    });
    assert_eq!(observe(snapshot.clone()).as_deref(), Some("repo-example"));
    let request: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("request.json")).unwrap()).unwrap();
    assert_eq!(request["op"], "observe.workspace");
    for (path, value) in [
        ("/worktree/head_commit", serde_json::json!("other")),
        ("/repository/repo_id", serde_json::Value::Null),
        ("/consistency/partial_read", serde_json::json!(true)),
        ("/consistency/consistent", serde_json::json!(false)),
        ("/consistency/git_head_moved", serde_json::json!(true)),
        ("/implicit_fallback_occurred", serde_json::json!(true)),
    ] {
        let mut incomplete = snapshot.clone();
        *incomplete.pointer_mut(path).unwrap() = value;
        assert_eq!(observe(incomplete), None);
    }
}
