//! Shared transport, provenance, candidate-freshness, kernel-operation sequence,
//! and Decapod RPC envelope parsing primitives for
//! [`crate::decapod::native::NativeDecapodControlPlane`] and
//! [`crate::decapod::process::ProcessDecapodControlPlane`].
//!
//! Neither adapter owns governance policy or mutates `.decapod/data/*.db`
//! directly. This module only carries typed provenance metadata, the documented
//! per-run / per-action / per-candidate kernel operation sequence (`#2273`),
//! cooperative cancellation checks, Git candidate-freshness snapshots, and
//! faithful interpretation of authoritative Decapod RPC responses.

use crate::governed_run::{
    AdvisoryEvidence, ApprovalEvidence, ApprovalEvidenceRef, ApprovalInterlockRef, ApprovalStatus,
    CustodyBinding, CustodyFailure, CustodyField, DecapodPortError, InterlockDecision, Remediation,
    RepositoryRef, SessionRef, TaskRef, WorkUnitRef, WorkspaceRef,
};
use decapod_kernel::LibraryHostContract;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

/// Explicit transport selected to communicate with the Decapod control plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecapodTransport {
    /// Compiled-in Decapod Rust library seam (`decapod_kernel::*`, `#2214`).
    NativeLibrary,
    /// Standalone external `decapod` CLI/RPC executable.
    ProcessCli,
}

impl DecapodTransport {
    /// Stable snake_case wire representation of the transport.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NativeLibrary => "native_library",
            Self::ProcessCli => "process_cli",
        }
    }
}

/// Distinguishes deterministic provider fixtures from real-provider runs in
/// provenance and test evidence reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderEvidenceKind {
    DeterministicFixture,
    RealProvider,
}

impl ProviderEvidenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeterministicFixture => "deterministic_fixture",
            Self::RealProvider => "real_provider",
        }
    }
}

/// Granularity at which a Decapod kernel operation boundary is enforced behind
/// Pincher's governed-run port (`DecapodLabs/pincher#12`, `DecapodLabs/decapod#2273`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KernelBoundaryScope {
    /// Executed once per governed run lifecycle setup (compatibility, discovery,
    /// authorized Local initialization, session acquisition, prompt admission,
    /// exclusive task claim, and isolated workspace creation).
    PerRun,
    /// Executed before consequential inference or repository-mutating effects
    /// (custody verification, scoped context resolution, interlock evaluation,
    /// and approval status checks).
    PerConsequentialAction,
    /// Bound to an exact Git commit + working-tree digest (`validate.run` and
    /// `obtain_proof` canonical receipt / freshness verification).
    PerExactCandidate,
}

/// Declarative entry describing the ordered sequence and dependencies of
/// Decapod kernel operations invoked behind `DecapodControlPlane` (`#2273`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KernelOperationSpec {
    pub step: u8,
    pub port_method: &'static str,
    pub decapod_op: &'static str,
    pub boundary: KernelBoundaryScope,
    pub depends_on: &'static [&'static str],
    pub authoritative_owner: &'static str,
}

