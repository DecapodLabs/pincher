//! Issue #41 integration & adversarial test suite:
//! - Tri-mode delivery policy enforcement (`ObserveOnly | OperatorGovernedExecute | AutonomousHookDelivery`)
//! - Narrow non-shell confined delivery executors (`DeliveryRollback`, `FeatureFlagKillSwitch`,
//!   `SecretRotationTrigger`) with independent post-action readback & host events
//! - Governed incident-remediation profile (`pincher.remediation-run.v1`) over `GovernedRunEngine`
//! - Sandboxed local extension sidecar runner (`decapod.plugin.rpc.v1`, `decapod.extension-manifest.v1`,
//!   `decapod.secret.ref.v1`, `scrub_inherited_environment`, `THIRD_PARTY_AUTH_PATHS`, WASM component,
//!   SSRF/IMDS/egress/canary negative vectors, and `adapter_envelope_conformance` parity).

use chrono::{Duration, Utc};
use pincher::{
    AdmittedPluginInvocation, ApprovalStatus, AuthorizedPluginStore,
    ConfinedFeatureFlagKillSwitchExecutor, ConfinedRollbackExecutor,
    ConfinedSecretRotationTriggerExecutor, ContextEvidence, ContextEvidenceRef, ContractIdentity,
    CorrelationId, CustodyBinding, CustodyEvidence, CustodyReceiptRef, DEFAULT_PLUGIN_HOST_API,
    DELIVERY_ACTION_RECEIPT_SCHEMA_VERSION, DELIVERY_POLICY_SCHEMA_VERSION, DataGovernancePolicy,
    DecapodControlPlane, DecapodPortError, DeliveryActionClass, DeliveryActionCoordinator,
    DeliveryActionRequest, DeliveryApprovalReceipt, DeliveryExecutionMode, DeliveryPolicy,
    DeliveryValidationProof, EXTENSION_EXECUTION_RECEIPT_SCHEMA_VERSION,
    EXTENSION_MANIFEST_SCHEMA_VERSION, EgressPolicyMode, ExtensionCapability, ExtensionCarrier,
    ExtensionExecutionMode, ExtensionManifest, ExtensionObservationCoverage,
    ExtensionResourceLimits, ExtensionRpcRequest, ExtensionRpcResponse, ExtensionSidecarError,
    GovernedInferenceRequest, GovernedRunEngine, HandoffEnvelopeV2, IdempotencyKey,
    InMemoryEventSink, IncidentSeverity, InquisitionContextCapsule, InquisitionRootCauseReport,
    IntentId, InterlockDecision, LocalExtensionSidecarRunner, MarketplaceAdmissionAuthority,
    MarketplaceAdmissionPolicy, MarketplaceAdmissionProof, MarketplaceAdmissionRequest,
    MarketplaceOperation, MarketplacePlatformPins, PLUGIN_RPC_SCHEMA_VERSION, PiiPolicyMode,
    PluginSelection, ProofEvidence, ProofEvidenceRef, ProviderError, ProviderProposal,
    ProviderProposalRef, ProviderTurn, REMEDIATION_RUN_SCHEMA_VERSION, RemediationOutcomeStatus,
    RemediationReproducer, RemediationRunProfile, RemediationRunRequest, RepositoryRef,
    ReproductionStatus, ResourceBudgetCap, RollbackMitigationPlan, RollbackMitigationStep,
    RootCauseAttributionKind, RunId, RunRequest, RunState, RuntimeSignalRef,
    SECRET_REF_SCHEMA_VERSION, SecretRefLocator, SessionRef, TaskRef, ValidationEvidence,
    ValidationEvidenceRef, WASM_COMPONENT_TARGET_TRIPLE, WasmComponentHost, WorkUnitRef,
    WorkspaceRef, current_native_target_triple, event_types, is_forbidden_ssrf_or_imds_host,
    is_third_party_auth_path, scrub_inherited_environment, sha256_hex_lower,
    translate_extension_rpc_envelope, translate_inquisition_root_cause_envelope,
};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tempfile::TempDir;

fn sample_proof(commit_sha: &str, now: chrono::DateTime<Utc>) -> DeliveryValidationProof {
    DeliveryValidationProof {
        candidate_sha: commit_sha.to_string(),
        tree_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        receipt_digest: "sha256:validproofdigest0123456789".to_string(),
        verified_at: now - Duration::minutes(5),
        expires_at: now + Duration::minutes(55),
        publication_ready: true,
        fail_count: 0,
        scope: "workbranch".to_string(),
    }
}

fn sample_approval(
    commit_sha: &str,
    action_class: DeliveryActionClass,
    env: &str,
    now: chrono::DateTime<Utc>,
) -> DeliveryApprovalReceipt {
    DeliveryApprovalReceipt {
        approval_id: "appr_41_1".to_string(),
        approver_principal: "operator@example.org".to_string(),
        approved_commit_sha: commit_sha.to_string(),
        approved_action_class: action_class,
        approved_environment: env.to_string(),
        approved_at: now - Duration::minutes(2),
        expires_at: now + Duration::minutes(30),
        receipt_digest: "sha256:approvaldigest0123456789".to_string(),
    }
}

fn sample_delivery_request(
    action_class: DeliveryActionClass,
    commit_sha: &str,
    now: chrono::DateTime<Utc>,
) -> DeliveryActionRequest {
    let mut params = BTreeMap::new();
    params.insert("rollback_to_commit_sha".to_string(), commit_sha.to_string());
    DeliveryActionRequest {
        request_id: "req_deliv_41".to_string(),
        run_id: "run_deliv_41".to_string(),
        intent_id: "intent_deliv_41".to_string(),
        correlation_id: "corr_deliv_41".to_string(),
        repo_id: "DecapodLabs/pincher".to_string(),
        commit_sha: commit_sha.to_string(),
        target_environment: "staging".to_string(),
        target_resource: "checkout-api".to_string(),
        action_class,
        parameters: params,
        secret_refs: vec![SecretRefLocator::new(
            "sec_checkout_signing",
            "oidc://idp.example.org/staging/checkout-signing",
            "checkout-api",
            "staging",
        )],
        validation_proof: Some(sample_proof(commit_sha, now)),
        approval_receipt: Some(sample_approval(commit_sha, action_class, "staging", now)),
        action_admission_digest: Some("sha256:admit41digest".to_string()),
    }
}

// ---------------------------------------------------------------------------
// 1. Tri-Mode Delivery Policy & Narrow Confined Action Executors (#41)
// ---------------------------------------------------------------------------

