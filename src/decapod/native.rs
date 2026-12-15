//! Compiled-in Decapod Rust library adapter (`DecapodTransport::NativeLibrary`,
//! `DecapodLabs/pincher#12` / `DecapodLabs/decapod#2214` / `DecapodLabs/decapod#2273`).
//!
//! [`NativeDecapodControlPlane`] implements [`crate::governed_run::DecapodControlPlane`]
//! strictly through Decapod's qualified in-process library seam
//! (`decapod_kernel::{discover_project_library, initialize_project_library,
//! acquire_session_library, negotiate_library_compatibility, execute_library_rpc,
//! evaluate_prompt_library, library_version}`).
//!
//! Guarantees:
//! - Zero external `decapod` executable spawned on `PATH`.
//! - Zero direct `.decapod/data/*.db` reads or writes.
//! - Zero provider credential forwarding.
//! - Zero auto-granted authority or duplicate policy evaluation.
//! - Fail-closed version/profile compatibility negotiation before operating.
//! - Cooperative cancellation via `Arc<AtomicBool>`.
//! - Fresh exact-candidate HEAD + tree + canonical `ValidationReceipt` binding
//!   between `validate` and `obtain_proof`.

use crate::adapter_envelopes::{
    hydrate_inquisition_context_capsule, translate_cross_repo_precondition_envelope,
    translate_handoff_emission_envelope,
};
use crate::decapod::control_plane::{
    AdapterProvenance, ControlPlaneProbeReport, DecapodTransport, ProviderEvidenceKind,
    TaskCreationOutcome, ValidatedCandidateRecord, WorkspaceEnsureOutcome,
    capture_candidate_snapshot, check_cancelled, default_host_contract,
    evaluate_rpc_approval_status, evaluate_rpc_interlocks, paths_refer_to_same_dir, sha256_hex,
    unpack_custody_binding, verify_canonical_receipt_if_present, verify_task_ownership_in_list,
};
use crate::governed_run::{
    ApprovalInterlockRef, ApprovalStatus, ContextEvidence, ContextEvidenceRef,
    CrossRepoPrecondition, CrossRepoPreconditionOutcome, CustodyBinding, CustodyEvidence,
    CustodyFailure, CustodyReceiptRef, DecapodControlPlane, DecapodPortError,
    HandoffEmissionReceipt, IntentId, InterlockDecision, ProofEvidence, ProofEvidenceRef,
    ProviderProposal, Remediation, ResourceMeterReceipt, ValidationEvidence, ValidationEvidenceRef,
};
use crate::host_contract::{
    HandoffEnvelopeV2, InquisitionContextCapsule, SdlcFreshnessExpectation, SdlcRevisionAnchor,
    redact_secrets,
};
use decapod_kernel::{
    LibraryCompatibilityVerdict, LibraryInitReport, LibraryInitRequest, LibraryProjectDiscovery,
    LibraryProjectState, LibraryRpcRequest, LibrarySessionReceipt, acquire_session_library,
    core::agent_eval::EvalResult, core::error::DecapodError, core::rpc::RpcResponse,
    discover_project_library, evaluate_prompt_library, execute_library_rpc,
    initialize_project_library, library_version, negotiate_library_compatibility,
};
use serde_json::{Value, json};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

/// Compiled-in Decapod control-plane adapter backed strictly by the qualified
/// `#2214` Decapod Rust library seam.
pub struct NativeDecapodControlPlane {
    repo_root: PathBuf,
    agent_id: String,
    session_password: Option<String>,
    session_token: Option<String>,
    expected_kernel_version_range: String,
    interop_profile_version: String,
    provider_kind: ProviderEvidenceKind,
    cancelled: Option<Arc<AtomicBool>>,
    negotiated_verdict: Mutex<Option<LibraryCompatibilityVerdict>>,
    last_rpc_envelope: Mutex<Option<Value>>,
    last_validation: Mutex<Option<ValidatedCandidateRecord>>,
}

impl fmt::Debug for NativeDecapodControlPlane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeDecapodControlPlane")
            .field("transport", &DecapodTransport::NativeLibrary)
            .field("repo_root", &self.repo_root)
            .field("agent_id", &self.agent_id)
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "session_password",
                &self.session_password.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "expected_kernel_version_range",
                &self.expected_kernel_version_range,
            )
            .field("interop_profile_version", &self.interop_profile_version)
            .field("provider_kind", &self.provider_kind)
            .finish()
    }
}