/// Canonical ordered sequence of Decapod kernel operations behind Pincher's
/// governed-run port, explicitly separating per-run, per-consequential-action,
/// and per-exact-candidate boundaries (`#12`, `#2273`).
pub fn governed_run_operation_sequence() -> Vec<KernelOperationSpec> {
    vec![
        KernelOperationSpec {
            step: 1,
            port_method: "negotiate_compatibility",
            decapod_op: "negotiate_library_compatibility / interop.manifest",
            boundary: KernelBoundaryScope::PerRun,
            depends_on: &[],
            authoritative_owner: "decapod::core::library_seam",
        },
        KernelOperationSpec {
            step: 2,
            port_method: "discover_project",
            decapod_op: "discover_project_library",
            boundary: KernelBoundaryScope::PerRun,
            depends_on: &["negotiate_compatibility"],
            authoritative_owner: "decapod::core::library_seam",
        },
        KernelOperationSpec {
            step: 3,
            port_method: "initialize_project_authorized",
            decapod_op: "initialize_project_library",
            boundary: KernelBoundaryScope::PerRun,
            depends_on: &["discover_project"],
            authoritative_owner: "decapod::core::library_seam",
        },
        KernelOperationSpec {
            step: 4,
            port_method: "acquire_session",
            decapod_op: "acquire_session_library / session acquire",
            boundary: KernelBoundaryScope::PerRun,
            depends_on: &["negotiate_compatibility"],
            authoritative_owner: "decapod::core::session",
        },
        KernelOperationSpec {
            step: 5,
            port_method: "evaluate_prompt",
            decapod_op: "evaluate_prompt_library / eval --stdin",
            boundary: KernelBoundaryScope::PerRun,
            depends_on: &[],
            authoritative_owner: "decapod::core::agent_eval",
        },
        KernelOperationSpec {
            step: 6,
            port_method: "create_and_claim_task",
            decapod_op: "todo.add -> todo.claim",
            boundary: KernelBoundaryScope::PerRun,
            depends_on: &["acquire_session"],
            authoritative_owner: "decapod::core::todo",
        },
        KernelOperationSpec {
            step: 7,
            port_method: "ensure_isolated_workspace",
            decapod_op: "workspace.ensure",
            boundary: KernelBoundaryScope::PerRun,
            depends_on: &["create_and_claim_task"],
            authoritative_owner: "decapod::core::workspace",
        },
        KernelOperationSpec {
            step: 8,
            port_method: "DecapodControlPlane::validate_custody",
            decapod_op: "workspace.status -> agent.init -> todo.list",
            boundary: KernelBoundaryScope::PerConsequentialAction,
            depends_on: &["ensure_isolated_workspace"],
            authoritative_owner: "decapod::core::workspace + decapod::core::todo",
        },
        KernelOperationSpec {
            step: 9,
            port_method: "DecapodControlPlane::resolve_context",
            decapod_op: "context.resolve",
            boundary: KernelBoundaryScope::PerConsequentialAction,
            depends_on: &["DecapodControlPlane::validate_custody"],
            authoritative_owner: "decapod::core::context",
        },
        KernelOperationSpec {
            step: 10,
            port_method: "DecapodControlPlane::evaluate_interlocks",
            decapod_op: "workspace.status + envelope blockers/interlocks",
            boundary: KernelBoundaryScope::PerConsequentialAction,
            depends_on: &["DecapodControlPlane::resolve_context"],
            authoritative_owner: "decapod::core::rpc",
        },
        KernelOperationSpec {
            step: 11,
            port_method: "DecapodControlPlane::approval_status",
            decapod_op: "envelope approval/decision gates",
            boundary: KernelBoundaryScope::PerConsequentialAction,
            depends_on: &["DecapodControlPlane::evaluate_interlocks"],
            authoritative_owner: "decapod::core::rpc",
        },
        KernelOperationSpec {
            step: 12,
            port_method: "DecapodControlPlane::validate",
            decapod_op: "validate.run (bound to pre/post candidate Git snapshot)",
            boundary: KernelBoundaryScope::PerExactCandidate,
            depends_on: &["DecapodControlPlane::approval_status"],
            authoritative_owner: "decapod::core::validate",
        },
        KernelOperationSpec {
            step: 13,
            port_method: "DecapodControlPlane::obtain_proof",
            decapod_op: "candidate freshness + workspace.status + canonical ValidationReceipt readback",
            boundary: KernelBoundaryScope::PerExactCandidate,
            depends_on: &["DecapodControlPlane::validate"],
            authoritative_owner: "decapod::core::validate + decapod::core::workspace",
        },
    ]
}

/// Exact build, host, kernel, interop profile, transport, and provider-evidence
/// provenance emitted by Pincher's Decapod control-plane adapters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterProvenance {
    pub transport: DecapodTransport,
    pub pincher_version: String,
    pub decapod_kernel_version: String,
    pub interop_profile_version: String,
    pub provider_kind: ProviderEvidenceKind,
}

/// Result of creating and exclusively claiming a Decapod task via an adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCreationOutcome {
    pub task_id: String,
    pub receipt_hash: String,
}

/// Result of ensuring an isolated Decapod worktree via an adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceEnsureOutcome {
    pub branch: String,
    pub worktree_path: PathBuf,
    pub receipt_hash: String,
}

/// Structured repository probe output produced by `pincher probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlPlaneProbeReport {
    pub provenance: AdapterProvenance,
    pub repo: PathBuf,
    pub discovery_state: String,
    pub compatible: bool,
    pub kernel_version_compatible: bool,
    pub interop_profile_compatible: bool,
    pub refusal_reasons: Vec<String>,
}

/// Exact Git candidate state captured around validation so `obtain_proof`
/// refuses stale evidence if the workspace HEAD or tree changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CandidateSnapshot {
    pub head_sha: String,
    pub is_clean: bool,
    pub tree_digest: String,
}

/// Record of the exact validated candidate produced by `DecapodControlPlane::validate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedCandidateRecord {
    pub validation_ref: String,
    pub workspace_path: PathBuf,
    pub head_sha: String,
    pub tree_digest: String,
    pub passed: bool,
    pub receipt_outputs_hash: String,
    pub scope: String,
    pub publication_ready: bool,
}