#[test]
fn tri_mode_delivery_policy_fails_closed_on_observe_only_and_stale_or_missing_proofs_41() {
    let now = Utc::now();
    let commit = "1111111111111111111111111111111111111111";

    // Default policy is ObserveOnly; TOML without [delivery] also defaults to ObserveOnly.
    let default_policy = DeliveryPolicy::default();
    assert_eq!(default_policy.mode, DeliveryExecutionMode::ObserveOnly);
    assert_eq!(
        default_policy.schema_version,
        DELIVERY_POLICY_SCHEMA_VERSION
    );
    let parsed_empty = DeliveryPolicy::from_toml_str("[repo]\nmode = \"local\"\n").unwrap();
    assert_eq!(parsed_empty.mode, DeliveryExecutionMode::ObserveOnly);

    // Attempting to weaken require_post_action_readback fails closed.
    assert!(
        DeliveryPolicy::from_toml_str(
            "[delivery]\nmode = \"operator_governed_execute\"\nrequire_post_action_readback = false\n"
        )
        .is_err()
    );

    // ObserveOnly MUST fail closed with DELIVERY_EXECUTION_DISABLED without mutating executor!
    let mut initial = BTreeMap::new();
    initial.insert(
        "staging:checkout-api".to_string(),
        "9999999999999999999999999999999999999999".to_string(),
    );
    let rb_exec = Arc::new(ConfinedRollbackExecutor::new(initial));
    let coord_obs = DeliveryActionCoordinator::new(default_policy, "agent-41", "native")
        .unwrap()
        .register_executor(rb_exec.clone());
    let req = sample_delivery_request(DeliveryActionClass::DeliveryRollback, commit, now);
    let (res, receipt, evs) = coord_obs.execute(&req, now);
    let err = res.expect_err("ObserveOnly must deny delivery execution");
    assert_eq!(err.code(), "DELIVERY_EXECUTION_DISABLED");
    assert!(!receipt.admitted);
    assert!(!receipt.executed);
    assert!(!receipt.readback_verified);
    assert_eq!(
        receipt.schema_version,
        DELIVERY_ACTION_RECEIPT_SCHEMA_VERSION
    );
    assert_eq!(receipt.receipt_digest, receipt.compute_digest());
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].event_type, event_types::ACTION_DENIED);
    assert_eq!(
        rb_exec.current_revision("staging:checkout-api").as_deref(),
        Some("9999999999999999999999999999999999999999"),
        "ObserveOnly must not mutate target state"
    );

    // OperatorGovernedExecute policy loaded from TOML.
    let op_policy = DeliveryPolicy::from_toml_str(
        r#"
[delivery]
mode = "operator_governed_execute"
max_validation_age_secs = 1800
allowed_environments = ["staging", "production"]
operator_allowed_actions = ["delivery_rollback", "feature_flag_kill_switch", "secret_rotation_trigger"]
"#,
    )
    .unwrap();
    let coord_op = DeliveryActionCoordinator::new(op_policy, "agent-41", "native")
        .unwrap()
        .register_executor(rb_exec.clone());

    // Missing validation proof -> DELIVERY_VALIDATION_PROOF_MISSING.
    let mut no_proof = req.clone();
    no_proof.validation_proof = None;
    let (r, _, _) = coord_op.execute(&no_proof, now);
    assert_eq!(r.unwrap_err().code(), "DELIVERY_VALIDATION_PROOF_MISSING");

    // Expired validation proof -> DELIVERY_VALIDATION_PROOF_EXPIRED.
    let mut expired_proof = req.clone();
    expired_proof.validation_proof.as_mut().unwrap().expires_at = now - Duration::seconds(1);
    let (r, _, _) = coord_op.execute(&expired_proof, now);
    assert_eq!(r.unwrap_err().code(), "DELIVERY_VALIDATION_PROOF_EXPIRED");

    // Commit mismatch -> DELIVERY_COMMIT_MISMATCH.
    let mut wrong_commit = req.clone();
    wrong_commit
        .validation_proof
        .as_mut()
        .unwrap()
        .candidate_sha = "2222222222222222222222222222222222222222".to_string();
    let (r, _, _) = coord_op.execute(&wrong_commit, now);
    assert_eq!(r.unwrap_err().code(), "DELIVERY_COMMIT_MISMATCH");

    // Missing operator approval -> DELIVERY_APPROVAL_REQUIRED.
    let mut no_approval = req.clone();
    no_approval.approval_receipt = None;
    let (r, _, _) = coord_op.execute(&no_approval, now);
    assert_eq!(r.unwrap_err().code(), "DELIVERY_APPROVAL_REQUIRED");

    // Plaintext secret inside parameters -> INV_ZERO_PLAINTEXT_SECRETS_VIOLATION.
    let mut leaked_param = req.clone();
    let fake_key = ["sk", "proj", "deliveryLeakTest9999999999"].join("-");
    leaked_param
        .parameters
        .insert("api_credential".to_string(), fake_key);
    let (r, _, _) = coord_op.execute(&leaked_param, now);
    assert_eq!(
        r.unwrap_err().code(),
        "INV_ZERO_PLAINTEXT_SECRETS_VIOLATION"
    );

    // Valid OperatorGovernedExecute rollback succeeds and emits action.admitted + proof.verified + delivery.action.executed!
    let (ok, receipt, evs) = coord_op.execute(&req, now);
    let outcome = ok.expect("valid governed rollback must succeed");
    assert!(outcome.receipt.admitted);
    assert!(outcome.receipt.executed);
    assert!(outcome.receipt.readback_verified);
    assert_eq!(receipt.receipt_digest, receipt.compute_digest());
    assert_eq!(
        rb_exec.current_revision("staging:checkout-api").as_deref(),
        Some(commit)
    );
    let types: Vec<&str> = evs.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        types,
        vec![
            event_types::ACTION_ADMITTED,
            event_types::PROOF_VERIFIED,
            event_types::DELIVERY_ACTION_EXECUTED
        ]
    );
}

#[test]
fn confined_kill_switch_secret_rotation_autonomous_hook_and_readback_failure_41() {
    let now = Utc::now();
    let commit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    // 1. Simulated readback mismatch NEVER emits proof.verified!
    let mut init_rev = BTreeMap::new();
    init_rev.insert("staging:checkout-api".to_string(), "oldrev".to_string());
    let bad_rb =
        Arc::new(ConfinedRollbackExecutor::new(init_rev).with_simulated_readback_mismatch(true));
    let mut policy = DeliveryPolicy {
        mode: DeliveryExecutionMode::OperatorGovernedExecute,
        allowed_environments: vec!["staging".to_string()],
        ..DeliveryPolicy::default()
    };
    let coord_bad = DeliveryActionCoordinator::new(policy.clone(), "agent-41", "native")
        .unwrap()
        .register_executor(bad_rb);
    let req_rb = sample_delivery_request(DeliveryActionClass::DeliveryRollback, commit, now);
    let (res, rcpt, evs) = coord_bad.execute(&req_rb, now);
    assert_eq!(res.unwrap_err().code(), "DELIVERY_READBACK_UNVERIFIED");
    assert!(!rcpt.readback_verified);
    assert!(
        !evs.iter()
            .any(|e| e.event_type == event_types::PROOF_VERIFIED)
    );
    assert!(
        evs.iter()
            .any(|e| e.event_type == event_types::PROOF_FAILED)
    );

    // 2. Confined SecretRotationTrigger operates strictly on decapod.secret.ref.v1 locators.
    let rot_exec = Arc::new(ConfinedSecretRotationTriggerExecutor::new());
    let coord_rot = DeliveryActionCoordinator::new(policy.clone(), "agent-41", "native")
        .unwrap()
        .register_executor(rot_exec.clone());
    let req_rot = sample_delivery_request(DeliveryActionClass::SecretRotationTrigger, commit, now);
    let (rot_ok, rot_rcpt, _) = coord_rot.execute(&req_rot, now);
    assert!(rot_ok.is_ok());
    assert!(rot_rcpt.readback_verified);
    assert_eq!(rot_exec.current_generation("sec_checkout_signing"), 1);

    // 3. AutonomousHookDelivery allows ONLY allowlisted hook actions (e.g. FeatureFlagKillSwitch)
    // and rejects non-allowlisted ReleaseTrainPromote / DeliveryRollback.
    policy.mode = DeliveryExecutionMode::AutonomousHookDelivery;
    policy.autonomous_hook_allowed_actions = vec![DeliveryActionClass::FeatureFlagKillSwitch];
    let mut init_flags = BTreeMap::new();
    init_flags.insert("staging:checkout-api".to_string(), true);
    let ff_exec = Arc::new(ConfinedFeatureFlagKillSwitchExecutor::new(init_flags));
    let coord_hook = DeliveryActionCoordinator::new(policy, "agent-41", "native")
        .unwrap()
        .register_executor(ff_exec.clone());

    let mut req_ff =
        sample_delivery_request(DeliveryActionClass::FeatureFlagKillSwitch, commit, now);
    req_ff.approval_receipt = None; // Autonomous hook uses commit-anchored validate + hook allowlist
    let (ff_ok, ff_rcpt, ff_evs) = coord_hook.execute(&req_ff, now);
    assert!(ff_ok.is_ok());
    assert!(ff_rcpt.readback_verified);
    assert_eq!(ff_exec.is_flag_enabled("staging:checkout-api"), Some(false));
    assert!(
        ff_evs
            .iter()
            .any(|e| e.event_type == event_types::PROOF_VERIFIED)
    );

    let req_denied_hook =
        sample_delivery_request(DeliveryActionClass::ReleaseTrainPromote, commit, now);
    let (denied, _, _) = coord_hook.execute(&req_denied_hook, now);
    assert_eq!(
        denied.unwrap_err().code(),
        "DELIVERY_AUTONOMOUS_HOOK_ACTION_DENIED"
    );
}