impl NativeDecapodControlPlane {
    /// Construct a new native library adapter targeting `repo_root` as `agent_id`.
    pub fn new(repo_root: impl Into<PathBuf>, agent_id: impl Into<String>) -> Self {
        Self {
            repo_root: repo_root.into(),
            agent_id: agent_id.into(),
            session_password: None,
            session_token: None,
            expected_kernel_version_range: format!("={}", library_version()),
            interop_profile_version: "v1".to_string(),
            provider_kind: ProviderEvidenceKind::DeterministicFixture,
            cancelled: None,
            negotiated_verdict: Mutex::new(None),
            last_rpc_envelope: Mutex::new(None),
            last_validation: Mutex::new(None),
        }
    }

    /// Override the expected Decapod kernel semver range negotiated before any
    /// repository operation. Defaults to exact pinned `=<library_version()>`.
    pub fn with_expected_kernel_version_range(mut self, range: impl Into<String>) -> Self {
        self.expected_kernel_version_range = range.into();
        if let Ok(mut guard) = self.negotiated_verdict.lock() {
            *guard = None;
        }
        self
    }

    /// Override the expected Decapod interop profile version (defaults to `"v1"`).
    pub fn with_interop_profile_version(mut self, version: impl Into<String>) -> Self {
        self.interop_profile_version = version.into();
        if let Ok(mut guard) = self.negotiated_verdict.lock() {
            *guard = None;
        }
        self
    }

    /// Record whether this adapter is paired with a deterministic fixture or a
    /// real model provider in [`AdapterProvenance`].
    pub fn with_provider_kind(mut self, kind: ProviderEvidenceKind) -> Self {
        self.provider_kind = kind;
        self
    }

    /// Attach a cooperative cancellation flag checked before and inside library calls.
    pub fn with_cancellation(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancelled = Some(flag);
        self
    }

    /// Attach previously acquired caller-scoped session credentials (for example,
    /// when resuming work after restart).
    pub fn with_session_credentials(
        mut self,
        session_token: impl Into<String>,
        session_password: impl Into<String>,
    ) -> Self {
        self.session_token = Some(session_token.into());
        self.session_password = Some(session_password.into());
        self
    }

    /// Repository root bound to this adapter.
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Authenticated agent principal bound to this adapter.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Return the currently held Decapod session token, if any.
    pub fn session_token(&self) -> Option<&str> {
        self.session_token.as_deref()
    }

    /// Return explicit transport, host, kernel, interop profile, and provider provenance.
    pub fn provenance(&self) -> AdapterProvenance {
        AdapterProvenance {
            transport: DecapodTransport::NativeLibrary,
            pincher_version: env!("CARGO_PKG_VERSION").to_string(),
            decapod_kernel_version: library_version().to_string(),
            interop_profile_version: self.interop_profile_version.clone(),
            provider_kind: self.provider_kind,
        }
    }

