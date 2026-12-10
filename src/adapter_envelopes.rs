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

use crate::governed_run::{
    AdvisoryEvidence, ApprovalEvidence, ApprovalEvidenceRef, ApprovalInterlockRef, ApprovalStatus,
    ContextEvidence, ContextEvidenceRef, CustodyBinding, CustodyEvidence, CustodyFailure,
    CustodyField, CustodyReceiptRef, DecapodPortError, InterlockDecision, ProofEvidence,
    ProofEvidenceRef, Remediation, ValidationEvidence, ValidationEvidenceRef,
};
use crate::host_contract::{redact_secrets, redact_secrets_with_extra};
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