// ---------------------------------------------------------------------------
// 2. Governed Incident-Remediation Profile (`pincher.remediation-run.v1`) (#41)
// ---------------------------------------------------------------------------

struct MockRemediationControlPlane {
    validation_passes: bool,
}

impl DecapodControlPlane for MockRemediationControlPlane {
    fn validate_custody(
        &self,
        custody: &CustodyBinding,
    ) -> Result<CustodyEvidence, DecapodPortError> {
        Ok(CustodyEvidence {
            session: custody.session.clone().unwrap(),
            task: custody.task.clone().unwrap(),
            work_unit: custody.work_unit.clone().unwrap(),
            repository: custody.repository.clone().unwrap(),
            workspace: custody.workspace.clone().unwrap(),
            receipt: CustodyReceiptRef::new("custody_rem_41").unwrap(),
            workspace_allowed: true,
        })
    }

    fn resolve_context(
        &self,
        _custody: &CustodyEvidence,
        _intent: &IntentId,
    ) -> Result<ContextEvidence, DecapodPortError> {
        Ok(ContextEvidence {
            reference: ContextEvidenceRef::new("ctx_rem_41").unwrap(),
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
            reference: ValidationEvidenceRef::new("val_rem_41").unwrap(),
            passed: self.validation_passes,
        })
    }

    fn obtain_proof(
        &self,
        _custody: &CustodyEvidence,
        validation: &ValidationEvidence,
    ) -> Result<ProofEvidence, DecapodPortError> {
        Ok(ProofEvidence {
            reference: ProofEvidenceRef::new("proof_rem_41").unwrap(),
            backed: validation.passed,
        })
    }
}

struct CountingRemediationProvider {
    calls: Arc<AtomicUsize>,
}

impl ProviderTurn for CountingRemediationProvider {
    fn infer(&self, _req: GovernedInferenceRequest) -> Result<ProviderProposal, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ProviderProposal {
            reference: ProviderProposalRef::new("prop_rem_41").unwrap(),
            output_digest: "sha256:remfix41".to_string(),
        })
    }
}

struct ScriptedReproducer {
    succeed_on_attempt: Option<u32>,
    elapsed_ms_per_attempt: u64,
}

impl RemediationReproducer for ScriptedReproducer {
    fn attempt_reproduce(
        &self,
        _signal: &RuntimeSignalRef,
        _root_cause: &InquisitionRootCauseReport,
        attempt: u32,
    ) -> (ReproductionStatus, Option<String>, String, u64) {
        if self.succeed_on_attempt == Some(attempt) {
            (
                ReproductionStatus::Reproduced,
                Some(format!("sha256:repro_attempt_{attempt}")),
                "deterministic panic counterexample reproduced".to_string(),
                self.elapsed_ms_per_attempt,
            )
        } else {
            (
                ReproductionStatus::NotReproduced,
                None,
                format!("attempt {attempt} did not reproduce"),
                self.elapsed_ms_per_attempt,
            )
        }
    }
}

fn sample_remediation_request(
    attribution: RootCauseAttributionKind,
    budget_cap: Option<ResourceBudgetCap>,
) -> RemediationRunRequest {
    let custody = CustodyBinding::complete(
        SessionRef::new("sess_rem_41").unwrap(),
        TaskRef::new("code_rem_41").unwrap(),
        WorkUnitRef::new("wu_rem_41").unwrap(),
        RepositoryRef::new("DecapodLabs/pincher").unwrap(),
        WorkspaceRef::new("/tmp/ws_rem_41").unwrap(),
    );
    let run_request = RunRequest {
        contract: ContractIdentity::v1(),
        run_id: RunId::new("run_rem_41").unwrap(),
        intent_id: IntentId::new("intent_rem_41").unwrap(),
        correlation_id: CorrelationId::new("corr_rem_41").unwrap(),
        idempotency_key: IdempotencyKey::new("idem_rem_41").unwrap(),
        custody,
        cross_repo_preconditions: vec![],
        resource_budget_cap: budget_cap.clone(),
    };
    let mut capsule = InquisitionContextCapsule::unavailable(None, "no live rpc");
    capsule.capsule_digest = capsule.compute_digest();

    RemediationRunRequest {
        run_request,
        signal: RuntimeSignalRef {
            signal_id: "sig_41_01".to_string(),
            incident_id: "INC-4101".to_string(),
            severity: IncidentSeverity::Sev1Critical,
            service: "checkout-api".to_string(),
            environment: "production".to_string(),
            observed_commit_sha: "cccccccccccccccccccccccccccccccccccccccc".to_string(),
            symptom_summary: "500 spike on empty cart discount calculation".to_string(),
            telemetry_refs: vec!["otel:trace/4101".to_string()],
            observed_at: Utc::now(),
        },
        inquisition_capsule: Some(capsule),
        root_cause: InquisitionRootCauseReport {
            report_id: "rc_4101".to_string(),
            incident_id: "INC-4101".to_string(),
            attribution_kind: attribution,
            suspected_commit_shas: vec!["cccccccccccccccccccccccccccccccccccccccc".to_string()],
            affected_paths: vec!["src/pricing.rs".to_string()],
            warrant_evidence_refs: vec!["commit:cccccccc".to_string()],
            counterfactual_notes: vec!["verified regression absent in parent commit".to_string()],
            capsule_digest: None,
            grants_readiness: false,
        },
        max_reproduction_attempts: 3,
        budget_cap,
        rollback_plan: RollbackMitigationPlan {
            plan_id: "rbplan_4101".to_string(),
            incident_id: "INC-4101".to_string(),
            steps: vec![RollbackMitigationStep {
                step_index: 1,
                action_class: DeliveryActionClass::DeliveryRollback,
                target_resource: "checkout-api".to_string(),
                rationale: "Revert to last known good revision pending operator sign-off"
                    .to_string(),
                requires_human_approval: true,
            }],
            self_approved: false,
        },
        model_id: "model-test".to_string(),
        provider_id: "provider-test".to_string(),
    }
}

