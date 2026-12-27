//! Versioned Decapod control-plane envelope codecs, lossless audit records,
//! and fail-closed translators for [`crate::governed_run::DecapodControlPlane`].
//!
//! This module proves Pincher's concrete Decapod adapters against real
//! Decapod v0.180.4+ structured CLI and RPC envelopes (`decapod_kernel::core::rpc`
//! and structured `--format json` CLI outputs) without prose scraping,
//! invented fields, or direct `.decapod/` state mutation.
//!
//! Guardrails:
//! - Missing, malformed, or unsupported operations ALWAYS fail closed with
//!   [`DecapodPortError::Incomplete`].
//! - Receipts, `allowed_next_ops`, `blocked_by`, `interlock`, `advisory`,
//!   `attestation`, and `error` fields are retained verbatim (with secrets
//!   redacted) in [`EnvelopeAuditRecord`].
//! - Credentials are never copied into audit records, custody refs, or host
//!   events.

use crate::delivery_remediation::{InquisitionRootCauseReport, RootCauseAttributionKind};
use crate::formal_benchmark::{
    FORMAL_PROOF_SCHEMA_VERSION, FormalProofArtifact, FormalVerificationOutcome,
};
use crate::governed_run::{
    AdvisoryEvidence, ApprovalEvidence, ApprovalEvidenceRef, ApprovalInterlockRef, ApprovalStatus,
    ContextEvidence, ContextEvidenceRef, CrossRepoPrecondition, CrossRepoPreconditionOutcome,
    CustodyBinding, CustodyEvidence, CustodyFailure, CustodyField, CustodyReceiptRef,
    DecapodPortError, HandoffEmissionReceipt, InterlockDecision, ProofEvidence, ProofEvidenceRef,
    Remediation, ValidationEvidence, ValidationEvidenceRef,
};
use crate::host_contract::{
    INQUISITION_CAPSULE_SCHEMA_VERSION, InquisitionContextCapsule, InquisitionHandoffSummary,
    InquisitionImpactSummary, InquisitionSurfaceStatus, MAX_INQUISITION_OBSERVATIONS,
    SdlcFreshnessExpectation, SdlcFreshnessStatus, SdlcObservationEntry, SdlcRevisionAnchor,
    redact_secrets, redact_secrets_with_extra,
};
use crate::maintenance_fleet::{PreMergeSimulationReport, SIMULATION_REPORT_SCHEMA_VERSION};
use crate::plugin_admission::PluginAdmissionProvenance;
use crate::tools::{ExtensionRpcResponse, PLUGIN_RPC_SCHEMA_VERSION};
use chrono::{DateTime, Utc};
use decapod_kernel::core::{
    assurance::AssuranceEvaluateResult as NativeAssuranceResult,
    effective_grant::{EffectiveOperationGrant, GrantDecision},
    rpc::{
        Advisory, AllowedOp, Attestation, Blocker, Interlock, Receipt, RpcError, RpcResponse,
        WorkspaceStatusResult,
    },
    validate::ValidationReceipt,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

/// Schema identifier for Pincher's Decapod adapter envelope fixtures and matrix.
pub const ADAPTER_ENVELOPE_SCHEMA_VERSION: &str = "decapod.adapter-envelopes.v1";

/// Pinned `decapod_kernel` version whose envelopes are qualified by this module.
pub const PINNED_DECAPOD_ENVELOPE_VERSION: &str = "0.180.4";

/// Minimum external `decapod` CLI/RPC version accepted by the process adapter.
pub const MIN_SUPPORTED_ENVELOPE_VERSION: &str = "0.180.0";

/// Explicit compatibility matrix mapping each [`crate::governed_run::DecapodControlPlane`]
/// port method to its authoritative Decapod CLI/RPC operation(s).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvelopeCompatibilityMatrix {
    pub schema_version: String,
    pub pinned_kernel_version: String,
    pub min_process_version: String,
    pub unsupported_op_behavior: String,
    pub port_methods: Vec<PortMethodMapping>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortMethodMapping {
    pub port_method: String,
    pub process_operations: Vec<String>,
    pub native_operations: Vec<String>,
    pub structured_envelope: String,
}

impl EnvelopeCompatibilityMatrix {
    pub fn current() -> Self {
        Self {
            schema_version: ADAPTER_ENVELOPE_SCHEMA_VERSION.to_string(),
            pinned_kernel_version: decapod_kernel::library_version().to_string(),
            min_process_version: MIN_SUPPORTED_ENVELOPE_VERSION.to_string(),
            unsupported_op_behavior: "fail_closed_incomplete".to_string(),
            port_methods: vec![
                PortMethodMapping {
                    port_method: "validate_custody".to_string(),
                    process_operations: vec![
                        "capabilities --format json".to_string(),
                        "todo get --format json".to_string(),
                        "rpc:workspace.status".to_string(),
                    ],
                    native_operations: vec![
                        "todo::capture_execution_custody".to_string(),
                        "workspace::get_workspace_status".to_string(),
                    ],
                    structured_envelope: "TodoGetCliEnvelope + RpcResponse<WorkspaceStatusResult>"
                        .to_string(),
                },
                PortMethodMapping {
                    port_method: "resolve_context".to_string(),
                    process_operations: vec!["rpc:context.resolve".to_string()],
                    native_operations: vec!["resolve_bounded_context".to_string()],
                    structured_envelope: "RpcResponse<ContextResolveResult>".to_string(),
                },
                PortMethodMapping {
                    port_method: "evaluate_interlocks".to_string(),
                    process_operations: vec!["rpc:assurance.evaluate".to_string()],
                    native_operations: vec!["AssuranceEngine::evaluate".to_string()],
                    structured_envelope: "RpcResponse<AssuranceEvaluateResult>".to_string(),
                },
                PortMethodMapping {
                    port_method: "approval_status".to_string(),
                    process_operations: vec![
                        "rpc:policy.grant.explain".to_string(),
                        "govern plan status --format json".to_string(),
                    ],
                    native_operations: vec![
                        "effective_grant::evaluate_effective_grant".to_string(),
                        "governance_document::read_section(plan)".to_string(),
                    ],
                    structured_envelope:
                        "RpcResponse<EffectiveGrantEnvelope> + GovernPlanStatusEnvelope".to_string(),
                },
                PortMethodMapping {
                    port_method: "validate".to_string(),
                    process_operations: vec!["validate --format json".to_string()],
                    native_operations: vec!["validate::run_validation_with_options".to_string()],
                    structured_envelope: "ValidateCliEnvelope + ValidationReceipt".to_string(),
                },
                PortMethodMapping {
                    port_method: "obtain_proof".to_string(),
                    process_operations: vec!["canonical ValidationReceipt readback".to_string()],
                    native_operations: vec!["canonical ValidationReceipt readback".to_string()],
                    structured_envelope: "ValidationReceipt (cryptographic integrity + git HEAD)"
                        .to_string(),
                },
            ],
        }
    }
}

/// Lossless, secret-redacted audit record captured for every concrete Decapod
/// control-plane invocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnvelopeAuditRecord {
    pub port_method: String,
    pub operation: String,
    pub transport: String,
    pub kernel_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_ref: Option<String>,
    pub success: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Receipt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_next_ops: Vec<AllowedOp>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_by: Vec<Blocker>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interlock: Option<Interlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisory: Option<Advisory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation: Option<Attestation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
    pub recorded_at: DateTime<Utc>,
}

impl EnvelopeAuditRecord {
    pub fn from_rpc_response(
        port_method: &str,
        transport: &str,
        kernel_version: &str,
        custody_ref: Option<String>,
        correlation_ref: Option<String>,
        resp: &RpcResponse,
        extra_secrets: &[&str],
    ) -> Self {
        let mut record = Self {
            port_method: port_method.to_string(),
            operation: resp.receipt.op.clone(),
            transport: transport.to_string(),
            kernel_version: kernel_version.to_string(),
            request_id: Some(resp.id.clone()),
            correlation_ref,
            custody_ref,
            success: resp.success,
            receipt: Some(resp.receipt.clone()),
            allowed_next_ops: resp.allowed_next_ops.clone(),
            blocked_by: resp.blocked_by.clone(),
            interlock: resp.interlock.clone(),
            advisory: resp.advisory.clone(),
            attestation: resp.attestation.clone(),
            error: resp.error.clone(),
            recorded_at: Utc::now(),
        };
        record.redact_in_place(extra_secrets);
        record
    }

    pub fn redact_in_place(&mut self, extra_secrets: &[&str]) {
        if let Some(ref mut c) = self.correlation_ref {
            *c = redact_secrets_with_extra(c, extra_secrets);
        }
        if let Some(ref mut c) = self.custody_ref {
            *c = redact_secrets_with_extra(c, extra_secrets);
        }
        for op in &mut self.allowed_next_ops {
            op.reason = redact_secrets_with_extra(&op.reason, extra_secrets);
        }
        for blocker in &mut self.blocked_by {
            blocker.message = redact_secrets_with_extra(&blocker.message, extra_secrets);
            blocker.resolve_hint = redact_secrets_with_extra(&blocker.resolve_hint, extra_secrets);
        }
        if let Some(ref mut interlock) = self.interlock {
            interlock.message = redact_secrets_with_extra(&interlock.message, extra_secrets);
        }
        if let Some(ref mut err) = self.error {
            err.message = redact_secrets_with_extra(&err.message, extra_secrets);
        }
    }
}

/// Structured envelope for `decapod todo get --id <id> --format json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoGetCliEnvelope {
    #[serde(default)]
    pub cmd: Option<String>,
    pub status: String,
    #[serde(default)]
    pub root: Option<String>,
    #[serde(default)]
    pub ts: Option<String>,
    #[serde(default)]
    pub item: Option<TodoItemEnvelope>,
    #[serde(default)]
    pub task: Option<TodoItemEnvelope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoItemEnvelope {
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub assigned_to: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub lease_generation: Option<u64>,
    #[serde(default)]
    pub lease_state: Option<String>,
    #[serde(default)]
    pub lease_expires_at: Option<String>,
    #[serde(default)]
    pub intent_anchor: Option<String>,
    #[serde(default)]
    pub revision: Option<u64>,
}

/// Structured envelope inside `policy.grant.explain` RPC `result`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectiveGrantEnvelope {
    #[serde(default)]
    pub schema_version: Option<String>,
    pub actor_id: String,
    pub operation: String,
    pub decision: String,
    #[serde(default)]
    pub approval_required: bool,
    #[serde(default)]
    pub approval_ids_matched: Vec<String>,
    #[serde(default)]
    pub approval_required_paths: Vec<String>,
    #[serde(default)]
    pub grant_digest: Option<String>,
    #[serde(default)]
    pub reasons: Vec<serde_json::Value>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
}

