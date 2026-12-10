//! Adapter envelope conformance, negative-control, and live native-vs-process
//! parity tests for DecapodLabs/pincher#7.
//!
//! Proves:
//! 1. Every [`DecapodControlPlane`] port method has versioned positive and
//!    negative envelope fixtures (`fixtures/decapod_envelopes_v0_180_4/`).
//! 2. Receipts, `allowed_next_ops`, `blocked_by`, `interlock`, `advisory`,
//!    `attestation`, and `error` fields are retained without semantic loss or
//!    credential leakage.
//! 3. Unsupported, `unknown_op`, incompatible-version, and malformed responses
//!    return typed [`DecapodPortError::Incomplete`].
//! 4. [`GovernedRunEngine`] invokes ZERO provider calls (`provider_calls == 0`)
//!    when custody, context, interlock, or approval gates fail.
//! 5. Live released external `decapod` binary (`ProcessDecapodAdapter`) and
//!    compiled-in `decapod_kernel` (`NativeDecapodAdapter`) reach equivalent
//!    mutating lifecycle, denial, DRAFT-plan block, and canonical proof
//!    outcomes without native fallback.

use chrono::{TimeZone, Utc};
use decapod_kernel::core::{
    validate::{ValidationCiPrediction, ValidationReport, build_validation_receipt},
    validation_epoch::ValidationEpochMetadata,
};
use pincher::{
    ADAPTER_ENVELOPE_SCHEMA_VERSION, ApprovalStatus, BlockedReason, CorrelationId, CustodyBinding,
    CustodyEvidence, CustodyFailure, CustodyReceiptRef, DecapodPortError,
    EnvelopeCompatibilityMatrix, GovernanceKernel, GovernedInferenceRequest, GovernedRunEngine,
    IdempotencyKey, InMemoryEventSink, IntentId, InterlockDecision, NativeDecapodAdapter,
    ProcessDecapodAdapter, ProviderError, ProviderProposal, ProviderProposalRef, ProviderTurn,
    RepositoryRef, RunId, RunOutcome, RunRequest, SessionRef, TaskRef, ValidationEvidence,
    ValidationEvidenceRef, VersionedEnvelopeSuite, WorkUnitRef, WorkspaceRef,
    is_unsupported_rpc_error, parse_rpc_envelope, translate_approval_envelopes,
    translate_context_envelope, translate_custody_envelopes, translate_interlock_envelope,
    translate_proof_readback, translate_unsupported_or_error, translate_validate_envelope,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tempfile::TempDir;

const FIXTURE_DIR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/fixtures/decapod_envelopes_v0_180_4"
);

fn load_suite(name: &str) -> VersionedEnvelopeSuite {
    let path = Path::new(FIXTURE_DIR).join(name);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()));
    let suite: VersionedEnvelopeSuite = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse fixture {}: {e}", path.display()));
    assert_eq!(suite.schema_version, ADAPTER_ENVELOPE_SCHEMA_VERSION);
    assert!(!suite.decapod_version.trim().is_empty());
    assert!(!suite.cases.is_empty());
    suite
}

fn sample_binding(task_id: &str, repo: &str, workspace: &str) -> CustodyBinding {
    CustodyBinding::complete(
        SessionRef::new("sess_01m9test").unwrap(),
        TaskRef::new(task_id).unwrap(),
        WorkUnitRef::new(format!("wu_{task_id}")).unwrap(),
        RepositoryRef::new(repo).unwrap(),
        WorkspaceRef::new(workspace).unwrap(),
    )
}

fn sample_custody(task_id: &str) -> CustodyEvidence {
    CustodyEvidence {
        session: SessionRef::new("sess_01m9test").unwrap(),
        task: TaskRef::new(task_id).unwrap(),
        work_unit: WorkUnitRef::new(format!("wu_{task_id}")).unwrap(),
        repository: RepositoryRef::new("/repo").unwrap(),
        workspace: WorkspaceRef::new("/repo/.decapod/workspaces/wt-1").unwrap(),
        receipt: CustodyReceiptRef::new(format!("decapod_custody_{task_id}_gen1_abcd1234"))
            .unwrap(),
        workspace_allowed: true,
    }
}

fn build_signed_receipt(git_revision: &str) -> decapod_kernel::core::validate::ValidationReceipt {
    let report = ValidationReport {
        status: "ok".to_string(),
        validation_epoch: ValidationEpochMetadata {
            schema_version: "1.0.0".to_string(),
            epoch_id: "ve_01m9test".to_string(),
            evaluator_identity: "decapod-0.180.4".to_string(),
            evaluator_set_hash: "sha256:evalset".to_string(),
            constitution_version: "0.180.4".to_string(),
            constitution_hash: "sha256:const".to_string(),
            validation_profile: "workbranch".to_string(),
            validation_profile_hash: "sha256:prof".to_string(),
            proof_rubric: "default".to_string(),
            proof_rubric_hash: "sha256:rubric".to_string(),
            generated_specs_manifest_hash: "sha256:manifest".to_string(),
            generated_specs_fingerprint: "fp_01m9test".to_string(),
            material_hashes: Default::default(),
        },
        elapsed_ms: 120,
        pass_count: 42,
        fail_count: 0,
        warn_count: 0,
        skip_count: 0,
        note_count: 0,
        advisory_count: 0,
        human_authorization_required: false,
        failures: Vec::new(),
        warnings: Vec::new(),
        notes: Vec::new(),
        advisories: Vec::new(),
        drift_findings: Vec::new(),
        temporary_artifacts_cleaned: 0,
        gate_timings: Vec::new(),
        parallelism: 1,
        ci_prediction: ValidationCiPrediction {
            result: "pass".to_string(),
            confidence: "high".to_string(),
            reasons: Vec::new(),
            recommendations: Vec::new(),
        },
    };
    build_validation_receipt(
        &report,
        git_revision.to_string(),
        "fp_01m9test".to_string(),
        None,
    )
    .expect("build signed ValidationReceipt")
}

struct CountingProvider {
    calls: Arc<AtomicUsize>,
}

impl CountingProvider {
    fn new() -> (Self, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                calls: Arc::clone(&calls),
            },
            calls,
        )
    }
}