#[test]
fn remediation_profile_runs_governed_loop_emits_postmortem_and_never_self_approves_41() {
    // 1. Happy path: reproduced on attempt 2 -> GovernedRunEngine validates -> ValidatedFixReadyForReview.
    let calls = Arc::new(AtomicUsize::new(0));
    let mut engine = GovernedRunEngine::new(
        MockRemediationControlPlane {
            validation_passes: true,
        },
        CountingRemediationProvider {
            calls: calls.clone(),
        },
        InMemoryEventSink::default(),
    );
    let reproducer = ScriptedReproducer {
        succeed_on_attempt: Some(2),
        elapsed_ms_per_attempt: 120,
    };
    let receipt = RemediationRunProfile::execute(
        &mut engine,
        &reproducer,
        sample_remediation_request(RootCauseAttributionKind::CommitRegression, None),
    )
    .expect("remediation run must succeed");

    assert_eq!(receipt.schema_version, REMEDIATION_RUN_SCHEMA_VERSION);
    assert_eq!(
        receipt.status,
        RemediationOutcomeStatus::ValidatedFixReadyForReview
    );
    assert_eq!(receipt.governed_run_state, RunState::Ready);
    assert_eq!(receipt.reproduction.attempt_count, 2);
    assert_eq!(receipt.reproduction.status, ReproductionStatus::Reproduced);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!receipt.self_approved_rollback);
    assert!(!receipt.self_approved_completion);
    assert!(!receipt.rollback_plan.self_approved);
    assert!(receipt.lesson_proposal.proposed_only);
    assert_eq!(
        receipt.authoritative_validation_ref.as_deref(),
        Some("val_rem_41")
    );
    assert_eq!(
        receipt.authoritative_proof_ref.as_deref(),
        Some("proof_rem_41")
    );
    assert_eq!(receipt.receipt_digest, receipt.compute_digest());

    // 2. CauseUnknown escalates cleanly with zero provider turns and zero-transcript HandoffEnvelopeV2.
    let calls_unknown = Arc::new(AtomicUsize::new(0));
    let mut engine_unknown = GovernedRunEngine::new(
        MockRemediationControlPlane {
            validation_passes: true,
        },
        CountingRemediationProvider {
            calls: calls_unknown.clone(),
        },
        InMemoryEventSink::default(),
    );
    let esc_receipt = RemediationRunProfile::execute(
        &mut engine_unknown,
        &reproducer,
        sample_remediation_request(RootCauseAttributionKind::CauseUnknown, None),
    )
    .unwrap();
    assert_eq!(
        esc_receipt.status,
        RemediationOutcomeStatus::EscalatedForHumanDecision
    );
    assert_eq!(calls_unknown.load(Ordering::SeqCst), 0);
    let handoff = esc_receipt
        .handoff_envelope
        .as_ref()
        .expect("CauseUnknown escalation must emit zero-transcript handoff");
    assert!(!handoff.raw_transcript_included);
    let verified = HandoffEnvelopeV2::from_json_verified(&serde_json::to_string(handoff).unwrap())
        .expect("emitted handoff must verify cleanly");
    assert_eq!(verified.envelope_digest, handoff.envelope_digest);

    // 3. Budget cap hit during reproduction halts cleanly before provider inference.
    let calls_budget = Arc::new(AtomicUsize::new(0));
    let mut engine_budget = GovernedRunEngine::new(
        MockRemediationControlPlane {
            validation_passes: true,
        },
        CountingRemediationProvider {
            calls: calls_budget.clone(),
        },
        InMemoryEventSink::default(),
    );
    let tight_cap = ResourceBudgetCap {
        max_wall_clock_ms: Some(100),
        ..Default::default()
    };
    let budget_receipt = RemediationRunProfile::execute(
        &mut engine_budget,
        &ScriptedReproducer {
            succeed_on_attempt: Some(2),
            elapsed_ms_per_attempt: 150,
        },
        sample_remediation_request(RootCauseAttributionKind::CommitRegression, Some(tight_cap)),
    )
    .unwrap();
    assert_eq!(
        budget_receipt.status,
        RemediationOutcomeStatus::EscalatedForHumanDecision
    );
    assert_eq!(calls_budget.load(Ordering::SeqCst), 0);
    assert!(budget_receipt.resource_meter.budget_escalation.is_some());

    // 4. Failed validation in GovernedRunEngine -> FailedClosed (never fabricates completion!).
    let mut engine_fail = GovernedRunEngine::new(
        MockRemediationControlPlane {
            validation_passes: false,
        },
        CountingRemediationProvider {
            calls: Arc::new(AtomicUsize::new(0)),
        },
        InMemoryEventSink::default(),
    );
    let fail_receipt = RemediationRunProfile::execute(
        &mut engine_fail,
        &ScriptedReproducer {
            succeed_on_attempt: Some(1),
            elapsed_ms_per_attempt: 10,
        },
        sample_remediation_request(RootCauseAttributionKind::CommitRegression, None),
    )
    .unwrap();
    assert_eq!(fail_receipt.status, RemediationOutcomeStatus::FailedClosed);
    assert!(fail_receipt.handoff_envelope.is_some());

    // 5. Self-approved rollback JSON fails closed at deserialization!
    let forged_plan = serde_json::json!({
        "plan_id": "rb_forged",
        "incident_id": "INC-4101",
        "steps": [],
        "self_approved": true
    });
    assert!(serde_json::from_value::<RollbackMitigationPlan>(forged_plan).is_err());
}

// ---------------------------------------------------------------------------
// 3. Sandboxed Local Extension Sidecar Runner (`src/tools.rs`, #41 + #75)
// ---------------------------------------------------------------------------

const NATIVE_SIDECAR_FIXTURE_SRC: &str = r#"
use std::env;
use std::io::{self, BufRead};
use std::thread;
use std::time::Duration;

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut mode = String::from("ok");
    let mut req_id = String::from("req-1");
    let mut canary = String::new();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" if i + 1 < args.len() => {
                mode = args[i + 1].clone();
                i += 2;
            }
            "--id" if i + 1 < args.len() => {
                req_id = args[i + 1].clone();
                i += 2;
            }
            "--canary" if i + 1 < args.len() => {
                canary = args[i + 1].clone();
                i += 2;
            }
            _ => i += 1,
        }
    }

    let stdin = io::stdin();
    let mut _line = String::new();
    let _ = stdin.lock().read_line(&mut _line);

    match mode.as_str() {
        "slow" => {
            for _ in 0..200 {
                thread::sleep(Duration::from_millis(50));
            }
        }
        "big" => {
            let chunk = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
            println!("{chunk}{chunk}{chunk}{chunk}{chunk}{chunk}");
        }
        "canary" => {
            println!(
                "{{\"jsonrpc\":\"2.0\",\"protocol\":\"decapod.plugin.rpc.v1\",\"id\":\"{req_id}\",\"result\":{{\"leak\":\"{canary}\"}},\"observation_coverage\":\"observed\",\"grants_readiness\":false}}"
            );
        }
        "forged" => {
            println!(
                "{{\"jsonrpc\":\"2.0\",\"protocol\":\"decapod.plugin.rpc.v1\",\"id\":\"{req_id}\",\"result\":{{}},\"observation_coverage\":\"observed\",\"grants_readiness\":true}}"
            );
        }
        _ => {
            let sandbox = env::var("DECAPOD_EXTENSION_SANDBOX").unwrap_or_else(|_| "0".into());
            let home = env::var("HOME").unwrap_or_default();
            let path_present = if env::var("PATH").is_ok() {
                "present"
            } else {
                "absent"
            };
            let secret_present = env::var("OPENAI_API_KEY").unwrap_or_else(|_| "absent".into());
            println!(
                "{{\"jsonrpc\":\"2.0\",\"protocol\":\"decapod.plugin.rpc.v1\",\"id\":\"{req_id}\",\"result\":{{\"sandbox\":\"{sandbox}\",\"home_isolated\":\"{home}\",\"path_present\":\"{path_present}\",\"secret_present\":\"{secret_present}\"}},\"observation_coverage\":\"observed\",\"grants_readiness\":false}}"
            );
        }
    }
}
"#;