/// Structured envelope for `decapod govern plan status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GovernPlanStatusEnvelope {
    pub status: String,
    #[serde(default)]
    pub plan: Option<GovernPlanEnvelope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GovernPlanEnvelope {
    pub state: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub todo_ids: Vec<String>,
    #[serde(default)]
    pub unresolved_contradictions: Vec<String>,
    #[serde(default)]
    pub unknowns: Vec<String>,
    #[serde(default)]
    pub human_questions: Vec<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
}

/// Structured envelope for `decapod validate --format json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidateCliEnvelope {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub publication_ready: Option<bool>,
    #[serde(default)]
    pub report: Option<ValidateReportEnvelope>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidateReportEnvelope {
    #[serde(default)]
    pub pass_count: u32,
    #[serde(default)]
    pub fail_count: u32,
    #[serde(default)]
    pub failures: Vec<String>,
    #[serde(default)]
    pub human_authorization_required: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// Collection of versioned positive and negative envelope fixtures for one
/// [`crate::governed_run::DecapodControlPlane`] port method.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionedEnvelopeSuite {
    pub schema_version: String,
    pub decapod_version: String,
    pub port_method: String,
    pub cases: Vec<VersionedEnvelopeFixture>,
}

/// Single versioned fixture case stored under `fixtures/decapod_envelopes_v0_180_4/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionedEnvelopeFixture {
    pub case_name: String,
    pub expected_outcome: String,
    pub envelopes: serde_json::Value,
}

fn short_digest(input: &str) -> String {
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    let hex = format!("{:x}", h.finalize());
    hex[..16].to_string()
}

/// Extract a single JSON document from structured Decapod CLI/RPC output.
///
/// Decapod may emit leading diagnostic lines (e.g., `session: auto-acquired...`
/// or `warn: ...`) on stdout before the JSON envelope. This function NEVER
/// scrapes prose; it parses only an exact JSON object starting at `{`.
pub fn parse_json_document<T: DeserializeOwned>(
    operation: &str,
    raw: &str,
) -> Result<T, DecapodPortError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DecapodPortError::Incomplete {
            operation: operation.to_string(),
            reason: "empty response from Decapod control plane".to_string(),
        });
    }
    if let Ok(parsed) = serde_json::from_str::<T>(trimmed) {
        return Ok(parsed);
    }
    // Try slicing from the first JSON object opening brace at line start.
    for (idx, _) in trimmed.match_indices('{') {
        if idx == 0 || trimmed[..idx].ends_with('\n') {
            let candidate = &trimmed[idx..];
            if let Ok(parsed) = serde_json::from_str::<T>(candidate) {
                return Ok(parsed);
            }
        }
    }
    Err(DecapodPortError::Incomplete {
        operation: operation.to_string(),
        reason: format!(
            "Decapod `{operation}` returned unparseable or non-conforming JSON envelope: {}",
            redact_secrets(&trimmed.chars().take(240).collect::<String>())
        ),
    })
}

/// Parse a structured `decapod rpc` JSON response into the pinned
/// [`decapod_kernel::core::rpc::RpcResponse`] envelope.
pub fn parse_rpc_envelope(operation: &str, raw: &str) -> Result<RpcResponse, DecapodPortError> {
    parse_json_document::<RpcResponse>(operation, raw)
}

/// Return `true` when an [`RpcResponse`] indicates an unsupported or unknown
/// Decapod control-plane operation.
pub fn is_unsupported_rpc_error(resp: &RpcResponse) -> bool {
    let Some(ref err) = resp.error else {
        return false;
    };
    let code = err.code.trim().to_ascii_lowercase();
    if matches!(
        code.as_str(),
        "unknown_op" | "unsupported_operation" | "not_implemented" | "method_not_found"
    ) {
        return true;
    }
    if let Some(ref details) = err.details {
        let failure_class = details
            .get("failure_class")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let recovery_mode = details
            .get("recovery_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if failure_class == "unsupported_no_recovery" || recovery_mode == "no_supported_recovery" {
            return true;
        }
    }
    false
}

/// Translate an unsupported or failed RPC envelope into a fail-closed
/// [`DecapodPortError::Incomplete`], preserving error code, message, and
/// `allowed_next_ops` without leaking secrets.
pub fn translate_unsupported_or_error(
    port_method: &str,
    resp: &RpcResponse,
    extra_secrets: &[&str],
) -> DecapodPortError {
    let (code, message) = match &resp.error {
        Some(err) => (
            err.code.as_str(),
            redact_secrets_with_extra(&err.message, extra_secrets),
        ),
        None => (
            "incomplete_envelope",
            "control-plane envelope reported success=false without structured error".to_string(),
        ),
    };
    let next_ops: Vec<&str> = resp
        .allowed_next_ops
        .iter()
        .map(|o| o.op.as_str())
        .collect();
    let suffix = if next_ops.is_empty() {
        String::new()
    } else {
        format!("; allowed_next_ops=[{}]", next_ops.join(", "))
    };
    let kind = if is_unsupported_rpc_error(resp) {
        "UNSUPPORTED_OPERATION"
    } else {
        "CONTROL_PLANE_ERROR"
    };
    DecapodPortError::Incomplete {
        operation: port_method.to_string(),
        reason: format!("{kind} ({code}): {message}{suffix}"),
    }
}

fn require_custody_binding_fields(
    binding: &CustodyBinding,
) -> Result<
    (
        crate::governed_run::SessionRef,
        crate::governed_run::TaskRef,
        crate::governed_run::WorkUnitRef,
        crate::governed_run::RepositoryRef,
        crate::governed_run::WorkspaceRef,
    ),
    DecapodPortError,
> {
    let mut missing = Vec::new();
    if binding.session.is_none() {
        missing.push(CustodyField::Session);
    }
    if binding.task.is_none() {
        missing.push(CustodyField::Task);
    }
    if binding.work_unit.is_none() {
        missing.push(CustodyField::WorkUnit);
    }
    if binding.repository.is_none() {
        missing.push(CustodyField::Repository);
    }
    if binding.workspace.is_none() {
        missing.push(CustodyField::Workspace);
    }
    if !missing.is_empty() {
        return Err(DecapodPortError::CustodyRejected {
            reason: CustodyFailure::Missing { fields: missing },
        });
    }
    Ok((
        binding.session.clone().expect("checked"),
        binding.task.clone().expect("checked"),
        binding.work_unit.clone().expect("checked"),
        binding.repository.clone().expect("checked"),
        binding.workspace.clone().expect("checked"),
    ))
}

fn parse_rfc3339_or_epoch_z(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Some(secs_str) = trimmed.strip_suffix('Z')
        && let Ok(secs) = secs_str.parse::<i64>()
    {
        return DateTime::from_timestamp(secs, 0);
    }
    None
}

/// Translate structured `todo get --format json` and optional
/// `rpc:workspace.status` envelopes into [`CustodyEvidence`] and an
/// [`EnvelopeAuditRecord`].
#[allow(clippy::too_many_arguments)]
pub fn translate_custody_envelopes(
    binding: &CustodyBinding,
    expected_actor: &str,
    transport: &str,
    kernel_version: &str,
    todo_get_json: &str,
    workspace_status_json: Option<&str>,
    now: DateTime<Utc>,
    extra_secrets: &[&str],
) -> Result<(CustodyEvidence, EnvelopeAuditRecord), DecapodPortError> {
    let (session, task, work_unit, repository, workspace_ref) =
        require_custody_binding_fields(binding)?;

    let actor = expected_actor.trim();
    if actor.is_empty() || actor.eq_ignore_ascii_case("unknown") {
        return Err(DecapodPortError::CustodyRejected {
            reason: CustodyFailure::Rejected {
                reason: "AUTHORING_ACTOR_REQUIRED: authenticated non-unknown principal required"
                    .to_string(),
            },
        });
    }

    let todo_env: TodoGetCliEnvelope = parse_json_document("validate_custody", todo_get_json)?;
    if !todo_env.status.eq_ignore_ascii_case("ok") {
        return Err(DecapodPortError::CustodyRejected {
            reason: CustodyFailure::Rejected {
                reason: format!(
                    "todo.get envelope status is `{}` rather than `ok`",
                    todo_env.status
                ),
            },
        });
    }
    let item = todo_env
        .item
        .or(todo_env.task)
        .ok_or_else(|| DecapodPortError::Incomplete {
            operation: "validate_custody".to_string(),
            reason: "todo.get envelope missing `item`/`task` payload".to_string(),
        })?;

    if item.id.trim() != task.as_str().trim() {
        return Err(DecapodPortError::CustodyRejected {
            reason: CustodyFailure::Rejected {
                reason: format!(
                    "todo.get returned task `{}` which does not match bound task `{}`",
                    item.id,
                    task.as_str()
                ),
            },
        });
    }

    if let Some(ref st) = item.status
        && matches!(
            st.trim().to_ascii_lowercase().as_str(),
            "done" | "closed" | "archived" | "cancelled"
        )
    {
        return Err(DecapodPortError::CustodyRejected {
            reason: CustodyFailure::Rejected {
                reason: format!("task `{}` is in non-active status `{st}`", task.as_str()),
            },
        });
    }

    let assigned_to = item.assigned_to.as_deref().unwrap_or("").trim();
    if assigned_to != actor {
        return Err(DecapodPortError::CustodyRejected {
            reason: CustodyFailure::Rejected {
                reason: format!(
                    "task `{}` is assigned to `{assigned_to}`, not authenticated principal `{actor}`",
                    task.as_str()
                ),
            },
        });
    }

    if let Some(ref lease_state) = item.lease_state
        && matches!(
            lease_state.trim().to_ascii_lowercase().as_str(),
            "expired" | "revoked" | "released" | "unclaimed"
        )
    {
        return Err(DecapodPortError::CustodyRejected {
            reason: CustodyFailure::Rejected {
                reason: format!(
                    "task `{}` lease_state is `{lease_state}` (active exclusive lease required)",
                    task.as_str()
                ),
            },
        });
    }

    if let Some(ref expires_at_str) = item.lease_expires_at
        && let Some(expires_at) = parse_rfc3339_or_epoch_z(expires_at_str)
        && expires_at <= now
    {
        return Err(DecapodPortError::CustodyRejected {
            reason: CustodyFailure::Rejected {
                reason: format!(
                    "task `{}` execution lease expired at `{expires_at_str}`",
                    task.as_str()
                ),
            },
        });
    }

    let custody_ref = Some(format!(
        "task:{}:wu:{}:sess:{}",
        task.as_str(),
        work_unit.as_str(),
        session.as_str()
    ));

    let (workspace_allowed, ws_receipt_digest, audit) =
        match workspace_status_json {
            Some(raw_ws) => {
                let ws_resp = parse_rpc_envelope("validate_custody", raw_ws)?;
                if is_unsupported_rpc_error(&ws_resp) {
                    return Err(translate_unsupported_or_error(
                        "validate_custody",
                        &ws_resp,
                        extra_secrets,
                    ));
                }
                let audit = EnvelopeAuditRecord::from_rpc_response(
                    "validate_custody",
                    transport,
                    kernel_version,
                    custody_ref,
                    None,
                    &ws_resp,
                    extra_secrets,
                );
                if !ws_resp.success {
                    return Err(translate_unsupported_or_error(
                        "validate_custody",
                        &ws_resp,
                        extra_secrets,
                    ));
                }
                let ws_result_val =
                    ws_resp
                        .result
                        .clone()
                        .ok_or_else(|| DecapodPortError::Incomplete {
                            operation: "validate_custody".to_string(),
                            reason: "workspace.status RPC envelope missing `result`".to_string(),
                        })?;
                let ws_result: WorkspaceStatusResult = serde_json::from_value(ws_result_val)
                    .map_err(|e| DecapodPortError::Incomplete {
                        operation: "validate_custody".to_string(),
                        reason: format!("workspace.status result schema mismatch: {e}"),
                    })?;
                let allowed = ws_result.can_work
                    && !ws_result.git_is_protected
                    && ws_resp.blocked_by.is_empty()
                    && ws_resp.interlock.is_none();
                (allowed, ws_resp.receipt.outputs_hash.clone(), audit)
            }
            None => {
                let mut audit = EnvelopeAuditRecord {
                    port_method: "validate_custody".to_string(),
                    operation: "todo.get".to_string(),
                    transport: transport.to_string(),
                    kernel_version: kernel_version.to_string(),
                    request_id: None,
                    correlation_ref: None,
                    custody_ref,
                    success: true,
                    receipt: None,
                    allowed_next_ops: Vec::new(),
                    blocked_by: Vec::new(),
                    interlock: None,
                    advisory: None,
                    attestation: None,
                    error: None,
                    recorded_at: now,
                };
                audit.redact_in_place(extra_secrets);
                (false, short_digest(todo_get_json), audit)
            }
        };

    let lease_gen = item.lease_generation.unwrap_or(0);
    let digest_source = format!(
        "{}:{}:{}:{}",
        item.id,
        lease_gen,
        item.intent_anchor.as_deref().unwrap_or(""),
        ws_receipt_digest
    );
    let receipt = CustodyReceiptRef::new(format!(
        "decapod_custody_{}_gen{}_{}",
        task.as_str(),
        lease_gen,
        short_digest(&digest_source)
    ))
    .map_err(|e| DecapodPortError::Incomplete {
        operation: "validate_custody".to_string(),
        reason: e.to_string(),
    })?;

    Ok((
        CustodyEvidence {
            session,
            task,
            work_unit,
            repository,
            workspace: workspace_ref,
            receipt,
            workspace_allowed,
        },
        audit,
    ))
}