impl ProviderTurn for CountingProvider {
    fn infer(&self, _request: GovernedInferenceRequest) -> Result<ProviderProposal, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ProviderProposal {
            reference: ProviderProposalRef::new("prop_01m9test").unwrap(),
            output_digest: "sha256:testproposal".to_string(),
        })
    }
}

fn sample_run_request(run_id: &str, binding: CustodyBinding) -> RunRequest {
    RunRequest::v1(
        RunId::new(run_id).unwrap(),
        IntentId::new("intent_fix_app_txt").unwrap(),
        CorrelationId::new(format!("corr_{run_id}")).unwrap(),
        IdempotencyKey::new(format!("idem_{run_id}")).unwrap(),
        binding,
    )
}

#[test]
fn compatibility_matrix_covers_all_six_control_plane_methods() {
    let matrix = EnvelopeCompatibilityMatrix::current();
    assert_eq!(matrix.schema_version, ADAPTER_ENVELOPE_SCHEMA_VERSION);
    assert_eq!(matrix.unsupported_op_behavior, "fail_closed_incomplete");
    let methods: Vec<&str> = matrix
        .port_methods
        .iter()
        .map(|m| m.port_method.as_str())
        .collect();
    assert_eq!(
        methods,
        vec![
            "validate_custody",
            "resolve_context",
            "evaluate_interlocks",
            "approval_status",
            "validate",
            "obtain_proof",
        ]
    );
}

#[test]
fn versioned_fixture_suite_validate_custody() {
    let suite = load_suite("validate_custody.json");
    assert_eq!(suite.port_method, "validate_custody");
    let now = Utc.with_ymd_and_hms(2026, 12, 10, 12, 0, 0).unwrap();

    for case in &suite.cases {
        let actor = case.envelopes["actor"].as_str().unwrap();
        let task_id = case.envelopes["task_id"].as_str().unwrap();
        let binding = sample_binding(task_id, "/repo", "/repo/.decapod/workspaces/wt-1");
        let todo_raw =
            if let Some(raw) = case.envelopes.get("todo_get_raw").and_then(|v| v.as_str()) {
                raw.to_string()
            } else {
                serde_json::to_string(&case.envelopes["todo_get"]).unwrap()
            };
        let ws_raw = case
            .envelopes
            .get("workspace_status")
            .filter(|v| !v.is_null())
            .map(|v| serde_json::to_string(v).unwrap());

        let result = translate_custody_envelopes(
            &binding,
            actor,
            "process-cli-rpc",
            &suite.decapod_version,
            &todo_raw,
            ws_raw.as_deref(),
            now,
            &[],
        );

        match case.expected_outcome.as_str() {
            "ok" => {
                let (custody, audit) = result.expect("ok custody fixture");
                assert!(custody.workspace_allowed, "case {}", case.case_name);
                assert!(audit.success);
                let receipt = audit.receipt.expect("workspace.status receipt preserved");
                assert_eq!(receipt.op, "workspace.status");
                assert!(!receipt.outputs_hash.is_empty());
                assert_eq!(audit.allowed_next_ops.len(), 2);
                assert_eq!(audit.allowed_next_ops[0].op, "todo.list");
            }
            "workspace_disallowed" => {
                let (custody, audit) = result.expect("protected branch returns disallowed custody");
                assert!(!custody.workspace_allowed, "case {}", case.case_name);
                assert_eq!(audit.blocked_by.len(), 1);
                assert_eq!(audit.allowed_next_ops.len(), 1);
                assert_eq!(audit.allowed_next_ops[0].op, "workspace.ensure");
                assert_eq!(
                    audit.allowed_next_ops[0].required_params,
                    vec!["branch".to_string()]
                );
            }
            "custody_rejected" => {
                let err = result.unwrap_err();
                assert!(
                    matches!(
                        err,
                        DecapodPortError::CustodyRejected {
                            reason: CustodyFailure::Rejected { .. }
                        }
                    ),
                    "case {} expected CustodyRejected, got {:?}",
                    case.case_name,
                    err
                );
            }
            "incomplete" => {
                let err = result.unwrap_err();
                assert!(
                    matches!(err, DecapodPortError::Incomplete { .. }),
                    "case {} expected Incomplete, got {:?}",
                    case.case_name,
                    err
                );
            }
            other => panic!("unexpected expected_outcome `{other}`"),
        }
    }
}

#[test]
fn versioned_fixture_suite_resolve_context() {
    let suite = load_suite("resolve_context.json");
    assert_eq!(suite.port_method, "resolve_context");
    let custody = sample_custody("code_01m9ge2bwt3we73c");

    for case in &suite.cases {
        let raw = serde_json::to_string(&case.envelopes["context_resolve"]).unwrap();
        let res = translate_context_envelope(
            &custody,
            "process-cli-rpc",
            &suite.decapod_version,
            &raw,
            &[],
        );
        match case.expected_outcome.as_str() {
            "ok" => {
                let (ctx, audit) = res.expect("ok context fixture");
                assert!(ctx.resolved);
                assert!(
                    ctx.reference
                        .as_str()
                        .starts_with("decapod:context:code_01m9ge2bwt3we73c:2222222222222222"),
                    "context ref must be anchored to receipt outputs_hash: {}",
                    ctx.reference
                );
                assert_eq!(audit.receipt.as_ref().unwrap().op, "context.resolve");
                assert_eq!(audit.allowed_next_ops.len(), 2);
                assert_eq!(audit.allowed_next_ops[1].op, "validate.run");
            }
            "context_unavailable" => {
                assert!(
                    matches!(res, Err(DecapodPortError::ContextUnavailable { .. })),
                    "case {} expected ContextUnavailable, got {:?}",
                    case.case_name,
                    res
                );
            }
            "incomplete" => {
                assert!(
                    matches!(res, Err(DecapodPortError::Incomplete { .. })),
                    "case {} expected Incomplete, got {:?}",
                    case.case_name,
                    res
                );
            }
            other => panic!("unexpected expected_outcome `{other}`"),
        }
    }
}