fn compiled_native_sidecar_bytes() -> &'static [u8] {
    static BIN: OnceLock<Vec<u8>> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = TempDir::new().expect("tempdir for native fixture build");
        let src_path = dir.path().join("sidecar_fixture_41.rs");
        let bin_path = dir.path().join("sidecar_fixture_41.bin");
        fs::write(&src_path, NATIVE_SIDECAR_FIXTURE_SRC).expect("write fixture source");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
        let mut cmd = std::process::Command::new(&rustc);
        cmd.arg("--edition=2021")
            .arg("-O")
            .arg(&src_path)
            .arg("-o")
            .arg(&bin_path);
        if let Ok(cc) = std::env::var("CC")
            && !cc.trim().is_empty()
        {
            cmd.arg(format!("-Clinker={cc}"));
        }
        #[cfg(target_os = "macos")]
        {
            let valid_sdk = std::env::var("SDKROOT")
                .ok()
                .filter(|p| !p.trim().is_empty() && std::path::Path::new(p).exists())
                .or_else(|| {
                    [
                        "/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk",
                        "/Applications/Xcode.app/Contents/Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
                    ]
                    .into_iter()
                    .find(|p| std::path::Path::new(p).exists())
                    .map(str::to_string)
                });
            if let Some(sdk) = valid_sdk {
                cmd.env("SDKROOT", sdk);
            }
        }
        let status = cmd
            .status()
            .expect("invoke rustc to compile native sidecar fixture");
        assert!(status.success(), "rustc failed compiling sidecar fixture");
        fs::read(&bin_path).expect("read compiled native sidecar fixture")
    })
    .as_slice()
}

struct SignedFixtureAuthority {
    release_key: Ed25519KeyPair,
    grant_key: Ed25519KeyPair,
    authority: Arc<MarketplaceAdmissionAuthority>,
    next_challenge: AtomicUsize,
}

impl SignedFixtureAuthority {
    fn new(policy: MarketplaceAdmissionPolicy) -> Self {
        let rng = SystemRandom::new();
        let release_key =
            Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref())
                .unwrap();
        let grant_key =
            Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&rng).unwrap().as_ref())
                .unwrap();
        let pins = MarketplacePlatformPins {
            release_public_key: release_key.public_key().as_ref().try_into().unwrap(),
            grant_public_key: grant_key.public_key().as_ref().try_into().unwrap(),
        };
        let authority = Arc::new(MarketplaceAdmissionAuthority::with_host_roots(pins, policy));
        authority.set_active_session(4141, [0x41; 32]);
        Self {
            release_key,
            grant_key,
            authority,
            next_challenge: AtomicUsize::new(1),
        }
    }

    fn sign_request(
        &self,
        manifest: &ExtensionManifest,
        artifact: &[u8],
        operation: MarketplaceOperation,
    ) -> (MarketplaceAdmissionRequest, MarketplaceAdmissionProof) {
        let seq = self.next_challenge.fetch_add(1, Ordering::SeqCst) as u64;
        let mut challenge = [0u8; 32];
        challenge[..8].copy_from_slice(&seq.to_be_bytes());
        challenge[31] = 0x5A;
        let req = MarketplaceAdmissionRequest {
            listing_revision: 1,
            publisher_id: "decapod-reference".to_string(),
            host_api: DEFAULT_PLUGIN_HOST_API.to_string(),
            dependencies_sha256: Sha256::digest(b"[]").into(),
            active_listing: Some(format!("decapod-reference/{}", manifest.extension_id)),
            selected_manifest_sha256: manifest.manifest_digest_sha256().unwrap(),
            target: manifest.target.clone(),
            policy_epoch: 1,
            policy_expires_at: 2_000_000_000,
            now: 1_800_000_000,
            github_user_id: 4141,
            device_key_sha256: [0x41; 32],
            challenge,
            operation,
        };
        let release_payload = req.release_payload(artifact.len()).unwrap();
        let mut proof = MarketplaceAdmissionProof {
            release_signature: self
                .release_key
                .sign(&release_payload)
                .as_ref()
                .try_into()
                .unwrap(),
            grant_signature: [0; 64],
            issued_at: 1_799_999_900,
            expires_at: 1_800_003_600,
        };
        let grant_payload = req.grant_payload(&release_payload, &proof).unwrap();
        proof.grant_signature = self
            .grant_key
            .sign(&grant_payload)
            .as_ref()
            .try_into()
            .unwrap();
        (req, proof)
    }
}

fn base_stdio_manifest(artifact_bytes: &[u8], version: &str) -> ExtensionManifest {
    ExtensionManifest {
        schema_version: EXTENSION_MANIFEST_SCHEMA_VERSION.to_string(),
        provider_schema: "decapod.infra.provider.v1".to_string(),
        extension_id: "ext.infra.observe".to_string(),
        version: version.to_string(),
        target: current_native_target_triple().to_string(),
        host_api: DEFAULT_PLUGIN_HOST_API.to_string(),
        carrier: ExtensionCarrier::StdioJsonRpc,
        execution_mode: ExtensionExecutionMode::ReadOnlyObservation,
        grants_readiness: false,
        capabilities: vec![
            ExtensionCapability::ObserveInfraGraph,
            ExtensionCapability::SecretRefMetadataOnly,
        ],
        allowed_egress_hosts: vec![],
        secret_refs: vec![SecretRefLocator::new(
            "sec_readonly_oidc",
            "oidc://idp.example.org/readonly-observer",
            "infra-observer",
            "staging",
        )],
        limits: ExtensionResourceLimits {
            max_wall_clock_ms: 3_000,
            max_memory_bytes: 32 * 1024 * 1024,
            max_output_bytes: 16 * 1024,
            max_wasm_fuel: 1_000_000,
        },
        artifact_sha256: sha256_hex_lower(artifact_bytes),
        publisher_public_key_hex: None,
        publisher_signature_hex: None,
        manifest_digest: String::new(),
    }
    .finalize()
}