/// Unpacked custody references after verifying all five binding fields exist.
#[derive(Debug, Clone)]
pub(crate) struct UnpackedCustody {
    pub session: SessionRef,
    pub task: TaskRef,
    pub work_unit: WorkUnitRef,
    pub repository: RepositoryRef,
    pub workspace: WorkspaceRef,
}

/// The qualified Decapod `#2214` RPC operations required by Pincher's governed-run port.
pub fn default_required_ops() -> Vec<String> {
    vec![
        "agent.init".to_string(),
        "todo.add".to_string(),
        "todo.claim".to_string(),
        "todo.done".to_string(),
        "todo.list".to_string(),
        "workspace.status".to_string(),
        "workspace.ensure".to_string(),
        "context.resolve".to_string(),
        "validate.run".to_string(),
        "interop.manifest".to_string(),
        "interop.negotiate".to_string(),
        "observe.specs".to_string(),
        "observe.workspace".to_string(),
        "observe.timeline".to_string(),
    ]
}

/// Build the host compatibility contract submitted to Decapod before operating
/// on a repository.
pub fn default_host_contract(
    expected_kernel_version_range: impl Into<String>,
    interop_profile_version: impl Into<String>,
) -> LibraryHostContract {
    LibraryHostContract {
        host_id: "pincher".to_string(),
        host_version: env!("CARGO_PKG_VERSION").to_string(),
        expected_kernel_version_range: expected_kernel_version_range.into(),
        interop_profile_version: interop_profile_version.into(),
        required_ops: default_required_ops(),
        optional_ops: Vec::new(),
        required_profiles: vec![
            "read-only-orientation".to_string(),
            "governed-task-execution".to_string(),
        ],
    }
}

/// Compute a lowercase hex SHA-256 digest.
pub(crate) fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Cooperative cancellation guard invoked before any I/O or control-plane call.
pub(crate) fn check_cancelled(
    cancelled: Option<&AtomicBool>,
    operation: &str,
) -> Result<(), DecapodPortError> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(DecapodPortError::Incomplete {
            operation: operation.to_string(),
            reason: "CANCELLED_PRE_EFFECT: operation cancelled cooperatively before execution"
                .to_string(),
        });
    }
    Ok(())
}

/// Verify all five mandatory custody references are present in `binding`.
pub(crate) fn unpack_custody_binding(
    binding: &CustodyBinding,
) -> Result<UnpackedCustody, DecapodPortError> {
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
    Ok(UnpackedCustody {
        session: binding.session.clone().expect("checked present"),
        task: binding.task.clone().expect("checked present"),
        work_unit: binding.work_unit.clone().expect("checked present"),
        repository: binding.repository.clone().expect("checked present"),
        workspace: binding.workspace.clone().expect("checked present"),
    })
}