#[test]
fn versioned_fixture_suite_evaluate_interlocks() {
    let suite = load_suite("evaluate_interlocks.json");
    assert_eq!(suite.port_method, "evaluate_interlocks");
    let custody = sample_custody("code_01m9ge2bwt3we73c");

    for case in &suite.cases {
        let raw = serde_json::to_string(&case.envelopes["assurance_evaluate"]).unwrap();
        let res = translate_interlock_envelope(
            &custody,
            "process-cli-rpc",
            &suite.decapod_version,
            &raw,
            &[],
        );
        match case.expected_outcome.as_str() {
            "allow" => {
                let (decision, audit) = res.expect("allow interlock fixture");
                match decision {
                    InterlockDecision::Allow { advisory } => {
                        let adv = advisory.expect("advisory must be preserved");
                        assert_eq!(
                            adv.reference.as_ref().unwrap().as_str(),
                            "decapod:attestation:att_01m9geeenj123456"
                        );
                    }
                    other => panic!("expected Allow, got {other:?}"),
                }
                assert!(audit.advisory.is_some());
                assert!(audit.attestation.is_some());
                assert_eq!(audit.allowed_next_ops[0].op, "assurance.evaluate");
            }
            "block" => {
                let (decision, audit) = res.expect("block interlock fixture");
                match decision {
                    InterlockDecision::Block {
                        reference,
                        remediation,
                    } => {
                        assert!(!reference.as_str().is_empty());
                        assert!(!remediation.action.is_empty());
                        if case.case_name == "block_workspace_required" {
                            assert!(reference.as_str().contains("workspace_required"));
                            assert!(remediation.action.contains("workspace.ensure"));
                            assert_eq!(
                                audit.interlock.as_ref().unwrap().code,
                                "workspace_required"
                            );
                        } else if case.case_name == "block_store_boundary_violation" {
                            assert!(reference.as_str().contains("store_boundary_violation"));
                        } else if case.case_name == "block_via_blocked_by" {
                            assert!(reference.as_str().contains("missing_proof"));
                            assert_eq!(audit.blocked_by.len(), 1);
                        }
                    }
                    other => panic!("case {} expected Block, got {other:?}", case.case_name),
                }
                assert!(!audit.allowed_next_ops.is_empty());
            }
            "incomplete" => {
                assert!(
                    matches!(res, Err(DecapodPortError::Incomplete { .. })),
                    "case {} expected Incomplete, got {:?}",
                    case.case_name,
                    res
                );
            }
            other => panic!("unexpected expected_outcome `{other}`"),
        }
    }
}

#[test]
fn versioned_fixture_suite_approval_status() {
    let suite = load_suite("approval_status.json");
    assert_eq!(suite.port_method, "approval_status");
    let custody = sample_custody("code_01m9ge2bwt3we73c");

    for case in &suite.cases {
        let grant_raw = serde_json::to_string(&case.envelopes["grant_explain"]).unwrap();
        let plan_raw = case
            .envelopes
            .get("plan_status")
            .filter(|v| !v.is_null())
            .map(|v| serde_json::to_string(v).unwrap());

        let res = translate_approval_envelopes(
            &custody,
            "process-cli-rpc",
            &suite.decapod_version,
            &grant_raw,
            plan_raw.as_deref(),
            &[],
        );

        match case.expected_outcome.as_str() {
            "not_required" => {
                let (status, audit) = res.expect("not_required approval fixture");
                assert_eq!(status, ApprovalStatus::NotRequired);
                assert_eq!(audit.receipt.as_ref().unwrap().op, "policy.grant.explain");
            }
            "granted" => {
                let (status, _audit) = res.expect("granted approval fixture");
                match status {
                    ApprovalStatus::Granted { evidence } => {
                        assert!(evidence.reference.as_str().contains("appr_01m9scopedgrant"));
                    }
                    other => panic!("expected Granted, got {other:?}"),
                }
            }
            "pending" => {
                let (status, _audit) = res.expect("pending approval fixture");
                assert!(
                    matches!(status, ApprovalStatus::Pending { .. }),
                    "case {} expected Pending, got {:?}",
                    case.case_name,
                    status
                );
            }
            "denied" => {
                let (status, _audit) = res.expect("denied approval fixture");
                assert!(
                    matches!(status, ApprovalStatus::Denied { .. }),
                    "case {} expected Denied, got {:?}",
                    case.case_name,
                    status
                );
            }
            "incomplete" => {
                assert!(
                    matches!(res, Err(DecapodPortError::Incomplete { .. })),
                    "case {} expected Incomplete, got {:?}",
                    case.case_name,
                    res
                );
            }
            other => panic!("unexpected expected_outcome `{other}`"),
        }
    }
}