/// Translate a `context.resolve` RPC envelope into [`ContextEvidence`] and an
/// [`EnvelopeAuditRecord`], retaining Decapod's receipt, `allowed_next_ops`,
/// and blockers without semantic loss.
pub fn translate_context_envelope(
    custody: &CustodyEvidence,
    transport: &str,
    kernel_version: &str,
    context_resolve_json: &str,
    extra_secrets: &[&str],
) -> Result<(ContextEvidence, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("resolve_context", context_resolve_json)?;
    let custody_ref = Some(format!(
        "task:{}:receipt:{}",
        custody.task.as_str(),
        custody.receipt.as_str()
    ));
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "resolve_context",
        transport,
        kernel_version,
        custody_ref,
        None,
        &resp,
        extra_secrets,
    );

    if is_unsupported_rpc_error(&resp) {
        return Err(translate_unsupported_or_error(
            "resolve_context",
            &resp,
            extra_secrets,
        ));
    }

    if !resp.success {
        let msg = resp
            .error
            .as_ref()
            .map(|e| {
                format!(
                    "{}: {}",
                    e.code,
                    redact_secrets_with_extra(&e.message, extra_secrets)
                )
            })
            .unwrap_or_else(|| "context.resolve reported success=false".to_string());
        return Err(DecapodPortError::ContextUnavailable { reason: msg });
    }

    let result = resp
        .result
        .as_ref()
        .ok_or_else(|| DecapodPortError::Incomplete {
            operation: "resolve_context".to_string(),
            reason: "context.resolve RPC envelope missing `result` payload".to_string(),
        })?;

    let has_structured_context = result.get("governed_plan").is_some()
        || result.get("local_project_specs").is_some()
        || result.get("fragments").is_some();
    if !has_structured_context {
        return Err(DecapodPortError::Incomplete {
            operation: "resolve_context".to_string(),
            reason: "context.resolve result missing governed_plan/local_project_specs/fragments"
                .to_string(),
        });
    }

    let hash_prefix = &resp.receipt.outputs_hash[..16.min(resp.receipt.outputs_hash.len())];
    let reference = ContextEvidenceRef::new(format!(
        "decapod:context:{}:{hash_prefix}",
        custody.task.as_str()
    ))
    .map_err(|e| DecapodPortError::Incomplete {
        operation: "resolve_context".to_string(),
        reason: e.to_string(),
    })?;

    Ok((
        ContextEvidence {
            reference,
            resolved: true,
        },
        audit,
    ))
}

/// Translate an `assurance.evaluate` RPC envelope into an [`InterlockDecision`]
/// and lossless [`EnvelopeAuditRecord`].
pub fn translate_interlock_envelope(
    custody: &CustodyEvidence,
    transport: &str,
    kernel_version: &str,
    assurance_json: &str,
    extra_secrets: &[&str],
) -> Result<(InterlockDecision, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("evaluate_interlocks", assurance_json)?;
    let custody_ref = Some(format!(
        "task:{}:receipt:{}",
        custody.task.as_str(),
        custody.receipt.as_str()
    ));
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "evaluate_interlocks",
        transport,
        kernel_version,
        custody_ref,
        None,
        &resp,
        extra_secrets,
    );

    if is_unsupported_rpc_error(&resp) {
        return Err(translate_unsupported_or_error(
            "evaluate_interlocks",
            &resp,
            extra_secrets,
        ));
    }

    if let Some(ref interlock) = resp.interlock {
        let suffix = resp
            .attestation
            .as_ref()
            .map(|a| a.id.clone())
            .unwrap_or_else(|| {
                resp.receipt.outputs_hash[..16.min(resp.receipt.outputs_hash.len())].to_string()
            });
        let reference =
            ApprovalInterlockRef::new(format!("decapod:interlock:{}:{suffix}", interlock.code))
                .map_err(|e| DecapodPortError::Incomplete {
                    operation: "evaluate_interlocks".to_string(),
                    reason: e.to_string(),
                })?;
        let unblock_hint = if interlock.unblock_ops.is_empty() {
            String::new()
        } else {
            format!(" (unblock_ops: {})", interlock.unblock_ops.join(", "))
        };
        let remediation = Remediation::new(format!(
            "{}{}",
            redact_secrets_with_extra(&interlock.message, extra_secrets),
            unblock_hint
        ));
        return Ok((
            InterlockDecision::Block {
                reference,
                remediation,
            },
            audit,
        ));
    }

    if let Some(first_blocker) = resp.blocked_by.first() {
        let kind_str = serde_json::to_value(first_blocker.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "blocked".to_string());
        let suffix = &resp.receipt.outputs_hash[..16.min(resp.receipt.outputs_hash.len())];
        let reference = ApprovalInterlockRef::new(format!("decapod:blocker:{kind_str}:{suffix}"))
            .map_err(|e| DecapodPortError::Incomplete {
            operation: "evaluate_interlocks".to_string(),
            reason: e.to_string(),
        })?;
        let remediation = Remediation::new(format!(
            "{} — {}",
            redact_secrets_with_extra(&first_blocker.message, extra_secrets),
            redact_secrets_with_extra(&first_blocker.resolve_hint, extra_secrets)
        ));
        return Ok((
            InterlockDecision::Block {
                reference,
                remediation,
            },
            audit,
        ));
    }

    if !resp.success {
        return Err(translate_unsupported_or_error(
            "evaluate_interlocks",
            &resp,
            extra_secrets,
        ));
    }

    // Fail closed if result claims an interlock_code despite omitting the interlock object.
    if let Some(code) = resp
        .result
        .as_ref()
        .and_then(|r| r.get("interlock_code"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        let suffix = &resp.receipt.outputs_hash[..16.min(resp.receipt.outputs_hash.len())];
        let reference = ApprovalInterlockRef::new(format!("decapod:interlock:{code}:{suffix}"))
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "evaluate_interlocks".to_string(),
                reason: e.to_string(),
            })?;
        let remediation = Remediation::new(format!(
            "Decapod assurance reported blocking interlock `{code}`; satisfy interlock before continuing"
        ));
        return Ok((
            InterlockDecision::Block {
                reference,
                remediation,
            },
            audit,
        ));
    }

    let advisory = if resp.advisory.is_some() || resp.attestation.is_some() {
        let adv_ref = if let Some(ref att) = resp.attestation {
            ApprovalInterlockRef::new(format!("decapod:attestation:{}", att.id)).ok()
        } else {
            let suffix = &resp.receipt.outputs_hash[..16.min(resp.receipt.outputs_hash.len())];
            ApprovalInterlockRef::new(format!("decapod:advisory:{suffix}")).ok()
        };
        Some(AdvisoryEvidence { reference: adv_ref })
    } else {
        None
    };

    Ok((InterlockDecision::Allow { advisory }, audit))
}

/// Translate an in-process [`NativeAssuranceResult`] from
/// `decapod_kernel::core::assurance::AssuranceEngine::evaluate` using the exact
/// same interlock/advisory semantics as [`translate_interlock_envelope`].
pub fn translate_native_assurance_result(
    custody: &CustodyEvidence,
    kernel_version: &str,
    assurance: &NativeAssuranceResult,
) -> Result<(InterlockDecision, EnvelopeAuditRecord), DecapodPortError> {
    let inputs_hash = short_digest(&format!(
        "{}:{}",
        custody.task.as_str(),
        assurance.attestation.input_hash
    ));
    let outputs_hash = short_digest(&format!(
        "{}:{}:{}",
        assurance.attestation.id,
        assurance.attestation.outcome,
        assurance
            .interlock
            .as_ref()
            .map(|i| i.code.as_str())
            .unwrap_or("none")
    ));
    let allowed_next_ops = match &assurance.interlock {
        Some(interlock) => interlock
            .unblock_ops
            .iter()
            .map(|op| AllowedOp {
                op: op.clone(),
                reason: format!("Unblock interlock `{}`", interlock.code),
                required_params: Vec::new(),
            })
            .collect(),
        None => vec![AllowedOp {
            op: "assurance.evaluate".to_string(),
            reason: "Re-evaluate after meaningful context changes".to_string(),
            required_params: Vec::new(),
        }],
    };
    let synthetic_resp = RpcResponse {
        id: format!("native_{}", assurance.attestation.id),
        success: assurance.interlock.is_none(),
        receipt: Receipt {
            op: "assurance.evaluate".to_string(),
            timestamp: assurance.attestation.timestamp.clone(),
            inputs_hash,
            outputs_hash,
            touched_paths: assurance.attestation.touched_paths.clone(),
            governing_anchors: Vec::new(),
        },
        mandates: Vec::new(),
        context_capsule: None,
        result: Some(serde_json::json!({
            "assurance_evaluated": true,
            "interlock_code": assurance.interlock.as_ref().map(|i| i.code.as_str()),
        })),
        allowed_next_ops,
        blocked_by: Vec::new(),
        interlock: assurance.interlock.clone(),
        advisory: Some(assurance.advisory.clone()),
        attestation: Some(assurance.attestation.clone()),
        runtime_budget: None,
        error: None,
    };
    let json =
        serde_json::to_string(&synthetic_resp).map_err(|e| DecapodPortError::Incomplete {
            operation: "evaluate_interlocks".to_string(),
            reason: format!("failed to serialize native assurance envelope: {e}"),
        })?;
    translate_interlock_envelope(custody, "native-library", kernel_version, &json, &[])
}