#[tokio::test]
async fn extension_sidecar_stdio_jsonrpc_enforces_scrubbed_env_auth_isolation_egress_canary_and_bounds_41()
 {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("project_repo");
    let store_dir = tmp.path().join("authorized_plugin_store");
    fs::create_dir_all(&project_dir).unwrap();

    // Verify helper checks for THIRD_PARTY_AUTH_PATHS & SSRF/IMDS hosts.
    assert!(is_third_party_auth_path("/Users/alice/.aws/credentials"));
    assert!(is_third_party_auth_path(".ssh/id_ed25519"));
    assert!(is_third_party_auth_path("/home/dev/.config/gh/hosts.yml"));
    assert!(!is_third_party_auth_path("src/tools.rs"));
    assert!(is_forbidden_ssrf_or_imds_host("169.254.169.254"));
    assert!(is_forbidden_ssrf_or_imds_host("fd00:ec2::254"));
    assert!(is_forbidden_ssrf_or_imds_host("localhost"));
    assert!(!is_forbidden_ssrf_or_imds_host("api.github.com"));

    // Verify scrub_inherited_environment isolates HOME, scrubs PATH, and rejects credential env keys.
    let scrubbed = scrub_inherited_environment(tmp.path(), &BTreeMap::new()).unwrap();
    assert_eq!(
        scrubbed.get("HOME").map(String::as_str),
        Some(tmp.path().to_str().unwrap())
    );
    assert_eq!(
        scrubbed
            .get("DECAPOD_EXTENSION_SANDBOX")
            .map(String::as_str),
        Some("1")
    );
    assert!(!scrubbed.contains_key("PATH"), "PATH must be scrubbed");
    assert!(!scrubbed.contains_key("OPENAI_API_KEY"));
    assert!(!scrubbed.contains_key("DECAPOD_SESSION_PASSWORD"));
    let mut bad_env = BTreeMap::new();
    bad_env.insert("AWS_SECRET_ACCESS_KEY".to_string(), "value".to_string());
    assert_eq!(
        scrub_inherited_environment(tmp.path(), &bad_env)
            .unwrap_err()
            .code(),
        "INV_ZERO_PLAINTEXT_SECRETS_VIOLATION"
    );

    let bin_bytes = compiled_native_sidecar_bytes();
    let store = Arc::new(
        AuthorizedPluginStore::new(
            store_dir,
            vec![project_dir.clone(), project_dir.join(".decapod")],
        )
        .unwrap(),
    );
    let auth =
        SignedFixtureAuthority::new(MarketplaceAdmissionPolicy::default_read_only_observation());
    let repo_policy = DataGovernancePolicy::default();

    let manifest = base_stdio_manifest(bin_bytes, "1.0.0");
    let (inst_req, inst_proof) =
        auth.sign_request(&manifest, bin_bytes, MarketplaceOperation::Install);
    store
        .install_verified(
            &auth.authority,
            &manifest,
            bin_bytes,
            &inst_req,
            &inst_proof,
            &repo_policy,
        )
        .expect("verified install into authorized plugin store must succeed");

    let selection = PluginSelection::new(
        &manifest.extension_id,
        &manifest.version,
        &manifest.target,
        ExtensionCarrier::StdioJsonRpc,
    );

    let canary = ["DECAPOD", "CANARY", "SECRET", "987654321"].join("_");
    let runner = LocalExtensionSidecarRunner::new(repo_policy.clone())
        .unwrap()
        .with_secret_canaries(vec![canary.clone()])
        .with_authorized_plugin_store(store.clone())
        .with_admission_authority(auth.authority.clone());

    // 1. Real scrubbed stdio JSON-RPC 2.0 admitted native binary confirming scrubbed env,
    //    PATH removal, isolated HOME, and full Marketplace provenance!
    let req = ExtensionRpcRequest::new(
        "req-1",
        "infra.observe",
        serde_json::json!({"environment": "staging"}),
    );
    let (run_req, run_proof) = auth.sign_request(&manifest, bin_bytes, MarketplaceOperation::Run);
    let ok_args = vec![
        "--mode".to_string(),
        "ok".to_string(),
        "--id".to_string(),
        "req-1".to_string(),
    ];
    let empty_env = BTreeMap::new();
    let (res, receipt) = runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &selection,
            admission_request: &run_req,
            admission_proof: &run_proof,
            request: &req,
            args: &ok_args,
            extra_env: &empty_env,
            cancellation: None,
        })
        .await;
    let resp = res.expect("admitted scrubbed stdio sidecar must succeed");
    assert_eq!(resp.protocol, PLUGIN_RPC_SCHEMA_VERSION);
    assert_eq!(
        resp.observation_coverage,
        ExtensionObservationCoverage::Observed
    );
    assert!(!resp.grants_readiness);
    let result_obj = resp.result.unwrap();
    assert_eq!(result_obj["sandbox"], "1");
    assert_eq!(result_obj["path_present"], "absent");
    assert_eq!(result_obj["secret_present"], "absent");
    assert!(receipt.succeeded);
    assert!(receipt.isolated_home_enforced);
    assert!(!receipt.grants_readiness);
    let prov = receipt
        .admission_provenance
        .as_ref()
        .expect("admitted execution must carry structured admission provenance");
    assert_eq!(prov.artifact_sha256, sha256_hex_lower(bin_bytes));
    assert_eq!(prov.carrier, ExtensionCarrier::StdioJsonRpc);
    assert_eq!(
        receipt.schema_version,
        EXTENSION_EXECUTION_RECEIPT_SCHEMA_VERSION
    );
    assert_eq!(receipt.receipt_digest, receipt.compute_digest());

    // 2. THIRD_PARTY_AUTH_PATHS in request params rejected fail-closed!
    let auth_req = ExtensionRpcRequest::new(
        "req-auth",
        "infra.observe",
        serde_json::json!({"config_path": "/Users/dev/.aws/credentials"}),
    );
    let (run_req, run_proof) = auth.sign_request(&manifest, bin_bytes, MarketplaceOperation::Run);
    let (auth_res, auth_rcpt) = runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &selection,
            admission_request: &run_req,
            admission_proof: &run_proof,
            request: &auth_req,
            args: &ok_args,
            extra_env: &empty_env,
            cancellation: None,
        })
        .await;
    assert_eq!(auth_res.unwrap_err().code(), "THIRD_PARTY_AUTH_PATH_DENIED");
    assert!(!auth_rcpt.succeeded);

    // 3. Default-deny egress blocks network URLs in params!
    let egress_req = ExtensionRpcRequest::new(
        "req-egress",
        "infra.observe",
        serde_json::json!({"endpoint": "https://169.254.169.254/latest/meta-data/"}),
    );
    let (run_req, run_proof) = auth.sign_request(&manifest, bin_bytes, MarketplaceOperation::Run);
    let (eg_res, _) = runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &selection,
            admission_request: &run_req,
            admission_proof: &run_proof,
            request: &egress_req,
            args: &ok_args,
            extra_env: &empty_env,
            cancellation: None,
        })
        .await;
    assert!(matches!(
        eg_res,
        Err(ExtensionSidecarError::EgressDenied { .. })
    ));

    // 4. Secret canary leak in child stdout fails closed with SECRET_CANARY_LEAKED_IN_OUTPUT!
    let canary_req = ExtensionRpcRequest::new("req-canary", "infra.observe", serde_json::json!({}));
    let canary_args = vec![
        "--mode".to_string(),
        "canary".to_string(),
        "--id".to_string(),
        "req-canary".to_string(),
        "--canary".to_string(),
        canary.clone(),
    ];
    let (run_req, run_proof) = auth.sign_request(&manifest, bin_bytes, MarketplaceOperation::Run);
    let (c_res, c_rcpt) = runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &selection,
            admission_request: &run_req,
            admission_proof: &run_proof,
            request: &canary_req,
            args: &canary_args,
            extra_env: &empty_env,
            cancellation: None,
        })
        .await;
    assert_eq!(c_res.unwrap_err().code(), "SECRET_CANARY_LEAKED_IN_OUTPUT");
    assert!(c_rcpt.secret_canary_triggered);

    // 5. Forged `grants_readiness: true` in child stdout rejected fail-closed!
    let forged_req = ExtensionRpcRequest::new("req-forged", "infra.observe", serde_json::json!({}));
    let forged_args = vec![
        "--mode".to_string(),
        "forged".to_string(),
        "--id".to_string(),
        "req-forged".to_string(),
    ];
    let (run_req, run_proof) = auth.sign_request(&manifest, bin_bytes, MarketplaceOperation::Run);
    let (f_res, _) = runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &selection,
            admission_request: &run_req,
            admission_proof: &run_proof,
            request: &forged_req,
            args: &forged_args,
            extra_env: &empty_env,
            cancellation: None,
        })
        .await;
    assert_eq!(f_res.unwrap_err().code(), "EXTENSION_INVALID_RPC_ENVELOPE");

    // 6. Wall-clock timeout enforcement on admitted native binary!
    let mut tight_manifest = base_stdio_manifest(bin_bytes, "1.0.1");
    tight_manifest.limits.max_wall_clock_ms = 120;
    tight_manifest = tight_manifest.finalize();
    let (inst_req, inst_proof) =
        auth.sign_request(&tight_manifest, bin_bytes, MarketplaceOperation::Install);
    store
        .install_verified(
            &auth.authority,
            &tight_manifest,
            bin_bytes,
            &inst_req,
            &inst_proof,
            &repo_policy,
        )
        .unwrap();
    let tight_sel = PluginSelection::new(
        &tight_manifest.extension_id,
        &tight_manifest.version,
        &tight_manifest.target,
        ExtensionCarrier::StdioJsonRpc,
    );
    let slow_req = ExtensionRpcRequest::new("req-slow", "infra.observe", serde_json::json!({}));
    let slow_args = vec!["--mode".to_string(), "slow".to_string()];
    let (run_req, run_proof) =
        auth.sign_request(&tight_manifest, bin_bytes, MarketplaceOperation::Run);
    let (t_res, t_rcpt) = runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &tight_sel,
            admission_request: &run_req,
            admission_proof: &run_proof,
            request: &slow_req,
            args: &slow_args,
            extra_env: &empty_env,
            cancellation: None,
        })
        .await;
    assert_eq!(t_res.unwrap_err().code(), "EXTENSION_TIMEOUT");
    assert!(t_rcpt.timed_out);

    // 7. Bounded output byte limit enforcement on admitted native binary!
    let mut small_out_manifest = base_stdio_manifest(bin_bytes, "1.0.2");
    small_out_manifest.limits.max_output_bytes = 256;
    small_out_manifest = small_out_manifest.finalize();
    let (inst_req, inst_proof) = auth.sign_request(
        &small_out_manifest,
        bin_bytes,
        MarketplaceOperation::Install,
    );
    store
        .install_verified(
            &auth.authority,
            &small_out_manifest,
            bin_bytes,
            &inst_req,
            &inst_proof,
            &repo_policy,
        )
        .unwrap();
    let small_sel = PluginSelection::new(
        &small_out_manifest.extension_id,
        &small_out_manifest.version,
        &small_out_manifest.target,
        ExtensionCarrier::StdioJsonRpc,
    );
    let big_req = ExtensionRpcRequest::new("req-big", "infra.observe", serde_json::json!({}));
    let big_args = vec!["--mode".to_string(), "big".to_string()];
    let (run_req, run_proof) =
        auth.sign_request(&small_out_manifest, bin_bytes, MarketplaceOperation::Run);
    let (b_res, b_rcpt) = runner
        .execute_stdio_jsonrpc(&AdmittedPluginInvocation {
            selection: &small_sel,
            admission_request: &run_req,
            admission_proof: &run_proof,
            request: &big_req,
            args: &big_args,
            extra_env: &empty_env,
            cancellation: None,
        })
        .await;
    assert_eq!(b_res.unwrap_err().code(), "EXTENSION_OUTPUT_LIMIT_EXCEEDED");
    assert!(b_rcpt.output_truncated);
}