#[test]
fn versioned_fixture_suite_validate_and_obtain_proof() {
    let val_suite = load_suite("validate.json");
    assert_eq!(val_suite.port_method, "validate");
    let custody = sample_custody("code_01m9ge2bwt3we73c");
    let signed_receipt = build_signed_receipt("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");

    for case in &val_suite.cases {
        let raw = serde_json::to_string(&case.envelopes["validate_cli"]).unwrap();
        let receipt_arg = if case.case_name == "pass_with_verified_receipt" {
            Some(&signed_receipt)
        } else {
            None
        };
        let res = translate_validate_envelope(
            &custody,
            "process-cli-rpc",
            &val_suite.decapod_version,
            &raw,
            receipt_arg,
            &[],
        );
        match case.expected_outcome.as_str() {
            "passed" => {
                let (ev, audit) = res.expect("passing validate fixture");
                assert!(ev.passed);
                assert!(ev.reference.as_str().contains(&signed_receipt.receipt_hash));
                assert!(audit.success);
                assert!(audit.receipt.is_some());
            }
            "failed" => {
                let (ev, audit) = res.expect("failing validate fixture");
                assert!(!ev.passed, "case {} must not pass", case.case_name);
                assert!(!audit.success);
                assert_eq!(audit.allowed_next_ops[0].op, "validate.run");
                if case.case_name == "fail_with_failures_and_human_auth" {
                    assert_eq!(
                        audit.error.as_ref().unwrap().code,
                        "human_authorization_required"
                    );
                }
            }
            "incomplete" => {
                assert!(
                    matches!(res, Err(DecapodPortError::Incomplete { .. })),
                    "case {} expected Incomplete, got {:?}",
                    case.case_name,
                    res
                );
            }
            other => panic!("unexpected expected_outcome `{other}`"),
        }
    }

    let proof_suite = load_suite("obtain_proof.json");
    assert_eq!(proof_suite.port_method, "obtain_proof");
    for case in &proof_suite.cases {
        let val_passed = case.envelopes["validation_passed"].as_bool().unwrap();
        let receipt_rev = case.envelopes["receipt_git_revision"].as_str().unwrap();
        let head_sha = case.envelopes["current_head_sha"].as_str().unwrap();
        let dirty: Vec<String> = case.envelopes["dirty_files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let omit = case.envelopes["omit_receipt"].as_bool().unwrap();
        let tamper = case.envelopes["tamper_receipt_hash"].as_bool().unwrap();

        let mut receipt = build_signed_receipt(receipt_rev);
        if tamper {
            receipt.receipt_hash = "0".repeat(64);
        }
        let val_ev = ValidationEvidence {
            reference: ValidationEvidenceRef::new(format!(
                "decapod:validation:{}",
                receipt.receipt_hash
            ))
            .unwrap(),
            passed: val_passed,
        };
        let res = translate_proof_readback(
            &custody,
            &val_ev,
            "process-cli-rpc",
            &proof_suite.decapod_version,
            if omit { None } else { Some(&receipt) },
            head_sha,
            &dirty,
        );
        match case.expected_outcome.as_str() {
            "backed" => {
                let (proof, audit) = res.expect("backed proof fixture");
                assert!(proof.backed);
                assert!(audit.success);
                assert_eq!(
                    audit.receipt.as_ref().unwrap().outputs_hash,
                    receipt.receipt_hash
                );
            }
            "unbacked" => {
                let (proof, audit) = res.expect("unbacked proof fixture");
                assert!(!proof.backed, "case {} must be unbacked", case.case_name);
                assert!(!audit.success);
                assert_eq!(audit.allowed_next_ops[0].op, "validate.run");
            }
            "incomplete" => {
                assert!(
                    matches!(res, Err(DecapodPortError::Incomplete { .. })),
                    "case {} expected Incomplete, got {:?}",
                    case.case_name,
                    res
                );
            }
            other => panic!("unexpected expected_outcome `{other}`"),
        }
    }
}

#[test]
fn versioned_fixture_suite_unsupported_operations() {
    let suite = load_suite("unsupported_operations.json");
    assert_eq!(suite.port_method, "unsupported_operations");

    for case in &suite.cases {
        let raw = if let Some(s) = case.envelopes.get("raw_stdout").and_then(|v| v.as_str()) {
            s.to_string()
        } else {
            serde_json::to_string(&case.envelopes["rpc_response"]).unwrap()
        };

        match parse_rpc_envelope("unsupported_op", &raw) {
            Ok(resp) => {
                assert!(
                    is_unsupported_rpc_error(&resp),
                    "case {} must classify as unsupported",
                    case.case_name
                );
                let err = translate_unsupported_or_error("unsupported_op", &resp, &[]);
                assert!(
                    matches!(err, DecapodPortError::Incomplete { .. }),
                    "case {} must map to DecapodPortError::Incomplete, got {:?}",
                    case.case_name,
                    err
                );
                assert!(err.to_string().contains("UNSUPPORTED_OPERATION"));
            }
            Err(err) => {
                assert_eq!(case.case_name, "plain_prose_non_json");
                assert!(matches!(err, DecapodPortError::Incomplete { .. }));
            }
        }
    }
}

/// Build an executable POSIX shell mock `decapod` binary for deterministic
/// process-adapter negative-control tests (proving zero provider calls and
/// zero secret leakage).
fn write_mock_decapod_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn governed_run_engine_invokes_zero_provider_calls_on_adapter_gate_failures_and_redacts_secrets() {
    let tmp = TempDir::new().unwrap();
    let fake_wt = tmp.path().join("wt");
    fs::create_dir_all(&fake_wt).unwrap();
    let secret = "sk_secret_pincher7_never_leak_999";

    // Helper generating a mock `decapod` binary that serves real v0.180.4 envelopes
    // with one configurable gate failure mode.
    let make_script = |name: &str, mode: &str| {
        let caps_json = r#"{"version":"0.180.4","capabilities":[{"name":"todo.add"},{"name":"todo.claim"},{"name":"workspace.ensure"},{"name":"workspace.status"},{"name":"context.resolve"},{"name":"prompt.eval"},{"name":"action.admit"},{"name":"validate.run"}]}"#;
        let todo_ok = r#"{"cmd":"todo.get","status":"ok","item":{"id":"code_01m9test","status":"open","assigned_to":"actor-7","lease_generation":1,"lease_state":"active"}}"#;
        let todo_wrong_actor = r#"{"cmd":"todo.get","status":"ok","item":{"id":"code_01m9test","status":"open","assigned_to":"actor-other","lease_generation":1,"lease_state":"active"}}"#;
        let ws_ok = r#"{"id":"rpc_ws","success":true,"receipt":{"op":"workspace.status","timestamp":"1796922173Z","inputs_hash":"aa","outputs_hash":"bb"},"result":{"can_work":true,"git_branch":"agent/actor-7/code_01m9test","git_is_protected":false,"in_container":false},"allowed_next_ops":[{"op":"context.resolve","reason":"ready"}]}"#;
        let ws_protected = r#"{"id":"rpc_ws","success":true,"receipt":{"op":"workspace.status","timestamp":"1796922173Z","inputs_hash":"aa","outputs_hash":"bb"},"result":{"can_work":false,"git_branch":"main","git_is_protected":true,"in_container":false},"blocked_by":[{"kind":"protected_branch","message":"On main","resolve_hint":"Run workspace ensure"}],"allowed_next_ops":[{"op":"workspace.ensure","reason":"isolate"}]}"#;
        let ctx_ok = r#"{"id":"rpc_ctx","success":true,"receipt":{"op":"context.resolve","timestamp":"1796922173Z","inputs_hash":"aa","outputs_hash":"ccdd112233445566"},"result":{"governed_plan":{"state":"APPROVED"},"fragments":[]},"allowed_next_ops":[{"op":"assurance.evaluate","reason":"check interlocks"}]}"#;
        let ctx_unknown = format!(
            r#"{{"id":"rpc_ctx","success":false,"receipt":{{"op":"context.resolve","timestamp":"1796922173Z","inputs_hash":"aa","outputs_hash":"cc"}},"allowed_next_ops":[],"error":{{"code":"unknown_op","message":"Unknown op with leaked {secret}"}}}}"#
        );
        let interlock_ok = r#"{"id":"rpc_int","success":true,"receipt":{"op":"assurance.evaluate","timestamp":"1796922173Z","inputs_hash":"aa","outputs_hash":"dd"},"result":{"assurance_evaluated":true,"interlock_code":null},"allowed_next_ops":[{"op":"assurance.evaluate","reason":"recheck"}]}"#;
        let interlock_block = r#"{"id":"rpc_int","success":false,"receipt":{"op":"assurance.evaluate","timestamp":"1796922173Z","inputs_hash":"aa","outputs_hash":"dd"},"result":{"assurance_evaluated":true,"interlock_code":"store_boundary_violation"},"interlock":{"code":"store_boundary_violation","message":"Direct .decapod/data mutation blocked","unblock_ops":["todo.add"]},"allowed_next_ops":[{"op":"todo.add","reason":"use CLI"}]}"#;
        let grant_denied = r#"{"id":"rpc_gr","success":true,"receipt":{"op":"policy.grant.explain","timestamp":"1796922173Z","inputs_hash":"aa","outputs_hash":"ee"},"result":{"schema_version":"decapod.effective-grant.v1","actor_id":"actor-7","operation":"validate.run","decision":"denied","approval_required":false,"approval_ids_matched":[],"grant_digest":"deadbeef01234567","summary":"denied by policy"},"allowed_next_ops":[]}"#;
        let grant_unknown = r#"{"id":"rpc_gr","success":false,"receipt":{"op":"policy.grant.explain","timestamp":"1796922173Z","inputs_hash":"aa","outputs_hash":"ee"},"allowed_next_ops":[],"error":{"code":"unknown_op","message":"Unknown operation: policy.grant.explain","details":{"failure_class":"unsupported_no_recovery"}}}"#;

        let todo_body = if mode == "wrong_actor" {
            todo_wrong_actor
        } else {
            todo_ok
        };
        let ws_body = if mode == "protected_branch" {
            ws_protected
        } else {
            ws_ok
        };
        let ctx_body = if mode == "ctx_unknown" {
            ctx_unknown.as_str()
        } else {
            ctx_ok
        };
        let int_body = if mode == "interlock_block" {
            interlock_block
        } else {
            interlock_ok
        };
        let gr_body = if mode == "grant_unknown" {
            grant_unknown
        } else {
            grant_denied
        };

        let script = format!(
            r#"
case "$1" in
  capabilities)
    printf '%s\n' '{caps_json}'
    ;;
  todo)
    printf '%s\n' '{todo_body}'
    ;;
  rpc)
    payload=""
    while IFS= read -r line; do
      payload="$payload$line"
    done
    payload="$payload$line"
    case "$payload" in
      *workspace.status*) printf '%s\n' '{ws_body}' ;;
      *context.resolve*) printf '%s\n' '{ctx_body}' ;;
      *assurance.evaluate*) printf '%s\n' '{int_body}' ;;
      *policy.grant.explain*) printf '%s\n' '{gr_body}' ;;
      *) printf '%s\n' '{{"id":"rpc_u","success":false,"receipt":{{"op":"unknown","timestamp":"0Z","inputs_hash":"0","outputs_hash":"0"}},"error":{{"code":"unknown_op","message":"Unknown"}}}}' ;;
    esac
    ;;