/// Environment variables scrubbed before any child Git or CLI invocation.
pub(crate) const SCRUBBED_PROVIDER_ENV_VARS: &[&str] = &[
    "PINCHER_API_KEY",
    "NVIDIA_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "ANTHROPIC_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

/// Capture exact Git HEAD SHA and working-tree digest for freshness binding.
pub(crate) fn capture_candidate_snapshot(
    workspace_dir: &Path,
) -> Result<CandidateSnapshot, DecapodPortError> {
    let head_out = Command::new("git")
        .current_dir(workspace_dir)
        .args(["rev-parse", "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| DecapodPortError::Incomplete {
            operation: "candidate_snapshot".to_string(),
            reason: format!("failed to run git rev-parse HEAD: {e}"),
        })?;
    if !head_out.status.success() {
        return Err(DecapodPortError::Incomplete {
            operation: "candidate_snapshot".to_string(),
            reason: format!(
                "git rev-parse HEAD failed: {}",
                String::from_utf8_lossy(&head_out.stderr).trim()
            ),
        });
    }
    let head_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    if head_sha.is_empty() {
        return Err(DecapodPortError::Incomplete {
            operation: "candidate_snapshot".to_string(),
            reason: "git rev-parse HEAD returned empty SHA".to_string(),
        });
    }

    let status_out = Command::new("git")
        .current_dir(workspace_dir)
        .args(["status", "--porcelain=v1", "--untracked-files=all"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| DecapodPortError::Incomplete {
            operation: "candidate_snapshot".to_string(),
            reason: format!("failed to run git status: {e}"),
        })?;
    if !status_out.status.success() {
        return Err(DecapodPortError::Incomplete {
            operation: "candidate_snapshot".to_string(),
            reason: format!(
                "git status failed: {}",
                String::from_utf8_lossy(&status_out.stderr).trim()
            ),
        });
    }
    let status_raw = String::from_utf8_lossy(&status_out.stdout);
    let mut relevant_lines = Vec::new();
    for line in status_raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Ignore ephemeral runtime lock/db paths if a fixture lacks a full .gitignore.
        let path_part = line.get(3..).unwrap_or(trimmed).trim();
        if path_part.starts_with(".decapod/data") || path_part.starts_with(".decapod/workspaces") {
            continue;
        }
        relevant_lines.push(line.to_string());
    }
    let is_clean = relevant_lines.is_empty();

    // Include unstaged diff content hash so in-place edits to an already-dirty
    // file are also detected as tree changes.
    let diff_out = Command::new("git")
        .current_dir(workspace_dir)
        .args(["diff", "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .ok();
    let diff_text = diff_out
        .as_ref()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();

    let tree_digest = sha256_hex(&format!(
        "head:{head_sha}\nstatus:{}\ndiff:{diff_text}",
        relevant_lines.join("\n")
    ));

    Ok(CandidateSnapshot {
        head_sha,
        is_clean,
        tree_digest,
    })
}

/// Cross-check any canonical Decapod `ValidationReceipt` persisted in the
/// worktree against `expected_head_sha`. If a canonical receipt exists on disk
/// and its `git_revision` does not match `expected_head_sha`, fail closed as
/// stale evidence.
pub(crate) fn verify_canonical_receipt_if_present(
    workspace_dir: &Path,
    expected_head_sha: &str,
) -> Result<Option<String>, DecapodPortError> {
    let receipt =
        crate::kernel_adapter::read_canonical_validation_receipt(workspace_dir).map_err(|err| {
            DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason: format!("failed reading canonical Decapod ValidationReceipt: {err}"),
            }
        })?;
    if let Some(rec) = receipt {
        if rec.git_revision != expected_head_sha {
            return Err(DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason: format!(
                    "STALE_EVIDENCE: canonical ValidationReceipt revision {} does not match workspace HEAD {}",
                    rec.git_revision, expected_head_sha
                ),
            });
        }
        return Ok(Some(rec.receipt_hash));
    }
    Ok(None)
}

/// Inspect Decapod's authoritative `todo.list` JSON payload to verify that
/// `task_id` exists and is claimed/owned by `expected_agent_id`.
pub(crate) fn verify_task_ownership_in_list(
    todo_list_value: &Value,
    task_id: &str,
    expected_agent_id: &str,
) -> Result<(), String> {
    let items = todo_list_value
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| {
            todo_list_value
                .get("result")
                .and_then(|r| r.get("items"))
                .and_then(Value::as_array)
        })
        .or_else(|| {
            todo_list_value
                .get("result")
                .and_then(|r| r.get("tasks"))
                .and_then(Value::as_array)
        })
        .or_else(|| todo_list_value.get("tasks").and_then(Value::as_array))
        .ok_or_else(|| "Decapod todo.list payload missing items array".to_string())?;

    let item = items
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(task_id))
        .ok_or_else(|| format!("task '{task_id}' does not exist in Decapod todo store"))?;

    let assigned_to = item
        .get("assigned_to")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let owner = item
        .get("owner")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let owners_array_has_actor =
        item.get("owners")
            .and_then(Value::as_array)
            .is_some_and(|owners| {
                owners
                    .iter()
                    .any(|o| o.get("agent_id").and_then(Value::as_str) == Some(expected_agent_id))
            });

    let effective_owner = assigned_to.or(owner);
    match effective_owner {
        Some(actual) if actual == expected_agent_id => Ok(()),
        Some(actual) => Err(format!(
            "task '{task_id}' is owned by '{actual}', not caller '{expected_agent_id}'"
        )),
        None if owners_array_has_actor => Ok(()),
        None => Err(format!(
            "task '{task_id}' is unclaimed; exclusive claim by '{expected_agent_id}' is required"
        )),
    }
}