/// Translate `policy.grant.explain` RPC envelope and optional
/// `govern plan status --format json` envelope into [`ApprovalStatus`] and
/// [`EnvelopeAuditRecord`].
pub fn translate_approval_envelopes(
    custody: &CustodyEvidence,
    transport: &str,
    kernel_version: &str,
    grant_explain_json: &str,
    plan_status_json: Option<&str>,
    extra_secrets: &[&str],
) -> Result<(ApprovalStatus, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("approval_status", grant_explain_json)?;
    let custody_ref = Some(format!(
        "task:{}:receipt:{}",
        custody.task.as_str(),
        custody.receipt.as_str()
    ));
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "approval_status",
        transport,
        kernel_version,
        custody_ref,
        None,
        &resp,
        extra_secrets,
    );

    if is_unsupported_rpc_error(&resp) {
        return Err(translate_unsupported_or_error(
            "approval_status",
            &resp,
            extra_secrets,
        ));
    }
    if !resp.success {
        return Err(translate_unsupported_or_error(
            "approval_status",
            &resp,
            extra_secrets,
        ));
    }

    let result_val = resp
        .result
        .clone()
        .ok_or_else(|| DecapodPortError::Incomplete {
            operation: "approval_status".to_string(),
            reason: "policy.grant.explain RPC envelope missing `result`".to_string(),
        })?;
    let grant: EffectiveGrantEnvelope =
        serde_json::from_value(result_val).map_err(|e| DecapodPortError::Incomplete {
            operation: "approval_status".to_string(),
            reason: format!("policy.grant.explain result schema mismatch: {e}"),
        })?;

    let plan_env: Option<GovernPlanStatusEnvelope> = match plan_status_json {
        Some(raw_plan) if !raw_plan.trim().is_empty() => Some(parse_json_document::<
            GovernPlanStatusEnvelope,
        >(
            "approval_status", raw_plan
        )?),
        _ => None,
    };

    let status = evaluate_approval_decision(custody, &grant, plan_env.as_ref(), extra_secrets)?;
    Ok((status, audit))
}

/// Translate an in-process [`EffectiveOperationGrant`] and optional plan
/// envelope using the exact same decision semantics as
/// [`translate_approval_envelopes`].
pub fn translate_native_effective_grant(
    custody: &CustodyEvidence,
    kernel_version: &str,
    grant: &EffectiveOperationGrant,
    plan_env: Option<&GovernPlanStatusEnvelope>,
) -> Result<(ApprovalStatus, EnvelopeAuditRecord), DecapodPortError> {
    let grant_env = EffectiveGrantEnvelope {
        schema_version: Some(grant.schema_version.clone()),
        actor_id: grant.actor_id.clone(),
        operation: grant.operation.clone(),
        decision: grant.decision.as_str().to_string(),
        approval_required: grant.approval_required,
        approval_ids_matched: grant.approval_ids_matched.clone(),
        approval_required_paths: grant
            .approval_required_paths
            .iter()
            .map(|p| format!("{p:?}"))
            .collect(),
        grant_digest: Some(grant.grant_digest.clone()),
        reasons: grant
            .reasons
            .iter()
            .filter_map(|r| serde_json::to_value(r).ok())
            .collect(),
        summary: Some(grant.summary.clone()),
        task_id: grant.task_id.clone(),
    };
    let status = evaluate_approval_decision(custody, &grant_env, plan_env, &[])?;
    let allowed_next_ops = match &status {
        ApprovalStatus::Pending { .. } => vec![AllowedOp {
            op: "govern.plan.approve".to_string(),
            reason: "Obtain required human or plan approval before continuing".to_string(),
            required_params: Vec::new(),
        }],
        _ => Vec::new(),
    };
    let digest = grant.grant_digest.clone();
    let audit = EnvelopeAuditRecord {
        port_method: "approval_status".to_string(),
        operation: "policy.grant.explain".to_string(),
        transport: "native-library".to_string(),
        kernel_version: kernel_version.to_string(),
        request_id: Some(format!("native_grant_{}", &digest[..16.min(digest.len())])),
        correlation_ref: None,
        custody_ref: Some(format!(
            "task:{}:receipt:{}",
            custody.task.as_str(),
            custody.receipt.as_str()
        )),
        success: !matches!(grant.decision, GrantDecision::Denied),
        receipt: Some(Receipt {
            op: "policy.grant.explain".to_string(),
            timestamp: Utc::now().to_rfc3339(),
            inputs_hash: short_digest(&format!("{}:{}", grant.actor_id, grant.operation)),
            outputs_hash: digest,
            touched_paths: Vec::new(),
            governing_anchors: Vec::new(),
        }),
        allowed_next_ops,
        blocked_by: Vec::new(),
        interlock: None,
        advisory: None,
        attestation: None,
        error: None,
        recorded_at: Utc::now(),
    };
    Ok((status, audit))
}

fn evaluate_approval_decision(
    custody: &CustodyEvidence,
    grant: &EffectiveGrantEnvelope,
    plan_env: Option<&GovernPlanStatusEnvelope>,
    extra_secrets: &[&str],
) -> Result<ApprovalStatus, DecapodPortError> {
    let digest = grant
        .grant_digest
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s[..16.min(s.len())].to_string())
        .unwrap_or_else(|| short_digest(&format!("{}:{}", grant.actor_id, grant.operation)));
    let summary = grant
        .summary
        .as_deref()
        .map(|s| redact_secrets_with_extra(s, extra_secrets))
        .unwrap_or_else(|| format!("effective grant decision `{}`", grant.decision));

    match grant.decision.trim().to_ascii_lowercase().as_str() {
        "denied" => {
            let reference = ApprovalInterlockRef::new(format!("decapod:grant:denied:{digest}"))
                .map_err(|e| DecapodPortError::Incomplete {
                    operation: "approval_status".to_string(),
                    reason: e.to_string(),
                })?;
            Ok(ApprovalStatus::Denied {
                reference,
                remediation: Remediation::new(summary),
            })
        }
        "unproven" | "stale" => {
            let decision_lc = grant.decision.trim().to_ascii_lowercase();
            let reference =
                ApprovalInterlockRef::new(format!("decapod:grant:{decision_lc}:{digest}"))
                    .map_err(|e| DecapodPortError::Incomplete {
                        operation: "approval_status".to_string(),
                        reason: e.to_string(),
                    })?;
            Ok(ApprovalStatus::Pending {
                reference,
                remediation: Remediation::new(format!(
                    "{summary}; refresh custody/approval evidence before continuing"
                )),
            })
        }
        "allowed" => {
            if grant.approval_required && grant.approval_ids_matched.is_empty() {
                let reference =
                    ApprovalInterlockRef::new(format!("decapod:approval:required:{digest}"))
                        .map_err(|e| DecapodPortError::Incomplete {
                            operation: "approval_status".to_string(),
                            reason: e.to_string(),
                        })?;
                return Ok(ApprovalStatus::Pending {
                    reference,
                    remediation: Remediation::new(format!(
                        "{summary}; obtain scoped Decapod approval before executing"
                    )),
                });
            }

            if let Some(plan_wrapper) = plan_env
                && let Some(ref plan) = plan_wrapper.plan
            {
                let state_upper = plan.state.trim().to_ascii_uppercase();
                let has_open_questions =
                    !plan.unresolved_contradictions.is_empty() || !plan.human_questions.is_empty();
                if state_upper == "DRAFT" || has_open_questions {
                    let reference = ApprovalInterlockRef::new(format!(
                        "decapod:plan:pending:{}:{digest}",
                        custody.task.as_str()
                    ))
                    .map_err(|e| DecapodPortError::Incomplete {
                        operation: "approval_status".to_string(),
                        reason: e.to_string(),
                    })?;
                    let reason = if state_upper == "DRAFT" {
                        "Workbranch governance plan is in DRAFT state; approve via `decapod govern plan approve` before inference".to_string()
                    } else {
                        "Workbranch governance plan has unresolved contradictions or human questions requiring approval".to_string()
                    };
                    return Ok(ApprovalStatus::Pending {
                        reference,
                        remediation: Remediation::new(reason),
                    });
                }
            }

            if grant.approval_required && !grant.approval_ids_matched.is_empty() {
                let approval_id = grant.approval_ids_matched[0].trim();
                let reference =
                    ApprovalEvidenceRef::new(format!("decapod:approval:{approval_id}:{digest}"))
                        .map_err(|e| DecapodPortError::Incomplete {
                            operation: "approval_status".to_string(),
                            reason: e.to_string(),
                        })?;
                return Ok(ApprovalStatus::Granted {
                    evidence: ApprovalEvidence { reference },
                });
            }

            Ok(ApprovalStatus::NotRequired)
        }
        other => Err(DecapodPortError::Incomplete {
            operation: "approval_status".to_string(),
            reason: format!(
                "unrecognized Decapod effective grant decision `{other}` (fail-closed)"
            ),
        }),
    }
}