esac
"#
        );
        write_mock_decapod_script(tmp.path(), name, &script)
    };

    for (mode, expect_blocked) in [
        ("wrong_actor", false),
        ("protected_branch", false),
        ("ctx_unknown", false),
        ("interlock_block", true),
        ("grant_denied", true),
        ("grant_unknown", false),
    ] {
        let bin = make_script(&format!("decapod-{mode}"), mode);
        let adapter = ProcessDecapodAdapter::new("actor-7")
            .with_binary(&bin)
            .with_session_password(Some(secret.to_string()));
        let adapter_handle = adapter.clone();
        let (provider, calls) = CountingProvider::new();
        let sink = InMemoryEventSink::default();
        let mut engine = GovernedRunEngine::new(adapter, provider, sink);
        let binding = sample_binding(
            "code_01m9test",
            tmp.path().to_str().unwrap(),
            fake_wt.to_str().unwrap(),
        );
        let outcome = engine
            .run(sample_run_request(&format!("run_{mode}"), binding))
            .expect("engine run completes with typed outcome");

        // ZERO provider calls when any adapter gate fails or blocks!
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "mode `{mode}` MUST NOT invoke provider!"
        );

        if expect_blocked {
            match (&mode, &outcome) {
                (&"interlock_block", RunOutcome::Blocked(snap)) => {
                    assert!(matches!(
                        snap.blocked,
                        Some(BlockedReason::Interlock { .. })
                    ));
                }
                (&"grant_denied", RunOutcome::Blocked(snap)) => {
                    assert!(matches!(
                        snap.blocked,
                        Some(BlockedReason::ApprovalDenied { .. })
                    ));
                }
                _ => panic!("mode `{mode}` unexpected outcome: {outcome:?}"),
            }
        } else {
            assert!(
                matches!(outcome, RunOutcome::Failed(_)),
                "mode `{mode}` expected Failed, got {outcome:?}"
            );
        }

        // Credentials MUST NEVER appear in outcome JSON or envelope audit log!
        let outcome_json = serde_json::to_string(&outcome).unwrap();
        assert!(
            !outcome_json.contains(secret),
            "mode `{mode}` leaked secret into RunOutcome!"
        );
        let audit_json = serde_json::to_string(&adapter_handle.envelope_audit_log()).unwrap();
        assert!(
            !audit_json.contains(secret),
            "mode `{mode}` leaked secret into EnvelopeAuditRecord!"
        );
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("git {:?} failed: {e}", args));
    assert!(
        out.status.success(),
        "git {:?} exited {:?}: {}",
        args,
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Locate a released external `decapod` binary (`>= 0.180.0`) via `DECAPOD_BIN`,
/// `PATH`, or `$CARGO_HOME/bin/decapod` when `HOME` is available for Decapod's
/// session store (`~/.config/decapod`). Inside sealed `decapod validate`
/// sandboxes where `HOME` is intentionally stripped, returns `None` unless
/// `PINCHER_REQUIRE_EXTERNAL_DECAPOD=1` is explicitly requested.
fn find_released_decapod_binary() -> Option<PathBuf> {
    if std::env::var_os("HOME").is_none()
        && std::env::var("PINCHER_REQUIRE_EXTERNAL_DECAPOD").as_deref() != Ok("1")
    {
        return None;
    }
    let mut candidates = Vec::new();
    if let Ok(explicit) = std::env::var("DECAPOD_BIN")
        && !explicit.trim().is_empty()
    {
        candidates.push(PathBuf::from(explicit.trim()));
    }
    candidates.push(PathBuf::from("decapod"));
    if let Ok(cargo_home) = std::env::var("CARGO_HOME")
        && !cargo_home.trim().is_empty()
    {
        candidates.push(PathBuf::from(cargo_home.trim()).join("bin").join("decapod"));
    }
    for cand in candidates {
        let adapter = ProcessDecapodAdapter::new("probe-actor").with_binary(&cand);
        if adapter.negotiate_capabilities().is_ok() {
            return Some(cand);
        }
    }
    None
}

fn acquire_process_session(binary: &Path, dir: &Path, agent_id: &str) -> Option<String> {
    let out = Command::new(binary)
        .current_dir(dir)
        .env("DECAPOD_AGENT_ID", agent_id)
        .args(["session", "acquire"])
        .output()
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    combined
        .lines()
        .find_map(|line| line.strip_prefix("Password:").map(|s| s.trim().to_string()))
}

fn init_full_repo_with_adapter(
    kernel: &dyn GovernanceKernel,
    external_bin: Option<&Path>,
) -> TempDir {
    use decapod_kernel::core::{
        init_reconciliation::discover_source_inventory,
        proof::ProofDef,
        readiness_profile::ProfileDeclaration,
        repository_profile::{
            REQUIRED_PROFILE, RepositoryContract, RepositoryExecution, SourceCoverage,
            command_contract_digest,
        },
    };
    use std::collections::BTreeMap;

    let dir = TempDir::new().unwrap();
    let root = dir.path();
    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.name", "Pincher Test"]);
    run_git(root, &["config", "user.email", "test@pincher.local"]);
    run_git(root, &["config", "commit.gpgsign", "false"]);
    fs::write(root.join("app.txt"), "value=broken\n").unwrap();
    fs::write(
        root.join("check.sh"),
        "#!/bin/sh\ngrep -q 'value=fixed' app.txt\n",
    )
    .unwrap();
    fs::create_dir_all(root.join(".github/workflows")).unwrap();
    fs::write(
        root.join(".github/workflows/decapod-validate.yml"),
        "name: check\non: [push]\njobs:\n  check:\n    runs-on: ubuntu-latest\n    steps:\n      - run: grep -q value=fixed app.txt\n",
    )
    .unwrap();
    run_git(root, &["add", "-A"]);
    run_git(root, &["commit", "-m", "initial files"]);

    kernel
        .initialize_repository_with_specs(root)
        .expect("initialize repository with specs");

    let grep_bin = ["/usr/bin/grep", "/bin/grep"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .expect("grep binary must exist on host")
        .to_string();

    let commands = vec![ProofDef {
        name: "check".to_string(),
        command: "grep".to_string(),
        args: vec![
            "-q".to_string(),
            "value=fixed".to_string(),
            "app.txt".to_string(),
        ],
        description: "Verify app.txt value=fixed".to_string(),
        required: true,
    }];
    let mut executions = BTreeMap::new();
    executions.insert(
        "check".to_string(),
        RepositoryExecution {
            program: grep_bin.clone(),
            toolchain_files: BTreeMap::from([("grep".to_string(), grep_bin)]),
            platforms: BTreeMap::new(),
            environment: BTreeMap::new(),
            directory: ".".to_string(),
            timeout_seconds: 60,
        },
    );
    let mut contract = RepositoryContract {
        canonical_local_target: true,
        reviewed_commands_digest: String::new(),
        source_coverage: vec![SourceCoverage {
            source: ".github/workflows/decapod-validate.yml".to_string(),
            commands: vec!["check".to_string()],
            ci_only: false,
            reason: None,
        }],
        executions,
        targets: BTreeMap::new(),
    };
    contract.reviewed_commands_digest =
        command_contract_digest(&commands, &contract).expect("compute contract digest");
    let discovered_sources = discover_source_inventory(root).expect("discover source inventory");
    let required_profile = ProfileDeclaration {
        id: REQUIRED_PROFILE.to_string(),
        reviewed_sources_digest: discovered_sources
            .digest()
            .expect("discovered source inventory digest"),
    };

    let cfg_path = root.join(".decapod/config.toml");
    let mut cfg_val: toml::Value = fs::read_to_string(&cfg_path).unwrap().parse().unwrap();
    let proof_tbl = cfg_val
        .as_table_mut()
        .unwrap()
        .entry("proof")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .unwrap();
    proof_tbl.insert(
        "commands".to_string(),
        toml::Value::try_from(&commands).unwrap(),
    );
    proof_tbl.insert(
        "repository_contract".to_string(),
        toml::Value::try_from(&contract).unwrap(),
    );
    proof_tbl.insert(
        "required_profile".to_string(),
        toml::Value::try_from(&required_profile).unwrap(),
    );
    fs::write(&cfg_path, toml::to_string_pretty(&cfg_val).unwrap()).unwrap();

    let intent_path = root.join(".decapod/managed/specs/INTENT.md");
    if let Ok(raw) = fs::read_to_string(&intent_path) {
        let updated = raw.replace(
            "Define the user-visible outcome in one paragraph.",
            "Deliver a verified app.txt configuration proven by check.sh under Decapod governance.",
        );
        fs::write(&intent_path, updated).unwrap();
    }
    if let Some(bin) = external_bin {
        let _ = Command::new(bin)
            .current_dir(root)
            .args(["rpc", "--op", "specs.refresh", "--params", "{}"])
            .output();
    } else {
        let _ = decapod_kernel::core::project_specs::refresh_specs_manifest(root, &[]);
    }

    run_git(root, &["add", "-A"]);
    run_git(root, &["reset", "-q", "HEAD", "--", ".decapod/data"]);
    run_git(root, &["commit", "-m", "decapod init governed baseline"]);
    dir
}

struct MediatedFixProvider {
    kernel: Arc<dyn GovernanceKernel>,
    repo_root: PathBuf,
    actor: String,
    calls: Arc<AtomicUsize>,
}

impl ProviderTurn for MediatedFixProvider {
    fn infer(&self, request: GovernedInferenceRequest) -> Result<ProviderProposal, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let wt = PathBuf::from(request.custody.workspace.as_str());
        let task_id = request.custody.task.as_str();

        // Execute real mediated workspace writes via the active transport!
        let w1 = self
            .kernel
            .execute_mediated_write(
                &self.repo_root,
                &wt,
                &self.actor,
                task_id,
                "app.txt",
                "value=fixed\n",
                "Fix app.txt value for check.sh",
            )
            .map_err(|e| ProviderError::Rejected {
                reason: e.to_string(),
            })?;
        assert!(w1.admitted && w1.governed_ready);

        let intent_spec =
            fs::read_to_string(wt.join(".decapod/managed/specs/INTENT.md")).map_err(|e| {
                ProviderError::Unavailable {
                    reason: e.to_string(),
                }
            })?;
        let updated_spec = format!(
            "{intent_spec}\n## Verified Update\n- Updated `app.txt` to `value=fixed` via `{}` transport.\n",
            self.kernel.transport().as_str()
        );
        let w2 = self
            .kernel
            .execute_mediated_write(
                &self.repo_root,
                &wt,
                &self.actor,
                task_id,
                ".decapod/managed/specs/INTENT.md",
                &updated_spec,
                "Update living INTENT.md for app.txt fix",
            )
            .map_err(|e| ProviderError::Rejected {
                reason: e.to_string(),
            })?;
        assert!(w2.admitted && w2.governed_ready);

        Ok(ProviderProposal {
            reference: ProviderProposalRef::new(format!("prop_{}", request.run_id)).unwrap(),
            output_digest: "sha256:app_txt_value_fixed".to_string(),
        })
    }
}

#[test]
fn live_released_process_and_native_governed_run_engine_parity() {
    let external_bin = find_released_decapod_binary();
    if external_bin.is_none() {
        assert_ne!(
            std::env::var("PINCHER_REQUIRE_EXTERNAL_DECAPOD").as_deref(),
            Ok("1"),
            "PINCHER_REQUIRE_EXTERNAL_DECAPOD=1 but no released decapod >= 0.180.0 was found"
        );
    }

    let actor = "pincher7-parity-actor";
    let native = NativeDecapodAdapter::new(actor).with_worker_binary(env!("CARGO_BIN_EXE_pincher"));
    let native_repo = init_full_repo_with_adapter(&native, None);

    let n_task = native
        .create_and_claim_task(native_repo.path(), actor, "Fix app.txt", "Set value=fixed")
        .expect("native create_and_claim_task");
    let n_wt = native
        .ensure_isolated_worktree(native_repo.path(), actor, &n_task.task_id, "fix-app")
        .expect("native worktree");
    let n_binding = sample_binding(
        &n_task.task_id,
        native_repo.path().to_str().unwrap(),
        n_wt.worktree_path.to_str().unwrap(),
    );

    // 1. Negative control: wrong actor fails custody with ZERO provider calls!
    let wrong_native = NativeDecapodAdapter::new("actor-impostor");
    let (prov_wn, calls_wn) = CountingProvider::new();
    let out_wn = GovernedRunEngine::new(wrong_native, prov_wn, InMemoryEventSink::default())
        .run(sample_run_request("run_wrong_n", n_binding.clone()))
        .unwrap();
    assert!(matches!(out_wn, RunOutcome::Failed(_)));
    assert_eq!(calls_wn.load(Ordering::SeqCst), 0);

    // 2. Negative control: protected main checkout fails custody with ZERO provider calls!
    let n_root_binding = sample_binding(
        &n_task.task_id,
        native_repo.path().to_str().unwrap(),
        native_repo.path().to_str().unwrap(),
    );
    let (prov_rn, calls_rn) = CountingProvider::new();
    let out_rn = GovernedRunEngine::new(native.clone(), prov_rn, InMemoryEventSink::default())
        .run(sample_run_request("run_root_n", n_root_binding))
        .unwrap();
    assert!(matches!(out_rn, RunOutcome::Failed(_)));
    assert_eq!(calls_rn.load(Ordering::SeqCst), 0);

    // 3. DRAFT workbranch plan blocks at `approval_status` with ZERO provider calls!
    let (prov_dn, calls_dn) = CountingProvider::new();
    let out_dn = GovernedRunEngine::new(native.clone(), prov_dn, InMemoryEventSink::default())
        .run(sample_run_request("run_draft_n", n_binding.clone()))
        .unwrap();
    assert!(
        matches!(
            out_dn,
            RunOutcome::Blocked(ref s)
                if matches!(s.blocked, Some(BlockedReason::ApprovalPending { .. }))
        ),
        "native DRAFT plan must block with ApprovalPending, got: {out_dn:?}"
    );
    assert_eq!(calls_dn.load(Ordering::SeqCst), 0);

    // 4. Approve plan and run full mutating GovernedRunEngine lifecycle on Native!
    native.approve_workbranch_plan(&n_wt.worktree_path).unwrap();
    native.clear_envelope_audit_log();
    let n_calls = Arc::new(AtomicUsize::new(0));
    let n_provider = MediatedFixProvider {
        kernel: Arc::new(native.clone()),
        repo_root: native_repo.path().to_path_buf(),
        actor: actor.to_string(),
        calls: Arc::clone(&n_calls),
    };
    let n_ready = GovernedRunEngine::new(native.clone(), n_provider, InMemoryEventSink::default())
        .run(sample_run_request("run_ready_n", n_binding))
        .unwrap();
    assert_eq!(n_calls.load(Ordering::SeqCst), 1);
    let RunOutcome::Ready(n_snap) = n_ready else {
        panic!("expected native Ready outcome, got: {n_ready:?}");
    };
    assert!(n_snap.validation.as_ref().unwrap().passed);
    assert!(n_snap.proof.as_ref().unwrap().backed);
    assert!(n_snap.advisory.is_some());

    let expected_methods = [
        "validate_custody",
        "resolve_context",
        "evaluate_interlocks",
        "approval_status",
        "validate",
        "obtain_proof",
    ];
    let n_log = native.envelope_audit_log();
    let n_recorded: Vec<&str> = n_log.iter().map(|r| r.port_method.as_str()).collect();
    assert_eq!(
        n_recorded, expected_methods,
        "native audit log must capture all 6 port methods in order"
    );
    for rec in &n_log {
        assert!(
            rec.receipt.is_some(),
            "native {} missing receipt",
            rec.port_method
        );
        assert!(
            rec.custody_ref.is_some(),
            "native {} missing custody_ref",
            rec.port_method
        );
    }

    // 5. When a released external `decapod` binary is available, run the EXACT
    //    same mutating lifecycle + negative controls through ProcessDecapodAdapter
    //    and assert full Native/Process parity!
    let Some(bin) = external_bin else {
        return;
    };

    let init_proc = ProcessDecapodAdapter::new(actor).with_binary(&bin);
    let proc_repo = init_full_repo_with_adapter(&init_proc, Some(&bin));
    let proc_pw = acquire_process_session(&bin, proc_repo.path(), actor);
    let process = ProcessDecapodAdapter::new(actor)
        .with_binary(&bin)
        .with_session_password(proc_pw.clone());

    let p_task = process
        .create_and_claim_task(proc_repo.path(), actor, "Fix app.txt", "Set value=fixed")
        .expect("process create_and_claim_task");
    let p_wt = process
        .ensure_isolated_worktree(proc_repo.path(), actor, &p_task.task_id, "fix-app")
        .expect("process worktree");
    let p_binding = sample_binding(
        &p_task.task_id,
        proc_repo.path().to_str().unwrap(),
        p_wt.worktree_path.to_str().unwrap(),
    );

    let wrong_proc = ProcessDecapodAdapter::new("actor-impostor").with_binary(&bin);
    let (prov_wp, calls_wp) = CountingProvider::new();
    let out_wp = GovernedRunEngine::new(wrong_proc, prov_wp, InMemoryEventSink::default())
        .run(sample_run_request("run_wrong_p", p_binding.clone()))
        .unwrap();
    assert!(matches!(out_wp, RunOutcome::Failed(_)));
    assert_eq!(calls_wp.load(Ordering::SeqCst), 0);

    let p_root_binding = sample_binding(
        &p_task.task_id,
        proc_repo.path().to_str().unwrap(),
        proc_repo.path().to_str().unwrap(),
    );
    let (prov_rp, calls_rp) = CountingProvider::new();
    let out_rp = GovernedRunEngine::new(process.clone(), prov_rp, InMemoryEventSink::default())
        .run(sample_run_request("run_root_p", p_root_binding))
        .unwrap();
    assert!(matches!(out_rp, RunOutcome::Failed(_)));
    assert_eq!(calls_rp.load(Ordering::SeqCst), 0);

    let (prov_dp, calls_dp) = CountingProvider::new();
    let out_dp = GovernedRunEngine::new(process.clone(), prov_dp, InMemoryEventSink::default())
        .run(sample_run_request("run_draft_p", p_binding.clone()))
        .unwrap();
    assert!(
        matches!(
            out_dp,
            RunOutcome::Blocked(ref s)
                if matches!(s.blocked, Some(BlockedReason::ApprovalPending { .. }))
        ),
        "process DRAFT plan must block with ApprovalPending, got: {out_dp:?}"
    );
    assert_eq!(calls_dp.load(Ordering::SeqCst), 0);

    process
        .approve_workbranch_plan(&p_wt.worktree_path)
        .unwrap();
    process.clear_envelope_audit_log();
    let p_calls = Arc::new(AtomicUsize::new(0));
    let p_provider = MediatedFixProvider {
        kernel: Arc::new(process.clone()),
        repo_root: proc_repo.path().to_path_buf(),
        actor: actor.to_string(),
        calls: Arc::clone(&p_calls),
    };
    let p_ready = GovernedRunEngine::new(process.clone(), p_provider, InMemoryEventSink::default())
        .run(sample_run_request("run_ready_p", p_binding))
        .unwrap();
    assert_eq!(p_calls.load(Ordering::SeqCst), 1);

    let RunOutcome::Ready(p_snap) = p_ready else {
        panic!("expected process Ready outcome, got: {p_ready:?}");
    };
    assert!(p_snap.validation.as_ref().unwrap().passed);
    assert!(p_snap.proof.as_ref().unwrap().backed);
    assert!(p_snap.advisory.is_some());

    let p_log = process.envelope_audit_log();
    let p_recorded: Vec<&str> = p_log.iter().map(|r| r.port_method.as_str()).collect();
    assert_eq!(
        p_recorded, expected_methods,
        "process audit log must capture all 6 port methods in order"
    );
    for rec in &p_log {
        assert!(
            rec.receipt.is_some(),
            "process {} missing receipt",
            rec.port_method
        );
        assert!(
            rec.custody_ref.is_some(),
            "process {} missing custody_ref",
            rec.port_method
        );
    }
    if let Some(ref pw) = proc_pw {
        let serialized = serde_json::to_string(&p_log).unwrap();
        assert!(
            !serialized.contains(pw),
            "process envelope audit log leaked session password!"
        );
    }

    let proc_ctx_audit = p_log
        .into_iter()
        .find(|r| r.port_method == "resolve_context")
        .unwrap();
    assert!(
        !proc_ctx_audit.allowed_next_ops.is_empty(),
        "process context.resolve must preserve Decapod allowed_next_ops"
    );
}