/// Inspect Decapod's authoritative RPC response JSON (`blocked_by`, `interlock`,
/// `advisory`) and return the corresponding [`InterlockDecision`].
///
/// Never suppresses a Decapod blocker or invents approval.
pub(crate) fn evaluate_rpc_interlocks(envelope: &Value) -> InterlockDecision {
    if let Some(interlock) = envelope.get("interlock").filter(|v| !v.is_null()) {
        let blocking = interlock
            .get("blocking")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if blocking {
            let code = interlock
                .get("code")
                .or_else(|| interlock.get("id"))
                .or_else(|| interlock.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("decapod_interlock");
            let message = interlock
                .get("message")
                .or_else(|| interlock.get("reason"))
                .or_else(|| interlock.get("resolve_hint"))
                .and_then(Value::as_str)
                .unwrap_or("resolve the blocking Decapod interlock");
            return InterlockDecision::Block {
                reference: ApprovalInterlockRef::new(format!("interlock:{code}"))
                    .expect("non-empty interlock ref"),
                remediation: Remediation::new(message),
            };
        }
    }

    if let Some(blockers) = envelope.get("blocked_by").and_then(Value::as_array)
        && let Some(first) = blockers.first()
    {
        let kind = first
            .get("kind")
            .or_else(|| first.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("blocker");
        let hint = first
            .get("resolve_hint")
            .or_else(|| first.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("resolve the Decapod blocker before continuing");
        return InterlockDecision::Block {
            reference: ApprovalInterlockRef::new(format!("blocker:{kind}"))
                .expect("non-empty blocker ref"),
            remediation: Remediation::new(hint),
        };
    }

    let advisory = envelope
        .get("advisory")
        .filter(|v| !v.is_null())
        .map(|adv| {
            let tag = adv
                .get("code")
                .or_else(|| adv.get("id"))
                .or_else(|| adv.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("decapod_advisory");
            AdvisoryEvidence {
                reference: ApprovalInterlockRef::new(format!("advisory:{tag}")).ok(),
            }
        });

    InterlockDecision::Allow { advisory }
}

/// Inspect Decapod's authoritative RPC response JSON (`blocked_by`, `interlock`,
/// `approval`, `decision_gates`) and return the corresponding [`ApprovalStatus`].
///
/// Never invents `ApprovalStatus::Granted`; only returns `Granted` when Decapod
/// itself explicitly supplies an authoritative granted approval receipt.
pub(crate) fn evaluate_rpc_approval_status(envelope: &Value) -> ApprovalStatus {
    // 1. Explicit approval object from Decapod, if present.
    if let Some(approval) = envelope
        .get("approval")
        .or_else(|| envelope.get("result").and_then(|r| r.get("approval")))
        .filter(|v| !v.is_null())
    {
        let status = approval
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let ref_id = approval
            .get("id")
            .or_else(|| approval.get("receipt_id"))
            .or_else(|| approval.get("reference"))
            .and_then(Value::as_str)
            .unwrap_or("decapod_approval");
        let message = approval
            .get("message")
            .or_else(|| approval.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("resolve the Decapod approval requirement");
        match status.as_str() {
            "denied" | "rejected" => {
                return ApprovalStatus::Denied {
                    reference: ApprovalInterlockRef::new(format!("approval:{ref_id}"))
                        .expect("non-empty approval ref"),
                    remediation: Remediation::new(message),
                };
            }
            "pending" | "required" | "awaiting_approval" => {
                return ApprovalStatus::Pending {
                    reference: ApprovalInterlockRef::new(format!("approval:{ref_id}"))
                        .expect("non-empty approval ref"),
                    remediation: Remediation::new(message),
                };
            }
            "granted" | "approved" => {
                if let Ok(evidence_ref) = ApprovalEvidenceRef::new(ref_id) {
                    return ApprovalStatus::Granted {
                        evidence: ApprovalEvidence {
                            reference: evidence_ref,
                        },
                    };
                }
            }
            _ => {}
        }
    }

    // 2. Approval blockers surfaced via `blocked_by`.
    if let Some(blockers) = envelope.get("blocked_by").and_then(Value::as_array) {
        for blocker in blockers {
            let kind = blocker
                .get("kind")
                .or_else(|| blocker.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if kind.contains("approval") || kind.contains("decision_gate") {
                let message = blocker
                    .get("resolve_hint")
                    .or_else(|| blocker.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("obtain Decapod approval before continuing");
                let reference = ApprovalInterlockRef::new(format!("approval:{kind}"))
                    .expect("non-empty approval ref");
                if kind.contains("denied") || kind.contains("rejected") {
                    return ApprovalStatus::Denied {
                        reference,
                        remediation: Remediation::new(message),
                    };
                }
                return ApprovalStatus::Pending {
                    reference,
                    remediation: Remediation::new(message),
                };
            }
        }
    }

    ApprovalStatus::NotRequired
}

/// Compare two filesystem paths canonicalized when possible so symlinked
/// macOS `/var` vs `/private/var` temp paths compare equal.
pub(crate) fn paths_refer_to_same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}