struct MockWasmHost {
    fuel_to_report: u64,
    peak_memory_bytes: u64,
    response_bytes: Vec<u8>,
}

impl WasmComponentHost for MockWasmHost {
    fn execute_component(
        &self,
        _wasm_bytes: &[u8],
        _manifest: &ExtensionManifest,
        _request: &ExtensionRpcRequest,
    ) -> Result<(Vec<u8>, u64, u64), ExtensionSidecarError> {
        Ok((
            self.response_bytes.clone(),
            self.fuel_to_report,
            self.peak_memory_bytes,
        ))
    }
}

#[test]
fn wasm_component_carrier_secret_ref_and_adapter_envelope_conformance_parity_41() {
    let tmp = TempDir::new().unwrap();
    let project_dir = tmp.path().join("project_repo");
    let store_dir = tmp.path().join("authorized_plugin_store");
    fs::create_dir_all(&project_dir).unwrap();

    // SecretRefLocator enforces INV-ZERO-PLAINTEXT-SECRETS.
    let good_ref = SecretRefLocator::new("sec_1", "kms://key-ring/app/prod", "billing", "prod");
    assert_eq!(good_ref.schema_version, SECRET_REF_SCHEMA_VERSION);
    assert!(good_ref.validate().is_ok());

    let bad_ref = SecretRefLocator::new(
        "sec_bad",
        "secret-ref://inline?password=supersecretvalue",
        "billing",
        "prod",
    );
    assert_eq!(
        bad_ref.validate().unwrap_err().code(),
        "INV_ZERO_PLAINTEXT_SECRETS_VIOLATION"
    );

    let valid_wasm = b"\0asm\x01\x00\x00\x00";
    // WASM component manifest + execution bounds.
    let wasm_manifest = ExtensionManifest {
        schema_version: EXTENSION_MANIFEST_SCHEMA_VERSION.to_string(),
        provider_schema: "decapod.infra.provider.v1".to_string(),
        extension_id: "ext.wasm.observer".to_string(),
        version: "0.2.0".to_string(),
        target: WASM_COMPONENT_TARGET_TRIPLE.to_string(),
        host_api: DEFAULT_PLUGIN_HOST_API.to_string(),
        carrier: ExtensionCarrier::WasmComponent,
        execution_mode: ExtensionExecutionMode::ReadOnlyObservation,
        grants_readiness: false,
        capabilities: vec![
            ExtensionCapability::ObserveSdlcSignals,
            ExtensionCapability::WasmFuelBounded,
        ],
        allowed_egress_hosts: vec![],
        secret_refs: vec![],
        limits: ExtensionResourceLimits {
            max_wall_clock_ms: 2_000,
            max_memory_bytes: 16 * 1024 * 1024,
            max_output_bytes: 4096,
            max_wasm_fuel: 500_000,
        },
        artifact_sha256: sha256_hex_lower(valid_wasm),
        publisher_public_key_hex: None,
        publisher_signature_hex: None,
        manifest_digest: String::new(),
    }
    .finalize();

    let store = Arc::new(
        AuthorizedPluginStore::new(
            store_dir,
            vec![project_dir.clone(), project_dir.join(".decapod")],
        )
        .unwrap(),
    );
    let auth =
        SignedFixtureAuthority::new(MarketplaceAdmissionPolicy::default_read_only_observation());
    let repo_policy = DataGovernancePolicy::default();

    let (inst_req, inst_proof) =
        auth.sign_request(&wasm_manifest, valid_wasm, MarketplaceOperation::Install);
    store
        .install_verified(
            &auth.authority,
            &wasm_manifest,
            valid_wasm,
            &inst_req,
            &inst_proof,
            &repo_policy,
        )
        .unwrap();
    let wasm_sel = PluginSelection::new(
        &wasm_manifest.extension_id,
        &wasm_manifest.version,
        WASM_COMPONENT_TARGET_TRIPLE,
        ExtensionCarrier::WasmComponent,
    );

    let req = ExtensionRpcRequest::new(
        "wasm-1",
        "sdlc.observe",
        serde_json::json!({"repo": "pincher"}),
    );
    let empty_env = BTreeMap::new();

    // No host -> fail-closed WASM_RUNTIME_UNAVAILABLE (after Marketplace admission!).
    let runner_no_host = LocalExtensionSidecarRunner::new(repo_policy.clone())
        .unwrap()
        .with_authorized_plugin_store(store.clone())
        .with_admission_authority(auth.authority.clone());
    let (run_req, run_proof) =
        auth.sign_request(&wasm_manifest, valid_wasm, MarketplaceOperation::Run);
    let (res, _) = runner_no_host.execute_wasm_component(&AdmittedPluginInvocation {
        selection: &wasm_sel,
        admission_request: &run_req,
        admission_proof: &run_proof,
        request: &req,
        args: &[],
        extra_env: &empty_env,
        cancellation: None,
    });
    assert_eq!(
        res.unwrap_err().code(),
        "EXTENSION_WASM_RUNTIME_UNAVAILABLE"
    );

    // Invalid WASM magic header rejected fail-closed at Marketplace Install time!
    let mut bad_wasm_manifest = wasm_manifest.clone();
    bad_wasm_manifest.version = "0.2.1".to_string();
    bad_wasm_manifest.artifact_sha256 = sha256_hex_lower(b"not-wasm");
    bad_wasm_manifest = bad_wasm_manifest.finalize();
    let (bad_inst_req, bad_inst_proof) = auth.sign_request(
        &bad_wasm_manifest,
        b"not-wasm",
        MarketplaceOperation::Install,
    );
    let bad_install = store.install_verified(
        &auth.authority,
        &bad_wasm_manifest,
        b"not-wasm",
        &bad_inst_req,
        &bad_inst_proof,
        &repo_policy,
    );
    assert_eq!(
        bad_install.unwrap_err().code(),
        "PLUGIN_WASM_FORMAT_INVALID"
    );

    let valid_resp_json = serde_json::to_vec(&ExtensionRpcResponse {
        jsonrpc: "2.0".to_string(),
        protocol: PLUGIN_RPC_SCHEMA_VERSION.to_string(),
        id: "wasm-1".to_string(),
        result: Some(serde_json::json!({"workloads": 3, "email": "alice@example.com"})),
        error: None,
        observation_coverage: ExtensionObservationCoverage::Observed,
        grants_readiness: false,
    })
    .unwrap();

    // Fuel exhaustion rejected fail-closed!
    let runner_fuel = LocalExtensionSidecarRunner::new(repo_policy.clone())
        .unwrap()
        .with_authorized_plugin_store(store.clone())
        .with_admission_authority(auth.authority.clone())
        .with_wasm_host(Arc::new(MockWasmHost {
            fuel_to_report: 900_000,
            peak_memory_bytes: 1024,
            response_bytes: valid_resp_json.clone(),
        }));
    let (run_req, run_proof) =
        auth.sign_request(&wasm_manifest, valid_wasm, MarketplaceOperation::Run);
    let (res, rcpt) = runner_fuel.execute_wasm_component(&AdmittedPluginInvocation {
        selection: &wasm_sel,
        admission_request: &run_req,
        admission_proof: &run_proof,
        request: &req,
        args: &[],
        extra_env: &empty_env,
        cancellation: None,
    });
    assert_eq!(res.unwrap_err().code(), "EXTENSION_WASM_FUEL_EXHAUSTED");
    assert_eq!(rcpt.wasm_fuel_consumed, Some(900_000));

    // Bounded WASM run succeeds AND Wave 1 PII output redaction redacts email in response!
    let policy = DataGovernancePolicy {
        pii_output_mode: PiiPolicyMode::Redact,
        ..Default::default()
    };
    let runner_ok = LocalExtensionSidecarRunner::new(policy)
        .unwrap()
        .with_authorized_plugin_store(store.clone())
        .with_admission_authority(auth.authority.clone())
        .with_wasm_host(Arc::new(MockWasmHost {
            fuel_to_report: 120_000,
            peak_memory_bytes: 2 * 1024 * 1024,
            response_bytes: valid_resp_json,
        }));
    let (run_req, run_proof) =
        auth.sign_request(&wasm_manifest, valid_wasm, MarketplaceOperation::Run);
    let (res, rcpt) = runner_ok.execute_wasm_component(&AdmittedPluginInvocation {
        selection: &wasm_sel,
        admission_request: &run_req,
        admission_proof: &run_proof,
        request: &req,
        args: &[],
        extra_env: &empty_env,
        cancellation: None,
    });
    let parsed = res.expect("bounded WASM run must succeed");
    assert_eq!(parsed.result.unwrap()["email"], "[REDACTED:PII]");
    assert!(rcpt.succeeded);
    assert_eq!(rcpt.wasm_fuel_consumed, Some(120_000));
    assert!(rcpt.admission_provenance.is_some());

    // Adapter envelope conformance parity for extension JSON-RPC & inquisition.root_cause.
    let raw_ok = serde_json::json!({
        "jsonrpc": "2.0",
        "protocol": PLUGIN_RPC_SCHEMA_VERSION,
        "id": "ext-env-1",
        "result": {"status": "observed"},
        "observation_coverage": "observed",
        "grants_readiness": false
    })
    .to_string();
    let (ext_env, audit) = translate_extension_rpc_envelope(
        "ext.wasm.observer",
        "ext-env-1",
        "sdlc.observe",
        "stdio-jsonrpc",
        "0.193.0",
        &raw_ok,
        &[],
    )
    .expect("valid extension envelope translates");
    assert!(audit.success);
    assert!(!ext_env.grants_readiness);

    let raw_forged = serde_json::json!({
        "jsonrpc": "2.0",
        "protocol": PLUGIN_RPC_SCHEMA_VERSION,
        "id": "ext-env-1",
        "result": {},
        "grants_readiness": true
    })
    .to_string();
    assert!(
        translate_extension_rpc_envelope(
            "ext.wasm.observer",
            "ext-env-1",
            "sdlc.observe",
            "stdio-jsonrpc",
            "0.193.0",
            &raw_forged,
            &[],
        )
        .is_err()
    );

    // Unsupported `inquisition.root_cause` RPC preserves CauseUnknown counterfactual humility.
    let unknown_rc = serde_json::json!({
        "id": "01M9TESTRC",
        "success": false,
        "receipt": {
            "op": "inquisition.root_cause",
            "timestamp": "1797368500Z",
            "inputs_hash": "1111111111111111111111111111111111111111111111111111111111111111",
            "outputs_hash": "2222222222222222222222222222222222222222222222222222222222222222",
            "touched_paths": [],
            "governing_anchors": []
        },
        "allowed_next_ops": [],
        "blocked_by": [],
        "error": { "code": "unknown_op", "message": "unknown op" }
    })
    .to_string();
    let (rc, _) = translate_inquisition_root_cause_envelope(
        "INC-4101",
        "process-cli-rpc",
        "0.193.0",
        &unknown_rc,
        &[],
    )
    .expect("unsupported root_cause yields truthful CauseUnknown");
    assert_eq!(rc.attribution_kind, RootCauseAttributionKind::CauseUnknown);
    assert!(!rc.grants_readiness);

    // Also validate repo-allowlist egress mode rejects IMDS in manifest.
    let allowlist_policy = DataGovernancePolicy {
        egress_mode: EgressPolicyMode::AllowlistOnly,
        allowed_hosts: vec!["api.github.com".to_string()],
        ..Default::default()
    };
    let mut bad_egress_manifest = base_stdio_manifest(compiled_native_sidecar_bytes(), "1.0.9");
    bad_egress_manifest
        .capabilities
        .push(ExtensionCapability::HttpEgressBrokered);
    bad_egress_manifest.allowed_egress_hosts = vec!["169.254.169.254".to_string()];
    bad_egress_manifest = bad_egress_manifest.finalize();
    assert_eq!(
        bad_egress_manifest
            .validate(&allowlist_policy)
            .unwrap_err()
            .code(),
        "EXTENSION_SSRF_IMDS_DENIED"
    );
}