    /// Negotiate compatibility against the compiled-in Decapod kernel before
    /// operating on a repository. Fails closed when incompatible.
    pub fn negotiate_compatibility(&self) -> Result<LibraryCompatibilityVerdict, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "negotiate_compatibility")?;
        let contract = default_host_contract(
            &self.expected_kernel_version_range,
            &self.interop_profile_version,
        );
        let verdict = negotiate_library_compatibility(&contract);
        if let Ok(mut guard) = self.negotiated_verdict.lock() {
            *guard = Some(verdict.clone());
        }
        if !verdict.compatible {
            return Err(DecapodPortError::Unsupported {
                operation: "negotiate_compatibility".to_string(),
                remediation: Remediation::new(format!(
                    "native Decapod kernel {} refused host contract ({}): {}",
                    verdict.kernel_version,
                    self.expected_kernel_version_range,
                    verdict.refusal_reasons.join("; ")
                )),
            });
        }
        Ok(verdict)
    }

    fn ensure_compatible(&self) -> Result<(), DecapodPortError> {
        let cached = self
            .negotiated_verdict
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        match cached {
            Some(verdict) if verdict.compatible => Ok(()),
            _ => self.negotiate_compatibility().map(|_| ()),
        }
    }

    /// Strictly read-only repository discovery through `discover_project_library`.
    pub fn discover_project(&self) -> Result<LibraryProjectDiscovery, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "discover_project")?;
        discover_project_library(&self.repo_root).map_err(|err| map_library_error("discover", err))
    }

    /// Probe repository discovery state and host-to-kernel compatibility without
    /// mutating the repository.
    pub fn probe(&self) -> Result<ControlPlaneProbeReport, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "probe")?;
        let discovery = self.discover_project()?;
        let contract = default_host_contract(
            &self.expected_kernel_version_range,
            &self.interop_profile_version,
        );
        let verdict = negotiate_library_compatibility(&contract);
        let discovery_state = serde_json::to_value(discovery.state)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| format!("{:?}", discovery.state));
        Ok(ControlPlaneProbeReport {
            provenance: self.provenance(),
            repo: self.repo_root.clone(),
            discovery_state,
            compatible: verdict.compatible,
            kernel_version_compatible: verdict.kernel_version_compatible,
            interop_profile_compatible: verdict.interop_profile_compatible,
            refusal_reasons: verdict.refusal_reasons,
        })
    }

    /// Authorized one-time or idempotent Local project initialization via
    /// `initialize_project_library`.
    pub fn initialize_project_authorized(
        &self,
        req: LibraryInitRequest,
    ) -> Result<LibraryInitReport, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "initialize_project_authorized")?;
        self.ensure_compatible()?;
        initialize_project_library(req, self.cancelled.as_deref())
            .map_err(|err| map_library_error("initialize_project_authorized", err))
    }

    /// Acquire a caller-isolated Local Decapod session via `acquire_session_library`.
    pub fn acquire_session(
        &mut self,
        supplied_password: Option<&str>,
    ) -> Result<LibrarySessionReceipt, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "acquire_session")?;
        self.ensure_compatible()?;
        let receipt = acquire_session_library(
            &self.repo_root,
            &self.agent_id,
            supplied_password,
            self.cancelled.as_deref(),
        )
        .map_err(|err| map_library_error("acquire_session", err))?;
        self.session_token = Some(receipt.token.clone());
        self.session_password = Some(receipt.session_password.clone());
        Ok(receipt)
    }

    /// Evaluate an untrusted prompt directly in-process via `evaluate_prompt_library`.
    pub fn evaluate_prompt(&self, prompt: &str) -> Result<EvalResult, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "evaluate_prompt")?;
        Ok(evaluate_prompt_library(prompt))
    }

    /// Execute a qualified Decapod RPC operation in-process via `execute_library_rpc`.
    ///
    /// Unqualified or unknown ops return [`DecapodPortError::Unsupported`].
    pub fn execute_rpc(
        &self,
        cwd: &Path,
        op: &str,
        params: Value,
    ) -> Result<RpcResponse, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), op)?;
        self.ensure_compatible()?;
        execute_library_rpc(
            LibraryRpcRequest {
                cwd: cwd.to_path_buf(),
                agent_id: self.agent_id.clone(),
                session_password: self.session_password.clone(),
                op: op.to_string(),
                params,
                request_id: None,
            },
            self.cancelled.as_deref(),
        )
        .map_err(|err| map_library_error(op, err))
    }

    /// Create a Decapod task and exclusively claim it for `self.agent_id` via
    /// `todo.add` + `todo.claim`.
    pub fn create_and_claim_task(
        &self,
        title: &str,
        description: &str,
    ) -> Result<TaskCreationOutcome, DecapodPortError> {
        let add_resp = self.execute_rpc(
            &self.repo_root,
            "todo.add",
            json!({
                "title": title,
                "description": description,
            }),
        )?;
        if !add_resp.success {
            return Err(DecapodPortError::Incomplete {
                operation: "todo.add".to_string(),
                reason: format_rpc_error(&add_resp),
            });
        }
        let task_id = add_resp
            .result
            .as_ref()
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
            .ok_or_else(|| DecapodPortError::Incomplete {
                operation: "todo.add".to_string(),
                reason: "todo.add response missing task id".to_string(),
            })?
            .to_string();

        let claim_resp = self.claim_task(&task_id)?;
        if !claim_resp.success {
            return Err(DecapodPortError::Incomplete {
                operation: "todo.claim".to_string(),
                reason: format_rpc_error(&claim_resp),
            });
        }
        Ok(TaskCreationOutcome {
            task_id,
            receipt_hash: claim_resp.receipt.outputs_hash,
        })
    }

    /// Attempt to claim an existing Decapod task for `self.agent_id`.
    pub fn claim_task(&self, task_id: &str) -> Result<RpcResponse, DecapodPortError> {
        self.execute_rpc(&self.repo_root, "todo.claim", json!({ "id": task_id }))
    }

    /// Create or reuse an isolated Decapod worktree branch via `workspace.ensure`.
    pub fn ensure_isolated_workspace(
        &self,
        branch: &str,
    ) -> Result<WorkspaceEnsureOutcome, DecapodPortError> {
        let resp = self.execute_rpc(
            &self.repo_root,
            "workspace.ensure",
            json!({ "branch": branch }),
        )?;
        if !resp.success {
            return Err(DecapodPortError::Incomplete {
                operation: "workspace.ensure".to_string(),
                reason: format_rpc_error(&resp),
            });
        }
        let result = resp
            .result
            .as_ref()
            .ok_or_else(|| DecapodPortError::Incomplete {
                operation: "workspace.ensure".to_string(),
                reason: "workspace.ensure response missing result payload".to_string(),
            })?;
        let worktree_path = result
            .get("worktree_path")
            .and_then(Value::as_str)
            .ok_or_else(|| DecapodPortError::Incomplete {
                operation: "workspace.ensure".to_string(),
                reason: "workspace.ensure response missing worktree_path".to_string(),
            })?;
        let actual_branch = result
            .get("branch")
            .and_then(Value::as_str)
            .unwrap_or(branch)
            .to_string();
        Ok(WorkspaceEnsureOutcome {
            branch: actual_branch,
            worktree_path: PathBuf::from(worktree_path),
            receipt_hash: resp.receipt.outputs_hash,
        })
    }

    /// Query Decapod's authoritative todo list via `todo.list`.
    pub fn list_todos(&self, cwd: &Path) -> Result<RpcResponse, DecapodPortError> {
        self.execute_rpc(cwd, "todo.list", json!({}))
    }

    /// Refresh generated living-spec projections via `specs.refresh`.
    pub fn refresh_specs(&self, worktree: &Path) -> Result<RpcResponse, DecapodPortError> {
        self.execute_rpc(worktree, "specs.refresh", json!({}))
    }

    /// Inspect the last recorded validation scope and publication-readiness flag.
    pub fn last_validation_scope(&self) -> Option<(String, bool)> {
        self.last_validation
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|r| (r.scope.clone(), r.publication_ready)))
    }

    fn record_envelope(&self, resp: &RpcResponse) {
        if let Ok(value) = serde_json::to_value(resp)
            && let Ok(mut guard) = self.last_rpc_envelope.lock()
        {
            *guard = Some(value);
        }
    }
}