/// Translate a `decapod validate --format json` envelope together with an
/// optional independently verified canonical [`ValidationReceipt`].
#[allow(clippy::too_many_arguments)]
pub fn translate_validate_envelope(
    custody: &CustodyEvidence,
    transport: &str,
    kernel_version: &str,
    validate_json: &str,
    canonical_receipt: Option<&ValidationReceipt>,
    extra_secrets: &[&str],
) -> Result<(ValidationEvidence, EnvelopeAuditRecord), DecapodPortError> {
    let env: ValidateCliEnvelope = parse_json_document("validate", validate_json)?;
    let report = env.report.ok_or_else(|| DecapodPortError::Incomplete {
        operation: "validate".to_string(),
        reason: "decapod validate JSON envelope missing `report` section".to_string(),
    })?;
    let status_ok = env
        .status
        .as_deref()
        .is_none_or(|s| s.eq_ignore_ascii_case("ok"));
    let report_clean = status_ok
        && report.fail_count == 0
        && report.failures.is_empty()
        && !report.human_authorization_required;

    // Never promote a passing report without an integrity-verified canonical receipt!
    let verified_receipt = match canonical_receipt {
        Some(r) if report_clean => {
            r.validate_integrity()
                .map_err(|e| DecapodPortError::Incomplete {
                    operation: "validate".to_string(),
                    reason: format!("canonical ValidationReceipt failed integrity check: {e}"),
                })?;
            Some(r)
        }
        _ => None,
    };

    let passed = report_clean && verified_receipt.is_some();
    let ref_str = if let Some(r) = verified_receipt {
        format!("decapod:validation:{}", r.receipt_hash)
    } else {
        format!(
            "decapod:validation:failed:{}",
            short_digest(&format!(
                "{}:{}:{}",
                custody.task.as_str(),
                report.fail_count,
                report.failures.join("|")
            ))
        )
    };
    let reference =
        ValidationEvidenceRef::new(ref_str).map_err(|e| DecapodPortError::Incomplete {
            operation: "validate".to_string(),
            reason: e.to_string(),
        })?;

    let mut audit = EnvelopeAuditRecord {
        port_method: "validate".to_string(),
        operation: "validate.run".to_string(),
        transport: transport.to_string(),
        kernel_version: kernel_version.to_string(),
        request_id: None,
        correlation_ref: None,
        custody_ref: Some(format!(
            "task:{}:receipt:{}",
            custody.task.as_str(),
            custody.receipt.as_str()
        )),
        success: passed,
        receipt: verified_receipt.map(|r| Receipt {
            op: "validate.run".to_string(),
            timestamp: Utc::now().to_rfc3339(),
            inputs_hash: r.git_revision.clone(),
            outputs_hash: r.receipt_hash.clone(),
            touched_paths: Vec::new(),
            governing_anchors: vec![format!("epoch:{}", r.validation_epoch.epoch_id)],
        }),
        allowed_next_ops: if passed {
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
        error: if passed {
            None
        } else {
            Some(RpcError {
                code: if report.human_authorization_required {
                    "human_authorization_required".to_string()
                } else {
                    "validation_failed".to_string()
                },
                message: redact_secrets_with_extra(
                    &report
                        .failures
                        .first()
                        .cloned()
                        .or(env.error)
                        .or(env.message)
                        .unwrap_or_else(|| "Decapod validation did not pass".to_string()),
                    extra_secrets,
                ),
                details: None,
            })
        },
        recorded_at: Utc::now(),
    };
    audit.redact_in_place(extra_secrets);

    Ok((ValidationEvidence { reference, passed }, audit))
}

/// Translate canonical [`ValidationReceipt`] readback + current git HEAD and
/// worktree cleanliness into [`ProofEvidence`] and [`EnvelopeAuditRecord`].
pub fn translate_proof_readback(
    custody: &CustodyEvidence,
    validation: &ValidationEvidence,
    transport: &str,
    kernel_version: &str,
    canonical_receipt: Option<&ValidationReceipt>,
    current_head_sha: &str,
    dirty_non_governance_files: &[String],
) -> Result<(ProofEvidence, EnvelopeAuditRecord), DecapodPortError> {
    let receipt = canonical_receipt.ok_or_else(|| DecapodPortError::Incomplete {
        operation: "obtain_proof".to_string(),
        reason: "no canonical Decapod validation receipt found".to_string(),
    })?;
    receipt
        .validate_integrity()
        .map_err(|e| DecapodPortError::Incomplete {
            operation: "obtain_proof".to_string(),
            reason: format!("canonical validation receipt failed integrity verification: {e}"),
        })?;

    let exact_match = validation.passed
        && receipt.git_revision == current_head_sha
        && dirty_non_governance_files.is_empty();

    let reference = ProofEvidenceRef::new(format!("decapod:proof:{}", receipt.receipt_hash))
        .map_err(|e| DecapodPortError::Incomplete {
            operation: "obtain_proof".to_string(),
            reason: e.to_string(),
        })?;

    let audit = EnvelopeAuditRecord {
        port_method: "obtain_proof".to_string(),
        operation: "proof.readback".to_string(),
        transport: transport.to_string(),
        kernel_version: kernel_version.to_string(),
        request_id: None,
        correlation_ref: None,
        custody_ref: Some(format!(
            "task:{}:receipt:{}",
            custody.task.as_str(),
            custody.receipt.as_str()
        )),
        success: exact_match,
        receipt: Some(Receipt {
            op: "proof.readback".to_string(),
            timestamp: Utc::now().to_rfc3339(),
            inputs_hash: receipt.git_revision.clone(),
            outputs_hash: receipt.receipt_hash.clone(),
            touched_paths: dirty_non_governance_files.to_vec(),
            governing_anchors: vec![format!("epoch:{}", receipt.validation_epoch.epoch_id)],
        }),
        allowed_next_ops: if exact_match {
            Vec::new()
        } else {
            vec![AllowedOp {
                op: "validate.run".to_string(),
                reason: "Revalidate exact clean candidate HEAD to refresh canonical proof"
                    .to_string(),
                required_params: Vec::new(),
            }]
        },
        blocked_by: Vec::new(),
        interlock: None,
        advisory: None,
        attestation: None,
        error: None,
        recorded_at: Utc::now(),
    };

    Ok((
        ProofEvidence {
            reference,
            backed: exact_match,
        },
        audit,
    ))
}

// ---------------------------------------------------------------------------
// Inquisition context capsule, cross-repo precondition, and handoff v2 codecs (#40)
// ---------------------------------------------------------------------------

fn reject_readiness_escalation_in_value(
    operation: &str,
    val: &serde_json::Value,
) -> Result<(), DecapodPortError> {
    let escalated = val
        .get("grants_readiness")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || val
            .get("grants_current_readiness")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        || val
            .pointer("/receipt/grants_current_readiness")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        || val
            .pointer("/receipt/grants_readiness")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
    if escalated {
        return Err(DecapodPortError::Incomplete {
            operation: operation.to_string(),
            reason: "READINESS_ESCALATION_DENIED: read-only Decapod Inquisition/SDLC envelope attempted to claim grants_readiness=true".to_string(),
        });
    }
    Ok(())
}

fn extract_string_array(
    val: &serde_json::Value,
    key: &str,
    max_items: usize,
    extra_secrets: &[&str],
) -> Vec<String> {
    val.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .take(max_items)
                .filter_map(|item| {
                    item.as_str()
                        .map(|s| redact_secrets_with_extra(s.trim(), extra_secrets))
                        .or_else(|| {
                            item.get("summary")
                                .or_else(|| item.get("id"))
                                .or_else(|| item.get("path"))
                                .and_then(|v| v.as_str())
                                .map(|s| redact_secrets_with_extra(s.trim(), extra_secrets))
                        })
                })
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct PortableHandoffPayload {
    schema_version: String,
    converged_intent: PortableHandoffIntent,
    open_obligations: Vec<PortableHandoffObligation>,
    rejected_alternatives: Vec<PortableHandoffAlternative>,
    unresolved_assumptions: Vec<PortableHandoffAssumption>,
    risk_and_abstention_signals: Vec<String>,
}

#[derive(Deserialize)]
struct PortableHandoffIntent {
    original_intent: Option<String>,
    refined_intent: Option<String>,
}

#[derive(Deserialize)]
struct PortableHandoffObligation {
    obligation_id: String,
    status: String,
    detail: String,
}

#[derive(Deserialize)]
struct PortableHandoffAlternative {
    option: String,
}

#[derive(Deserialize)]
struct PortableHandoffAssumption {
    statement: String,
}

/// Translate an `inquisition.handoff` RPC response JSON into a bounded, read-only
/// [`InquisitionHandoffSummary`] (`grants_readiness == false` strictly enforced) (#40).
///
/// Unsupported or failed optional RPCs degrade cleanly to `InquisitionSurfaceStatus::Unavailable`
/// without fabricating freshness, while any attempt to escalate `grants_readiness = true`
/// fails closed with [`DecapodPortError::Incomplete`].
pub fn translate_inquisition_handoff_envelope(
    custody: &CustodyEvidence,
    transport: &str,
    kernel_version: &str,
    handoff_json: &str,
    extra_secrets: &[&str],
) -> Result<(InquisitionHandoffSummary, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("inquisition.handoff", handoff_json)?;
    let custody_ref = Some(format!(
        "task:{}:receipt:{}",
        custody.task.as_str(),
        custody.receipt.as_str()
    ));
    translate_handoff_response(resp, custody_ref, transport, kernel_version, extra_secrets)
}

// A read-only runtime inquiry has a task binding but no authoring custody receipt.
pub(crate) fn translate_handoff_response(
    resp: RpcResponse,
    custody_ref: Option<String>,
    transport: &str,
    kernel_version: &str,
    extra_secrets: &[&str],
) -> Result<(InquisitionHandoffSummary, EnvelopeAuditRecord), DecapodPortError> {
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "inquisition.handoff",
        transport,
        kernel_version,
        custody_ref,
        None,
        &resp,
        extra_secrets,
    );

    if is_unsupported_rpc_error(&resp) || !resp.success {
        let reason = resp
            .error
            .as_ref()
            .map(|e| {
                format!(
                    "{}: {}",
                    e.code,
                    redact_secrets_with_extra(&e.message, extra_secrets)
                )
            })
            .unwrap_or_else(|| "inquisition.handoff surface unavailable".to_string());
        return Ok((
            InquisitionHandoffSummary {
                status: InquisitionSurfaceStatus::Unavailable,
                unavailable_reason: Some(reason),
                grants_readiness: false,
                ..Default::default()
            },
            audit,
        ));
    }

    let Some(ref result) = resp.result else {
        return Ok((
            InquisitionHandoffSummary {
                status: InquisitionSurfaceStatus::Unavailable,
                unavailable_reason: Some(
                    "inquisition.handoff RPC envelope missing `result` payload".to_string(),
                ),
                grants_readiness: false,
                ..Default::default()
            },
            audit,
        ));
    };

    reject_readiness_escalation_in_value("inquisition.handoff", result)?;

    let partial = result
        .pointer("/receipt/coverage/partial_response")
        .and_then(|v| v.as_bool())
        == Some(true);
    let stale = partial
        || result
            .get("stale")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        || result
            .get("freshness")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("stale"));

    let unavailable = |reason: &str| {
        (
            InquisitionHandoffSummary {
                status: InquisitionSurfaceStatus::Unavailable,
                unavailable_reason: Some(reason.to_string()),
                ..Default::default()
            },
            audit.clone(),
        )
    };
    if result.get("schema_version").is_some() || result.pointer("/result/bundle").is_some() {
        let Some(bundle) = result.pointer("/result/bundle") else {
            return Ok(unavailable(
                "Inquisition handoff response has no portable bundle",
            ));
        };
        reject_readiness_escalation_in_value("inquisition.handoff", bundle)?;

        let Ok(bundle) = PortableHandoffPayload::deserialize(bundle) else {
            return Ok(unavailable("Invalid portable handoff bundle"));
        };
        if bundle.schema_version != "decapod.portable-context-bundle.v2" {
            return Ok(unavailable("Unsupported portable handoff bundle version"));
        }
        let redact = |text: &str| redact_secrets_with_extra(text.trim(), extra_secrets);
        let receipt_field = |key: &str| result.get("receipt")?.get(key)?.as_str().map(redact);
        let converged_intent = [
            bundle.converged_intent.refined_intent,
            bundle.converged_intent.original_intent,
        ]
        .into_iter()
        .flatten()
        .map(|intent| redact(&intent))
        .find(|intent| !intent.is_empty());

        if converged_intent.is_none()
            || bundle
                .risk_and_abstention_signals
                .iter()
                .any(|signal| signal == "handoff_task_intent_unavailable")
        {
            return Ok(unavailable("Portable handoff has no available task rule"));
        }

        return Ok((
            InquisitionHandoffSummary {
                status: if stale {
                    InquisitionSurfaceStatus::Stale
                } else {
                    InquisitionSurfaceStatus::Hydrated
                },
                query_digest: receipt_field("query_digest"),
                snapshot_revision: receipt_field("snapshot_revision"),
                result_digest: receipt_field("result_digest"),
                converged_intent,
                open_obligations: bundle
                    .open_obligations
                    .into_iter()
                    .take(32)
                    .map(|obligation| {
                        redact(&format!(
                            "{} ({}): {}",
                            obligation.obligation_id, obligation.status, obligation.detail
                        ))
                    })
                    .collect(),
                rejected_alternatives: bundle
                    .rejected_alternatives
                    .into_iter()
                    .take(32)
                    .map(|alternative| redact(&alternative.option))
                    .collect(),
                epistemic_unknowns: bundle
                    .unresolved_assumptions
                    .into_iter()
                    .map(|assumption| assumption.statement)
                    .chain(bundle.risk_and_abstention_signals)
                    .take(32)
                    .map(|unknown| redact(&unknown))
                    .collect(),
                unavailable_reason: None,
                grants_readiness: false,
            },
            audit,
        ));
    }

    let summary = InquisitionHandoffSummary {
        status: if stale {
            InquisitionSurfaceStatus::Stale
        } else {
            InquisitionSurfaceStatus::Hydrated
        },
        query_digest: result
            .get("query_digest")
            .or_else(|| result.pointer("/receipt/query_digest"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        snapshot_revision: result
            .get("snapshot_revision")
            .or_else(|| result.pointer("/receipt/snapshot_revision"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        result_digest: result
            .get("result_digest")
            .or_else(|| result.pointer("/receipt/result_digest"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| Some(resp.receipt.outputs_hash.clone())),
        converged_intent: result
            .get("converged_intent")
            .and_then(|v| v.as_str())
            .map(|s| redact_secrets_with_extra(s.trim(), extra_secrets))
            .filter(|s| !s.is_empty()),
        rejected_alternatives: extract_string_array(
            result,
            "rejected_alternatives",
            32,
            extra_secrets,
        ),
        epistemic_unknowns: extract_string_array(result, "epistemic_unknowns", 32, extra_secrets),
        open_obligations: extract_string_array(result, "open_obligations", 32, extra_secrets),
        unavailable_reason: None,
        grants_readiness: false,
    };

    if summary.converged_intent.is_none() {
        return Ok(unavailable("Handoff has no available task rule"));
    }
    Ok((summary, audit))
}

/// Translate an `inquisition.impact` RPC response JSON into a bounded, read-only
/// [`InquisitionImpactSummary`] (`grants_readiness == false` strictly enforced) (#40).
pub fn translate_inquisition_impact_envelope(
    custody: &CustodyEvidence,
    transport: &str,
    kernel_version: &str,
    impact_json: &str,
    extra_secrets: &[&str],
) -> Result<(InquisitionImpactSummary, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("inquisition.impact", impact_json)?;
    let custody_ref = Some(format!(
        "task:{}:receipt:{}",
        custody.task.as_str(),
        custody.receipt.as_str()
    ));
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "inquisition.impact",
        transport,
        kernel_version,
        custody_ref,
        None,
        &resp,
        extra_secrets,
    );

    if is_unsupported_rpc_error(&resp) || !resp.success {
        let reason = resp
            .error
            .as_ref()
            .map(|e| {
                format!(
                    "{}: {}",
                    e.code,
                    redact_secrets_with_extra(&e.message, extra_secrets)
                )
            })
            .unwrap_or_else(|| "inquisition.impact surface unavailable".to_string());
        return Ok((
            InquisitionImpactSummary {
                status: InquisitionSurfaceStatus::Unavailable,
                unavailable_reason: Some(reason),
                grants_readiness: false,
                ..Default::default()
            },
            audit,
        ));
    }

    let Some(ref result) = resp.result else {
        return Ok((
            InquisitionImpactSummary {
                status: InquisitionSurfaceStatus::Unavailable,
                unavailable_reason: Some(
                    "inquisition.impact RPC envelope missing `result` payload".to_string(),
                ),
                grants_readiness: false,
                ..Default::default()
            },
            audit,
        ));
    };

    reject_readiness_escalation_in_value("inquisition.impact", result)?;

    let stale = result
        .get("stale")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || result
            .get("freshness")
            .and_then(|v| v.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("stale"));

    let summary = InquisitionImpactSummary {
        status: if stale {
            InquisitionSurfaceStatus::Stale
        } else {
            InquisitionSurfaceStatus::Hydrated
        },
        query_digest: result
            .get("query_digest")
            .or_else(|| result.pointer("/receipt/query_digest"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        snapshot_revision: result
            .get("snapshot_revision")
            .or_else(|| result.pointer("/receipt/snapshot_revision"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        result_digest: result
            .get("result_digest")
            .or_else(|| result.pointer("/receipt/result_digest"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| Some(resp.receipt.outputs_hash.clone())),
        impacted_targets: extract_string_array(result, "impacted_targets", 64, extra_secrets),
        unmapped_changed_paths: extract_string_array(
            result,
            "unmapped_changed_paths",
            64,
            extra_secrets,
        ),
        blind_spots: extract_string_array(result, "blind_spots", 32, extra_secrets),
        unavailable_reason: None,
        grants_readiness: false,
    };

    Ok((summary, audit))
}

/// Translate a bounded `sdlc_observations` / `observe.sdlc` RPC response JSON into
/// `(entries, truncated_count, available, audit)` while rejecting any `grants_readiness=true` (#40).
pub fn translate_sdlc_observations_envelope(
    custody: &CustodyEvidence,
    transport: &str,
    kernel_version: &str,
    observations_json: &str,
    extra_secrets: &[&str],
) -> Result<(Vec<SdlcObservationEntry>, usize, bool, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("observe.sdlc", observations_json)?;
    let custody_ref = Some(format!(
        "task:{}:receipt:{}",
        custody.task.as_str(),
        custody.receipt.as_str()
    ));
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "observe.sdlc",
        transport,
        kernel_version,
        custody_ref,
        None,
        &resp,
        extra_secrets,
    );

    if is_unsupported_rpc_error(&resp) || !resp.success {
        return Ok((Vec::new(), 0, false, audit));
    }

    let Some(ref result) = resp.result else {
        return Ok((Vec::new(), 0, false, audit));
    };

    reject_readiness_escalation_in_value("observe.sdlc", result)?;

    let raw_items = result
        .get("sdlc_observations")
        .or_else(|| result.get("observations"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let total = raw_items.len();
    let truncated = total.saturating_sub(MAX_INQUISITION_OBSERVATIONS);
    let mut entries = Vec::with_capacity(total.min(MAX_INQUISITION_OBSERVATIONS));

    for (idx, item) in raw_items
        .into_iter()
        .take(MAX_INQUISITION_OBSERVATIONS)
        .enumerate()
    {
        reject_readiness_escalation_in_value("observe.sdlc", &item)?;
        let observation_id = item
            .get("observation_id")
            .or_else(|| item.get("id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("sdlc_obs_{idx}"));
        let kind = item
            .get("kind")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("observation")
            .to_string();
        let summary = item
            .get("summary")
            .and_then(|v| v.as_str())
            .map(|s| redact_secrets_with_extra(s.trim(), extra_secrets))
            .unwrap_or_default();
        let anchor = item
            .get("anchor")
            .and_then(|v| serde_json::from_value::<SdlcRevisionAnchor>(v.clone()).ok())
            .or_else(|| {
                let repo_id = item.get("repo_id").and_then(|v| v.as_str())?;
                let commit_sha = item.get("commit_sha").and_then(|v| v.as_str())?;
                let hash_alg = item
                    .get("hash_alg")
                    .and_then(|v| v.as_str())
                    .unwrap_or("sha1");
                Some(SdlcRevisionAnchor::new(repo_id, commit_sha, hash_alg))
            });
        let observed_at = item
            .get("observed_at")
            .and_then(|v| v.as_str())
            .and_then(parse_rfc3339_or_epoch_z);
        let ttl_seconds = item.get("ttl_seconds").and_then(|v| v.as_u64());
        let freshness = item
            .get("freshness")
            .and_then(|v| serde_json::from_value::<SdlcFreshnessStatus>(v.clone()).ok())
            .unwrap_or(SdlcFreshnessStatus::Unavailable);
        let linked_to_candidate = item
            .get("linked_to_candidate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let evidence_refs = extract_string_array(&item, "evidence_refs", 16, extra_secrets);

        let mut entry = SdlcObservationEntry {
            observation_id,
            kind,
            summary,
            anchor,
            observed_at,
            ttl_seconds,
            freshness,
            linked_to_candidate,
            orientation_tag: None,
            evidence_refs,
            grants_readiness: false,
        };
        entry.apply_stale_orientation_tag();
        entries.push(entry);
    }

    Ok((entries, truncated, true, audit))
}

/// Hydrate a complete, bounded, read-only [`InquisitionContextCapsule`] from optional
/// `inquisition.handoff`, `inquisition.impact`, and `sdlc_observations` RPC payloads (#40).
///
/// Reconciles freshness against `expectation` if supplied, tags stale/unlinked
/// observations with `[STALE / ORIENTATION ONLY]`, preserves explicit `unavailable`
/// surfaces when optional RPCs are absent, and strictly enforces `grants_readiness == false`.
#[allow(clippy::too_many_arguments)]
pub fn hydrate_inquisition_context_capsule(
    custody: &CustodyEvidence,
    transport: &str,
    kernel_version: &str,
    anchor: Option<SdlcRevisionAnchor>,
    handoff_json: Option<&str>,
    impact_json: Option<&str>,
    observations_json: Option<&str>,
    expectation: Option<&SdlcFreshnessExpectation>,
    extra_secrets: &[&str],
) -> Result<(InquisitionContextCapsule, Vec<EnvelopeAuditRecord>), DecapodPortError> {
    let mut audits = Vec::new();
    let mut unavailable_surfaces = Vec::new();

    let handoff = match handoff_json {
        Some(raw) => {
            let (summary, audit) = translate_inquisition_handoff_envelope(
                custody,
                transport,
                kernel_version,
                raw,
                extra_secrets,
            )?;
            audits.push(audit);
            if summary.status == InquisitionSurfaceStatus::Unavailable {
                unavailable_surfaces.push("inquisition.handoff".to_string());
            }
            summary
        }
        None => {
            unavailable_surfaces.push("inquisition.handoff".to_string());
            InquisitionHandoffSummary {
                status: InquisitionSurfaceStatus::Unavailable,
                unavailable_reason: Some("inquisition.handoff RPC not provided".to_string()),
                grants_readiness: false,
                ..Default::default()
            }
        }
    };

    let impact = match impact_json {
        Some(raw) => {
            let (summary, audit) = translate_inquisition_impact_envelope(
                custody,
                transport,
                kernel_version,
                raw,
                extra_secrets,
            )?;
            audits.push(audit);
            if summary.status == InquisitionSurfaceStatus::Unavailable {
                unavailable_surfaces.push("inquisition.impact".to_string());
            }
            summary
        }
        None => {
            unavailable_surfaces.push("inquisition.impact".to_string());
            InquisitionImpactSummary {
                status: InquisitionSurfaceStatus::Unavailable,
                unavailable_reason: Some("inquisition.impact RPC not provided".to_string()),
                grants_readiness: false,
                ..Default::default()
            }
        }
    };

    let (sdlc_observations, truncated_observations) = match observations_json {
        Some(raw) => {
            let (entries, truncated, available, audit) = translate_sdlc_observations_envelope(
                custody,
                transport,
                kernel_version,
                raw,
                extra_secrets,
            )?;
            audits.push(audit);
            if !available {
                unavailable_surfaces.push("sdlc_observations".to_string());
            }
            (entries, truncated)
        }
        None => {
            unavailable_surfaces.push("sdlc_observations".to_string());
            (Vec::new(), 0)
        }
    };

    let initial_freshness = if handoff.status == InquisitionSurfaceStatus::Unavailable
        && impact.status == InquisitionSurfaceStatus::Unavailable
        && sdlc_observations.is_empty()
    {
        SdlcFreshnessStatus::Unavailable
    } else if handoff.status == InquisitionSurfaceStatus::Stale
        || impact.status == InquisitionSurfaceStatus::Stale
        || sdlc_observations
            .iter()
            .any(|o| !o.linked_to_candidate || o.freshness != SdlcFreshnessStatus::Fresh)
    {
        SdlcFreshnessStatus::Stale
    } else if anchor.as_ref().is_some_and(SdlcRevisionAnchor::is_complete) {
        SdlcFreshnessStatus::Fresh
    } else {
        SdlcFreshnessStatus::Missing
    };

    let mut capsule = InquisitionContextCapsule {
        schema_version: INQUISITION_CAPSULE_SCHEMA_VERSION.to_string(),
        anchor,
        hydrated_at: expectation.map(|e| e.evaluated_at).unwrap_or_else(Utc::now),
        freshness: initial_freshness,
        handoff,
        impact,
        sdlc_observations,
        truncated_observations,
        unavailable_surfaces,
        capsule_digest: String::new(),
        grants_readiness: false,
    };

    if let Some(exp) = expectation {
        let _ = capsule.reconcile_freshness(exp);
    } else {
        capsule.capsule_digest = capsule.compute_digest();
    }

    Ok((capsule, audits))
}

/// Translate a Decapod cross-repo precondition verification RPC response JSON into
/// [`CrossRepoPreconditionOutcome`] (#40).
///
/// Preserves explicit `Verified`, `Failed`, `Conflict`, and `Abstained` dispositions
/// and fails closed if an upstream response attempts to claim `grants_downstream_authority = true`.
pub fn translate_cross_repo_precondition_envelope(
    custody: &CustodyEvidence,
    precondition: &CrossRepoPrecondition,
    transport: &str,
    kernel_version: &str,
    rpc_json: &str,
    extra_secrets: &[&str],
) -> Result<(CrossRepoPreconditionOutcome, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("federation.verify_precondition", rpc_json)?;
    let custody_ref = Some(format!(
        "task:{}:receipt:{}",
        custody.task.as_str(),
        custody.receipt.as_str()
    ));
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "verify_cross_repo_precondition",
        transport,
        kernel_version,
        custody_ref,
        Some(precondition.correlation_id.clone()),
        &resp,
        extra_secrets,
    );

    if is_unsupported_rpc_error(&resp) {
        return Ok((
            CrossRepoPreconditionOutcome::Abstained {
                precondition: precondition.clone(),
                code: "CROSS_REPO_PRECONDITION_UNSUPPORTED".to_string(),
                reason: resp
                    .error
                    .as_ref()
                    .map(|e| redact_secrets_with_extra(&e.message, extra_secrets))
                    .unwrap_or_else(|| {
                        "Decapod control plane does not expose federation.verify_precondition"
                            .to_string()
                    }),
            },
            audit,
        ));
    }

    if !resp.success {
        let (code, msg) = match &resp.error {
            Some(e) => (
                e.code.clone(),
                redact_secrets_with_extra(&e.message, extra_secrets),
            ),
            None => (
                "CROSS_REPO_PRECONDITION_FAILED".to_string(),
                "federation.verify_precondition returned success=false".to_string(),
            ),
        };
        let lower_code = code.to_ascii_lowercase();
        if lower_code.contains("abstain") || lower_code.contains("unavailable") {
            return Ok((
                CrossRepoPreconditionOutcome::Abstained {
                    precondition: precondition.clone(),
                    code,
                    reason: msg,
                },
                audit,
            ));
        }
        if lower_code.contains("conflict") {
            return Ok((
                CrossRepoPreconditionOutcome::Conflict {
                    precondition: precondition.clone(),
                    code,
                    reason: msg,
                    conflicting_refs: vec![precondition.canonical_xrepo_ref()],
                },
                audit,
            ));
        }
        return Ok((
            CrossRepoPreconditionOutcome::Failed {
                precondition: precondition.clone(),
                code,
                reason: msg,
            },
            audit,
        ));
    }

    let Some(ref result) = resp.result else {
        return Ok((
            CrossRepoPreconditionOutcome::Abstained {
                precondition: precondition.clone(),
                code: "CROSS_REPO_RESULT_MISSING".to_string(),
                reason: "federation.verify_precondition returned no result payload".to_string(),
            },
            audit,
        ));
    };

    if result
        .get("grants_downstream_authority")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || result
            .get("grants_readiness")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        return Ok((
            CrossRepoPreconditionOutcome::Failed {
                precondition: precondition.clone(),
                code: "CROSS_REPO_AUTHORITY_SPOOFING_DENIED".to_string(),
                reason: "upstream verification payload attempted to claim downstream authority"
                    .to_string(),
            },
            audit,
        ));
    }

    let status = result
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("abstained")
        .trim()
        .to_ascii_lowercase();
    let reason = result
        .get("reason")
        .and_then(|v| v.as_str())
        .map(|s| redact_secrets_with_extra(s, extra_secrets))
        .unwrap_or_else(|| format!("cross-repo precondition status `{status}`"));

    let outcome = match status.as_str() {
        "verified" | "passed" => CrossRepoPreconditionOutcome::Verified {
            precondition: precondition.clone(),
            upstream_ref: result
                .get("upstream_ref")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| precondition.canonical_xrepo_ref()),
            verified_at: result
                .get("verified_at")
                .and_then(|v| v.as_str())
                .and_then(parse_rfc3339_or_epoch_z)
                .unwrap_or_else(Utc::now),
            grants_downstream_authority: false,
        },
        "conflict" => CrossRepoPreconditionOutcome::Conflict {
            precondition: precondition.clone(),
            code: result
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("CROSS_REPO_PRECONDITION_CONFLICT")
                .to_string(),
            reason,
            conflicting_refs: extract_string_array(result, "conflicting_refs", 16, extra_secrets),
        },
        "failed" | "denied" | "mismatch" => CrossRepoPreconditionOutcome::Failed {
            precondition: precondition.clone(),
            code: result
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("CROSS_REPO_PRECONDITION_FAILED")
                .to_string(),
            reason,
        },
        _ => CrossRepoPreconditionOutcome::Abstained {
            precondition: precondition.clone(),
            code: result
                .get("code")
                .and_then(|v| v.as_str())
                .unwrap_or("CROSS_REPO_PRECONDITION_ABSTAINED")
                .to_string(),
            reason,
        },
    };

    Ok((outcome, audit))
}

/// Translate a Decapod `handoff.emit` RPC response JSON into a [`HandoffEmissionReceipt`] (#40).
pub fn translate_handoff_emission_envelope(
    custody: &CustodyEvidence,
    envelope_id: &str,
    envelope_digest: &str,
    transport: &str,
    kernel_version: &str,
    rpc_json: &str,
    extra_secrets: &[&str],
) -> Result<(HandoffEmissionReceipt, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("handoff.emit", rpc_json)?;
    let custody_ref = Some(format!(
        "task:{}:receipt:{}",
        custody.task.as_str(),
        custody.receipt.as_str()
    ));
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "emit_handoff_envelope",
        transport,
        kernel_version,
        custody_ref,
        None,
        &resp,
        extra_secrets,
    );

    if is_unsupported_rpc_error(&resp) || !resp.success {
        let note = resp
            .error
            .as_ref()
            .map(|e| {
                format!(
                    "{}: {}",
                    e.code,
                    redact_secrets_with_extra(&e.message, extra_secrets)
                )
            })
            .unwrap_or_else(|| "handoff.emit RPC unavailable; retained locally".to_string());
        return Ok((
            HandoffEmissionReceipt {
                envelope_id: envelope_id.to_string(),
                envelope_digest: envelope_digest.to_string(),
                emitted_via_rpc: false,
                rpc_op: "handoff.emit".to_string(),
                note,
            },
            audit,
        ));
    }

    Ok((
        HandoffEmissionReceipt {
            envelope_id: envelope_id.to_string(),
            envelope_digest: envelope_digest.to_string(),
            emitted_via_rpc: true,
            rpc_op: "handoff.emit".to_string(),
            note: format!(
                "recorded decapod.handoff-envelope.v2 via RPC receipt {}",
                resp.receipt.outputs_hash
            ),
        },
        audit,
    ))
}

/// Translate a local extension sidecar `decapod.plugin.rpc.v1` JSON response with
/// full `adapter_envelope_conformance` parity (#41):
/// - Rejects malformed JSON, mismatched `id`, wrong `jsonrpc`/`protocol`, or
///   `grants_readiness == true` fail-closed with [`DecapodPortError::Incomplete`].
/// - Retains a secret-redacted [`EnvelopeAuditRecord`] for auditability.
pub fn translate_extension_rpc_envelope(
    extension_id: &str,
    expected_request_id: &str,
    method: &str,
    transport: &str,
    kernel_version: &str,
    raw_json: &str,
    extra_secrets: &[&str],
) -> Result<(ExtensionRpcResponse, EnvelopeAuditRecord), DecapodPortError> {
    let parsed: ExtensionRpcResponse =
        serde_json::from_str(raw_json).map_err(|err| DecapodPortError::Incomplete {
            operation: format!("extension.{extension_id}.{method}"),
            reason: format!(
                "invalid decapod.plugin.rpc.v1 envelope: {}",
                redact_secrets_with_extra(&err.to_string(), extra_secrets)
            ),
        })?;

    if parsed.jsonrpc != "2.0"
        || parsed.protocol != PLUGIN_RPC_SCHEMA_VERSION
        || parsed.id != expected_request_id
    {
        return Err(DecapodPortError::Incomplete {
            operation: format!("extension.{extension_id}.{method}"),
            reason: "extension RPC envelope jsonrpc/protocol/id mismatch".to_string(),
        });
    }
    if parsed.grants_readiness {
        return Err(DecapodPortError::Incomplete {
            operation: format!("extension.{extension_id}.{method}"),
            reason: "READINESS_ESCALATION_DENIED: extension cannot claim grants_readiness=true"
                .to_string(),
        });
    }

    let rpc_err = parsed.error.as_ref().map(|e| RpcError {
        code: format!("EXTENSION_RPC_{}", e.code),
        message: redact_secrets_with_extra(&e.message, extra_secrets),
        details: None,
    });
    let audit = EnvelopeAuditRecord {
        port_method: "extension_sidecar".to_string(),
        operation: format!("extension.{extension_id}.{method}"),
        transport: transport.to_string(),
        kernel_version: kernel_version.to_string(),
        request_id: Some(parsed.id.clone()),
        correlation_ref: Some(extension_id.to_string()),
        custody_ref: None,
        success: parsed.error.is_none(),
        receipt: None,
        allowed_next_ops: Vec::new(),
        blocked_by: Vec::new(),
        interlock: None,
        advisory: None,
        attestation: None,
        error: rpc_err,
        recorded_at: Utc::now(),
    };

    if let Some(ref e) = parsed.error {
        return Err(DecapodPortError::Incomplete {
            operation: format!("extension.{extension_id}.{method}"),
            reason: format!(
                "extension RPC error {}: {}",
                e.code,
                redact_secrets_with_extra(&e.message, extra_secrets)
            ),
        });
    }

    Ok((parsed, audit))
}

/// Translate an admitted plugin `decapod.plugin.rpc.v1` JSON response with
/// verified [`PluginAdmissionProvenance`] attached to the audit record (`#75`).
///
/// Rejects unverified or altered provenance, `grants_readiness == true`, or
/// identity mismatch fail-closed with [`DecapodPortError::Incomplete`].
#[allow(clippy::too_many_arguments)]
pub fn translate_admitted_extension_rpc_envelope(
    provenance: &PluginAdmissionProvenance,
    expected_request_id: &str,
    method: &str,
    transport: &str,
    kernel_version: &str,
    raw_json: &str,
    extra_secrets: &[&str],
) -> Result<(ExtensionRpcResponse, EnvelopeAuditRecord), DecapodPortError> {
    provenance
        .verify_integrity()
        .map_err(|denied| DecapodPortError::Incomplete {
            operation: format!("extension.{}.{method}", provenance.plugin_id),
            reason: format!("{}: {}", denied.code(), denied.reason()),
        })?;
    let (resp, mut audit) = translate_extension_rpc_envelope(
        &provenance.plugin_id,
        expected_request_id,
        method,
        transport,
        kernel_version,
        raw_json,
        extra_secrets,
    )?;
    audit.correlation_ref = Some(format!(
        "{}|{}|{}",
        provenance.admitted_release_id,
        provenance.artifact_sha256,
        provenance.admission_receipt_digest
    ));
    Ok((resp, audit))
}

/// Translate an `inquisition.root_cause` RPC envelope into [`InquisitionRootCauseReport`] (#41).
/// Preserves counterfactual humility (`CauseUnknown`) when unavailable and rejects
/// `grants_readiness == true` fail-closed.
pub fn translate_inquisition_root_cause_envelope(
    incident_id: &str,
    transport: &str,
    kernel_version: &str,
    rpc_json: &str,
    extra_secrets: &[&str],
) -> Result<(InquisitionRootCauseReport, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("inquisition.root_cause", rpc_json)?;
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "inquisition_root_cause",
        transport,
        kernel_version,
        None,
        Some(incident_id.to_string()),
        &resp,
        extra_secrets,
    );

    if is_unsupported_rpc_error(&resp) || !resp.success {
        return Ok((
            InquisitionRootCauseReport {
                report_id: format!("rc_{}", ulid::Ulid::new().to_string().to_lowercase()),
                incident_id: incident_id.to_string(),
                attribution_kind: RootCauseAttributionKind::CauseUnknown,
                suspected_commit_shas: Vec::new(),
                affected_paths: Vec::new(),
                warrant_evidence_refs: Vec::new(),
                counterfactual_notes: vec![
                    "inquisition.root_cause unavailable; preserving CauseUnknown humility"
                        .to_string(),
                ],
                capsule_digest: None,
                grants_readiness: false,
            },
            audit,
        ));
    }

    let Some(ref result) = resp.result else {
        return Err(DecapodPortError::Incomplete {
            operation: "inquisition.root_cause".to_string(),
            reason: "missing result payload in inquisition.root_cause response".to_string(),
        });
    };
    if result
        .get("grants_readiness")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err(DecapodPortError::Incomplete {
            operation: "inquisition.root_cause".to_string(),
            reason: "READINESS_ESCALATION_DENIED: inquisition.root_cause cannot grant readiness"
                .to_string(),
        });
    }

    let report: InquisitionRootCauseReport =
        serde_json::from_value(result.clone()).map_err(|err| DecapodPortError::Incomplete {
            operation: "inquisition.root_cause".to_string(),
            reason: format!("failed to parse InquisitionRootCauseReport: {err}"),
        })?;
    Ok((report, audit))
}

/// Translate an `inquisition.simulate` RPC envelope into [`PreMergeSimulationReport`] (#43).
pub fn translate_inquisition_simulate_envelope(
    transport: &str,
    kernel_version: &str,
    rpc_json: &str,
    extra_secrets: &[&str],
) -> Result<(PreMergeSimulationReport, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("inquisition.simulate", rpc_json)?;
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "inquisition_simulate",
        transport,
        kernel_version,
        None,
        None,
        &resp,
        extra_secrets,
    );
    if !resp.success {
        return Err(DecapodPortError::Incomplete {
            operation: "inquisition.simulate".to_string(),
            reason: resp
                .error
                .as_ref()
                .map(|e| {
                    format!(
                        "{}: {}",
                        e.code,
                        redact_secrets_with_extra(&e.message, extra_secrets)
                    )
                })
                .unwrap_or_else(|| "inquisition.simulate RPC failed".to_string()),
        });
    }
    let Some(ref result) = resp.result else {
        return Err(DecapodPortError::Incomplete {
            operation: "inquisition.simulate".to_string(),
            reason: "missing result payload in inquisition.simulate response".to_string(),
        });
    };
    let report: PreMergeSimulationReport =
        serde_json::from_value(result.clone()).map_err(|err| DecapodPortError::Incomplete {
            operation: "inquisition.simulate".to_string(),
            reason: format!(
                "invalid {SIMULATION_REPORT_SCHEMA_VERSION} payload: {}",
                redact_secrets_with_extra(&err.to_string(), extra_secrets)
            ),
        })?;
    report
        .validate()
        .map_err(|reason| DecapodPortError::Incomplete {
            operation: "inquisition.simulate".to_string(),
            reason,
        })?;
    Ok((report, audit))
}

/// Translate a `verify.lane.formal_proof` (`decapod.formal-proof.v1`) RPC envelope into
/// [`FormalProofArtifact`] (#44), preserving solver timeout/unavailable honesty.
pub fn translate_formal_proof_envelope(
    transport: &str,
    kernel_version: &str,
    rpc_json: &str,
    extra_secrets: &[&str],
) -> Result<(FormalProofArtifact, EnvelopeAuditRecord), DecapodPortError> {
    let resp = parse_rpc_envelope("verify.lane.formal_proof", rpc_json)?;
    let audit = EnvelopeAuditRecord::from_rpc_response(
        "verify_formal_proof",
        transport,
        kernel_version,
        None,
        None,
        &resp,
        extra_secrets,
    );
    if !resp.success {
        return Err(DecapodPortError::Incomplete {
            operation: "verify.lane.formal_proof".to_string(),
            reason: resp
                .error
                .as_ref()
                .map(|e| {
                    format!(
                        "{}: {}",
                        e.code,
                        redact_secrets_with_extra(&e.message, extra_secrets)
                    )
                })
                .unwrap_or_else(|| "verify.lane.formal_proof RPC failed".to_string()),
        });
    }
    let Some(ref result) = resp.result else {
        return Err(DecapodPortError::Incomplete {
            operation: "verify.lane.formal_proof".to_string(),
            reason: "missing result payload in verify.lane.formal_proof".to_string(),
        });
    };
    let artifact: FormalProofArtifact =
        serde_json::from_value(result.clone()).map_err(|err| DecapodPortError::Incomplete {
            operation: "verify.lane.formal_proof".to_string(),
            reason: format!(
                "invalid {FORMAL_PROOF_SCHEMA_VERSION} payload: {}",
                redact_secrets_with_extra(&err.to_string(), extra_secrets)
            ),
        })?;
    if artifact.schema_version != FORMAL_PROOF_SCHEMA_VERSION {
        return Err(DecapodPortError::Incomplete {
            operation: "verify.lane.formal_proof".to_string(),
            reason: format!(
                "expected `{FORMAL_PROOF_SCHEMA_VERSION}`, got `{}`",
                artifact.schema_version
            ),
        });
    }
    if matches!(
        artifact.outcome,
        FormalVerificationOutcome::ProofObligationDischarged { .. }
    ) && !artifact.outcome.is_discharged()
    {
        return Err(DecapodPortError::Incomplete {
            operation: "verify.lane.formal_proof".to_string(),
            reason: "discharged formal proof missing proved_invariants or proof_digest".to_string(),
        });
    }
    Ok((artifact, audit))
}