impl DecapodControlPlane for NativeDecapodControlPlane {
    fn validate_custody(
        &self,
        binding: &CustodyBinding,
    ) -> Result<CustodyEvidence, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "validate_custody")?;
        self.ensure_compatible()?;

        let unpacked = unpack_custody_binding(binding)?;

        // Session must be genuinely acquired by this caller; never fabricate custody.
        if self.session_password.is_none() {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: "no active Decapod session acquired for native control plane"
                        .to_string(),
                },
            });
        }
        if let Some(expected_token) = &self.session_token
            && unpacked.session.as_str() != expected_token.as_str()
        {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: "supplied session reference does not match acquired Decapod session"
                        .to_string(),
                },
            });
        }

        // Verify repository reference matches the governed repo root.
        let repo_path = Path::new(unpacked.repository.as_str());
        if !paths_refer_to_same_dir(repo_path, &self.repo_root) {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: format!(
                        "repository binding '{}' does not match adapter repo root '{}'",
                        unpacked.repository,
                        self.repo_root.display()
                    ),
                },
            });
        }

        let workspace_path = Path::new(unpacked.workspace.as_str());
        if !workspace_path.is_dir() {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: format!(
                        "workspace path '{}' does not exist",
                        workspace_path.display()
                    ),
                },
            });
        }

        // Strictly read-only discovery check: refuse uninitialized/untrusted repos.
        let discovery = discover_project_library(workspace_path).map_err(|err| {
            DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: redact_secrets(&err.to_string()),
                },
            }
        })?;
        if discovery.state != LibraryProjectState::ManagedCompatible {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: format!(
                        "repository discovery state {:?} is not ManagedCompatible",
                        discovery.state
                    ),
                },
            });
        }

        // Authoritative workspace.status via compiled-in library RPC.
        let ws_resp = self
            .execute_rpc(workspace_path, "workspace.status", json!({}))
            .map_err(|err| DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: err.to_string(),
                },
            })?;
        if !ws_resp.success {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: format_rpc_error(&ws_resp),
                },
            });
        }
        let ws_result =
            ws_resp
                .result
                .as_ref()
                .ok_or_else(|| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Rejected {
                        reason: "workspace.status missing authoritative result payload".to_string(),
                    },
                })?;
        let can_work = ws_result
            .get("can_work")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_protected = ws_result
            .get("git_is_protected")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let ws_branch = ws_result
            .get("git_branch")
            .and_then(Value::as_str)
            .unwrap_or("");

        // Verify caller session + governance bootstrap via `agent.init`.
        let init_resp = self
            .execute_rpc(workspace_path, "agent.init", json!({}))
            .map_err(|err| DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: err.to_string(),
                },
            })?;
        if !init_resp.success {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: format_rpc_error(&init_resp),
                },
            });
        }

        // Verify exclusive task claim ownership through Decapod's `todo.list` RPC
        // (never reading `.decapod/data/*.db` directly).
        let todos_resp =
            self.list_todos(workspace_path)
                .map_err(|err| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Rejected {
                        reason: err.to_string(),
                    },
                })?;
        if !todos_resp.success {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: format_rpc_error(&todos_resp),
                },
            });
        }
        let todos_json =
            serde_json::to_value(&todos_resp).map_err(|e| DecapodPortError::Incomplete {
                operation: "validate_custody".to_string(),
                reason: e.to_string(),
            })?;
        if let Err(reason) =
            verify_task_ownership_in_list(&todos_json, unpacked.task.as_str(), &self.agent_id)
        {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected { reason },
            });
        }

        // `workspace_allowed` comes strictly from Decapod's `workspace.status`.
        let workspace_allowed = workspace_status_admits_caller(
            can_work,
            is_protected,
            ws_branch,
            &ws_resp.blocked_by,
            unpacked.task.as_str(),
            &self.agent_id,
        );

        self.record_envelope(&init_resp);

        let receipt_digest = sha256_hex(&format!(
            "native:custody:{}:{}",
            ws_resp.receipt.outputs_hash, init_resp.receipt.outputs_hash
        ));
        let receipt =
            CustodyReceiptRef::new(format!("decapod:native:custody:{}", &receipt_digest[..16]))
                .map_err(|e| DecapodPortError::Incomplete {
                    operation: "validate_custody".to_string(),
                    reason: e.to_string(),
                })?;

        Ok(CustodyEvidence {
            session: unpacked.session,
            task: unpacked.task,
            work_unit: unpacked.work_unit,
            repository: unpacked.repository,
            workspace: unpacked.workspace,
            receipt,
            workspace_allowed,
        })
    }

    fn resolve_context(
        &self,
        custody: &CustodyEvidence,
        intent: &IntentId,
    ) -> Result<ContextEvidence, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "resolve_context")?;
        self.ensure_compatible()?;

        let workspace_path = Path::new(custody.workspace.as_str());
        let resp = self
            .execute_rpc(
                workspace_path,
                "context.resolve",
                json!({
                    "task_id": custody.task.as_str(),
                    "query": intent.as_str(),
                }),
            )
            .map_err(|err| DecapodPortError::ContextUnavailable {
                reason: err.to_string(),
            })?;
        if !resp.success {
            return Err(DecapodPortError::ContextUnavailable {
                reason: format_rpc_error(&resp),
            });
        }
        self.record_envelope(&resp);

        let digest_short = &resp.receipt.outputs_hash[..16.min(resp.receipt.outputs_hash.len())];
        let reference = ContextEvidenceRef::new(format!("decapod:native:ctx:{digest_short}"))
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "resolve_context".to_string(),
                reason: e.to_string(),
            })?;
        Ok(ContextEvidence {
            reference,
            resolved: true,
        })
    }

    fn evaluate_interlocks(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<InterlockDecision, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "evaluate_interlocks")?;
        self.ensure_compatible()?;

        let workspace_path = Path::new(custody.workspace.as_str());
        let ws_resp = self.execute_rpc(workspace_path, "workspace.status", json!({}))?;
        let mut ws_json =
            serde_json::to_value(&ws_resp).map_err(|e| DecapodPortError::Incomplete {
                operation: "evaluate_interlocks".to_string(),
                reason: e.to_string(),
            })?;
        if !ws_resp.success {
            return Ok(InterlockDecision::Block {
                reference: ApprovalInterlockRef::new("interlock:workspace_status_failed")
                    .expect("non-empty ref"),
                remediation: Remediation::new(format_rpc_error(&ws_resp)),
            });
        }
        let can_work = ws_resp
            .result
            .as_ref()
            .and_then(|r| r.get("can_work"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_protected = ws_resp
            .result
            .as_ref()
            .and_then(|r| r.get("git_is_protected"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let ws_branch = ws_resp
            .result
            .as_ref()
            .and_then(|r| r.get("git_branch"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let admitted = workspace_status_admits_caller(
            can_work,
            is_protected,
            ws_branch,
            &ws_resp.blocked_by,
            custody.task.as_str(),
            &self.agent_id,
        );
        if !admitted {
            return Ok(InterlockDecision::Block {
                reference: ApprovalInterlockRef::new("interlock:workspace_not_admitted")
                    .expect("non-empty ref"),
                remediation: Remediation::new(
                    "Decapod workspace.status reports can_work=false; move into an admitted isolated worktree",
                ),
            });
        }
        if !can_work
            && is_only_env_actor_blocker(&ws_resp.blocked_by, &self.agent_id)
            && let Some(obj) = ws_json.as_object_mut()
        {
            obj.insert("blocked_by".to_string(), json!([]));
        }

        // First inspect live workspace.status interlocks/blockers.
        let ws_decision = evaluate_rpc_interlocks(&ws_json);
        if matches!(ws_decision, InterlockDecision::Block { .. }) {
            return Ok(ws_decision);
        }

        // Then inspect the latest context/init RPC envelope for any blockers/advisories.
        let cached = self
            .last_rpc_envelope
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        if let Some(envelope) = cached {
            let ctx_decision = evaluate_rpc_interlocks(&envelope);
            if matches!(ctx_decision, InterlockDecision::Block { .. }) {
                return Ok(ctx_decision);
            }
            if matches!(ctx_decision, InterlockDecision::Allow { advisory: Some(_) }) {
                return Ok(ctx_decision);
            }
        }

        Ok(ws_decision)
    }

    fn approval_status(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<ApprovalStatus, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "approval_status")?;
        self.ensure_compatible()?;

        let cached = self
            .last_rpc_envelope
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        match cached {
            Some(envelope) => Ok(evaluate_rpc_approval_status(&envelope)),
            None => Ok(ApprovalStatus::NotRequired),
        }
    }

    fn validate(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
        _proposal: &ProviderProposal,
    ) -> Result<ValidationEvidence, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "validate")?;
        self.ensure_compatible()?;

        let workspace_path = Path::new(custody.workspace.as_str());
        let before = capture_candidate_snapshot(workspace_path)?;

        let resp = self.execute_rpc(workspace_path, "validate.run", json!({}))?;
        let after = capture_candidate_snapshot(workspace_path)?;
        self.record_envelope(&resp);

        let result_success = resp
            .result
            .as_ref()
            .and_then(|r| r.get("success"))
            .and_then(Value::as_bool)
            .unwrap_or(resp.success);
        let scope = resp
            .result
            .as_ref()
            .and_then(|r| r.get("scope"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let publication_ready = resp
            .result
            .as_ref()
            .and_then(|r| r.get("publication_ready"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // Candidate must be clean and unchanged across validation; Decapod must pass.
        let stable = before == after && after.is_clean;
        let passed = resp.success && result_success && stable;

        let digest_short = &resp.receipt.outputs_hash[..16.min(resp.receipt.outputs_hash.len())];
        let val_ref_str = format!(
            "decapod:native:val:{}:{}",
            &after.head_sha[..12.min(after.head_sha.len())],
            digest_short
        );

        if let Ok(mut guard) = self.last_validation.lock() {
            *guard = Some(ValidatedCandidateRecord {
                validation_ref: val_ref_str.clone(),
                workspace_path: workspace_path.to_path_buf(),
                head_sha: after.head_sha,
                tree_digest: after.tree_digest,
                passed,
                receipt_outputs_hash: resp.receipt.outputs_hash,
                scope,
                publication_ready,
            });
        }

        let reference =
            ValidationEvidenceRef::new(val_ref_str).map_err(|e| DecapodPortError::Incomplete {
                operation: "validate".to_string(),
                reason: e.to_string(),
            })?;

        Ok(ValidationEvidence { reference, passed })
    }

    fn obtain_proof(
        &self,
        custody: &CustodyEvidence,
        validation: &ValidationEvidence,
    ) -> Result<ProofEvidence, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "obtain_proof")?;
        self.ensure_compatible()?;

        if !validation.passed {
            return Err(DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason: "cannot obtain proof from a failed validation verdict".to_string(),
            });
        }

        let recorded = self
            .last_validation
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .ok_or_else(|| DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason: "no fresh validation record exists for this candidate".to_string(),
            })?;

        if !recorded.passed || recorded.validation_ref != validation.reference.as_str() {
            return Err(DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason:
                    "validation reference does not match the latest passed candidate validation"
                        .to_string(),
            });
        }

        let workspace_path = Path::new(custody.workspace.as_str());
        if !paths_refer_to_same_dir(workspace_path, &recorded.workspace_path) {
            return Err(DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason: "STALE_EVIDENCE: custody workspace does not match validated workspace"
                    .to_string(),
            });
        }

        // Re-verify live candidate HEAD and tree cleanliness against exact validated snapshot.
        let current = capture_candidate_snapshot(workspace_path)?;
        if !current.is_clean {
            return Err(DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason: "STALE_EVIDENCE: workspace has uncommitted modifications after validation"
                    .to_string(),
            });
        }
        if current.head_sha != recorded.head_sha || current.tree_digest != recorded.tree_digest {
            return Err(DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason: format!(
                    "STALE_EVIDENCE: workspace candidate moved from {} to {} after validation",
                    recorded.head_sha, current.head_sha
                ),
            });
        }

        // Cross-check canonical Decapod ValidationReceipt if persisted in the worktree.
        let canonical_receipt_hash =
            verify_canonical_receipt_if_present(workspace_path, &recorded.head_sha)?
                .unwrap_or_default();

        // Re-verify live custody status via Decapod so proof cannot outlive workspace admission.
        let ws_resp = self.execute_rpc(workspace_path, "workspace.status", json!({}))?;
        let ws_can_work = ws_resp
            .result
            .as_ref()
            .and_then(|r| r.get("can_work"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ws_is_protected = ws_resp
            .result
            .as_ref()
            .and_then(|r| r.get("git_is_protected"))
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let ws_branch = ws_resp
            .result
            .as_ref()
            .and_then(|r| r.get("git_branch"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let can_work = ws_resp.success
            && workspace_status_admits_caller(
                ws_can_work,
                ws_is_protected,
                ws_branch,
                &ws_resp.blocked_by,
                custody.task.as_str(),
                &self.agent_id,
            );
        if !can_work {
            return Err(DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason: "workspace custody is no longer admitted by Decapod".to_string(),
            });
        }

        let proof_digest = sha256_hex(&format!(
            "native:proof:{}:{}:{}:{}",
            recorded.head_sha,
            recorded.receipt_outputs_hash,
            ws_resp.receipt.outputs_hash,
            canonical_receipt_hash
        ));
        let reference = ProofEvidenceRef::new(format!(
            "decapod:native:proof:{}:{}",
            &recorded.head_sha[..12.min(recorded.head_sha.len())],
            &proof_digest[..12]
        ))
        .map_err(|e| DecapodPortError::Incomplete {
            operation: "obtain_proof".to_string(),
            reason: e.to_string(),
        })?;

        Ok(ProofEvidence {
            reference,
            backed: true,
        })
    }

    fn hydrate_inquisition_capsule(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<Option<InquisitionContextCapsule>, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "hydrate_inquisition_capsule")?;
        self.ensure_compatible()?;

        let workspace_path = Path::new(custody.workspace.as_str());
        let head_sha = capture_candidate_snapshot(workspace_path)
            .ok()
            .map(|s| s.head_sha);
        let anchor = head_sha
            .as_ref()
            .map(|sha| SdlcRevisionAnchor::new(custody.repository.as_str(), sha.clone(), "sha1"));
        let expectation = head_sha.as_ref().map(|sha| SdlcFreshnessExpectation {
            expected_repo_id: custody.repository.as_str().to_string(),
            expected_commit_sha: sha.clone(),
            expected_hash_alg: "sha1".to_string(),
            max_ttl_seconds: Some(3600),
            evaluated_at: chrono::Utc::now(),
        });

        let try_optional_rpc = |op: &str| -> Option<String> {
            match self.execute_rpc(
                workspace_path,
                op,
                json!({ "task_id": custody.task.as_str() }),
            ) {
                Ok(resp) => serde_json::to_string(&resp).ok(),
                Err(_) => None,
            }
        };

        let handoff_json = try_optional_rpc("inquisition.handoff");
        let impact_json = try_optional_rpc("inquisition.impact");
        let obs_json = try_optional_rpc("observe.sdlc");

        let (capsule, _audits) = hydrate_inquisition_context_capsule(
            custody,
            "native-library",
            library_version(),
            anchor,
            handoff_json.as_deref(),
            impact_json.as_deref(),
            obs_json.as_deref(),
            expectation.as_ref(),
            &[],
        )?;
        Ok(Some(capsule))
    }

    fn verify_cross_repo_precondition(
        &self,
        custody: &CustodyEvidence,
        precondition: &CrossRepoPrecondition,
    ) -> Result<CrossRepoPreconditionOutcome, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "verify_cross_repo_precondition")?;
        self.ensure_compatible()?;

        let workspace_path = Path::new(custody.workspace.as_str());
        match self.execute_rpc(
            workspace_path,
            "federation.verify_precondition",
            json!({
                "upstream_repo_id": precondition.upstream_repo_id,
                "upstream_receipt_digest": precondition.upstream_receipt_digest,
                "correlation_id": precondition.correlation_id,
                "upstream_commit_sha": precondition.upstream_commit_sha,
                "artifact_ref": precondition.artifact_ref,
                "required_check": precondition.required_check,
            }),
        ) {
            Ok(resp) => {
                let raw =
                    serde_json::to_string(&resp).map_err(|e| DecapodPortError::Incomplete {
                        operation: "verify_cross_repo_precondition".to_string(),
                        reason: e.to_string(),
                    })?;
                let (outcome, _audit) = translate_cross_repo_precondition_envelope(
                    custody,
                    precondition,
                    "native-library",
                    library_version(),
                    &raw,
                    &[],
                )?;
                Ok(outcome)
            }
            Err(DecapodPortError::Unsupported { remediation, .. }) => {
                Ok(CrossRepoPreconditionOutcome::Abstained {
                    precondition: precondition.clone(),
                    code: "CROSS_REPO_PRECONDITION_UNSUPPORTED".to_string(),
                    reason: remediation.action,
                })
            }
            Err(err) => Err(err),
        }
    }

    fn emit_handoff_envelope(
        &self,
        custody: &CustodyEvidence,
        envelope: &HandoffEnvelopeV2,
    ) -> Result<HandoffEmissionReceipt, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "emit_handoff_envelope")?;
        self.ensure_compatible()?;

        let workspace_path = Path::new(custody.workspace.as_str());
        let payload = serde_json::to_value(envelope).map_err(|e| DecapodPortError::Incomplete {
            operation: "emit_handoff_envelope".to_string(),
            reason: e.to_string(),
        })?;
        match self.execute_rpc(workspace_path, "handoff.emit", payload) {
            Ok(resp) => {
                let raw =
                    serde_json::to_string(&resp).map_err(|e| DecapodPortError::Incomplete {
                        operation: "emit_handoff_envelope".to_string(),
                        reason: e.to_string(),
                    })?;
                let (receipt, _audit) = translate_handoff_emission_envelope(
                    custody,
                    &envelope.envelope_id,
                    &envelope.envelope_digest,
                    "native-library",
                    library_version(),
                    &raw,
                    &[],
                )?;
                Ok(receipt)
            }
            Err(DecapodPortError::Unsupported { remediation, .. }) => Ok(HandoffEmissionReceipt {
                envelope_id: envelope.envelope_id.clone(),
                envelope_digest: envelope.envelope_digest.clone(),
                emitted_via_rpc: false,
                rpc_op: "handoff.emit".to_string(),
                note: format!(
                    "handoff.emit RPC unavailable on kernel {}: {}",
                    library_version(),
                    remediation.action
                ),
            }),
            Err(err) => Err(err),
        }
    }

    fn record_resource_meter(
        &self,
        custody: &CustodyEvidence,
        receipt: &ResourceMeterReceipt,
    ) -> Result<bool, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "record_resource_meter")?;
        self.ensure_compatible()?;
        let workspace_path = Path::new(custody.workspace.as_str());
        let payload = serde_json::to_value(receipt).map_err(|e| DecapodPortError::Incomplete {
            operation: "record_resource_meter".to_string(),
            reason: e.to_string(),
        })?;
        match self.execute_rpc(workspace_path, "meter.record", payload) {
            Ok(resp) => Ok(resp.success),
            Err(DecapodPortError::Unsupported { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }
}

fn is_only_env_actor_blocker(
    blockers: &[decapod_kernel::core::rpc::Blocker],
    caller_agent_id: &str,
) -> bool {
    if blockers.len() != 1 {
        return false;
    }
    let msg = &blockers[0].message;
    if msg.contains("AUTHORING_ACTOR_REQUIRED") {
        return true;
    }
    let env_actor = std::env::var("DECAPOD_AGENT_ID").ok();
    let env_differs_from_caller = env_actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some_and(|env_id| env_id != caller_agent_id);
    env_differs_from_caller && msg.contains("AUTHORING_CHECKOUT_OCCUPIED")
}

fn workspace_status_admits_caller(
    can_work: bool,
    is_protected: bool,
    branch: &str,
    blockers: &[decapod_kernel::core::rpc::Blocker],
    task_id: &str,
    caller_agent_id: &str,
) -> bool {
    if is_protected {
        return false;
    }
    if can_work {
        return true;
    }
    is_only_env_actor_blocker(blockers, caller_agent_id)
        && !branch.is_empty()
        && branch.contains(task_id)
}

fn format_rpc_error(resp: &RpcResponse) -> String {
    if let Some(err) = &resp.error {
        redact_secrets(&format!("{}: {}", err.code, err.message))
    } else if !resp.blocked_by.is_empty() {
        let msgs: Vec<String> = resp
            .blocked_by
            .iter()
            .map(|b| format!("{:?}: {}", b.kind, b.message))
            .collect();
        redact_secrets(&msgs.join("; "))
    } else {
        format!("Decapod RPC '{}' returned success=false", resp.receipt.op)
    }
}

fn map_library_error(op: &str, err: DecapodError) -> DecapodPortError {
    let raw = redact_secrets(&err.to_string());
    if raw.contains("LIBRARY_OP_UNQUALIFIED") || raw.contains("UNKNOWN_OP") {
        DecapodPortError::Unsupported {
            operation: op.to_string(),
            remediation: Remediation::new(raw),
        }
    } else {
        DecapodPortError::Incomplete {
            operation: op.to_string(),
            reason: raw,
        }
    }
}
