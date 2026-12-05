//! Process-based Decapod CLI/RPC compatibility adapter
//! (`DecapodTransport::ProcessCli`, `DecapodLabs/pincher#12`).
//!
//! [`ProcessDecapodControlPlane`] implements [`crate::governed_run::DecapodControlPlane`]
//! by invoking the standalone `decapod` CLI/RPC executable as a child process
//! with scrubbed provider credentials and environment-only session passing
//! (never passing secrets in `argv`).
//!
//! Guarantees:
//! - Preserves Pincher's standalone CLI/RPC compatibility path alongside
//!   [`crate::decapod::native::NativeDecapodControlPlane`].
//! - Never delegates to the in-process native library seam for RPC calls.
//! - Zero direct `.decapod/data/*.db` reads or writes.
//! - Zero provider credential forwarding or auto-granted authority.
//! - Cooperative cancellation via `Arc<AtomicBool>`.
//! - Fresh exact-candidate HEAD + tree binding between `validate` and `obtain_proof`.

use crate::decapod::control_plane::{
    AdapterProvenance, ControlPlaneProbeReport, DecapodTransport, ProviderEvidenceKind,
    SCRUBBED_PROVIDER_ENV_VARS, TaskCreationOutcome, ValidatedCandidateRecord,
    WorkspaceEnsureOutcome, capture_candidate_snapshot, check_cancelled,
    evaluate_rpc_approval_status, evaluate_rpc_interlocks, paths_refer_to_same_dir, sha256_hex,
    unpack_custody_binding, verify_task_ownership_in_list,
};
use crate::governed_run::{
    ApprovalInterlockRef, ApprovalStatus, ContextEvidence, ContextEvidenceRef, CustodyBinding,
    CustodyEvidence, CustodyFailure, CustodyReceiptRef, DecapodControlPlane, DecapodPortError,
    IntentId, InterlockDecision, ProofEvidence, ProofEvidenceRef, ProviderProposal, Remediation,
    ValidationEvidence, ValidationEvidenceRef,
};
use crate::host_contract::redact_secrets;
use serde_json::{Value, json};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

/// Process-based Decapod control-plane adapter invoking the standalone `decapod`
/// CLI/RPC binary.
pub struct ProcessDecapodControlPlane {
    binary: PathBuf,
    repo_root: PathBuf,
    agent_id: String,
    session_password: Option<String>,
    session_token: Option<String>,
    interop_profile_version: String,
    provider_kind: ProviderEvidenceKind,
    cancelled: Option<Arc<AtomicBool>>,
    detected_version: Mutex<Option<String>>,
    last_rpc_envelope: Mutex<Option<Value>>,
    last_validation: Mutex<Option<ValidatedCandidateRecord>>,
}

impl fmt::Debug for ProcessDecapodControlPlane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessDecapodControlPlane")
            .field("transport", &DecapodTransport::ProcessCli)
            .field("binary", &self.binary)
            .field("repo_root", &self.repo_root)
            .field("agent_id", &self.agent_id)
            .field("session_token", &self.session_token)
            .field(
                "session_password",
                &self.session_password.as_ref().map(|_| "<redacted>"),
            )
            .field("interop_profile_version", &self.interop_profile_version)
            .field("provider_kind", &self.provider_kind)
            .finish()
    }
}

impl ProcessDecapodControlPlane {
    /// Construct a new process CLI/RPC adapter resolving `decapod` from `PATH`.
    pub fn new(repo_root: impl Into<PathBuf>, agent_id: impl Into<String>) -> Self {
        Self {
            binary: PathBuf::from("decapod"),
            repo_root: repo_root.into(),
            agent_id: agent_id.into(),
            session_password: None,
            session_token: None,
            interop_profile_version: "v1".to_string(),
            provider_kind: ProviderEvidenceKind::DeterministicFixture,
            cancelled: None,
            detected_version: Mutex::new(None),
            last_rpc_envelope: Mutex::new(None),
            last_validation: Mutex::new(None),
        }
    }

    /// Point the adapter at an explicit `decapod` binary path.
    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    /// Declare whether provider evidence comes from a deterministic fixture or
    /// a real model provider.
    pub fn with_provider_kind(mut self, kind: ProviderEvidenceKind) -> Self {
        self.provider_kind = kind;
        self
    }

    /// Attach a cooperative cancellation flag checked before every process invocation.
    pub fn with_cancellation(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cancelled = Some(flag);
        self
    }

    /// Attach an already-acquired session token and password (passed via env,
    /// never in argv).
    pub fn with_session_credentials(
        mut self,
        session_token: impl Into<String>,
        session_password: impl Into<String>,
    ) -> Self {
        self.session_token = Some(session_token.into());
        self.session_password = Some(session_password.into());
        self
    }

    /// Return the configured repository root.
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// Return the configured actor identifier.
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Return explicit transport, host, external binary kernel, interop profile,
    /// and provider provenance.
    pub fn provenance(&self) -> AdapterProvenance {
        let kernel_version = self.detect_binary_version();
        AdapterProvenance {
            transport: DecapodTransport::ProcessCli,
            pincher_version: env!("CARGO_PKG_VERSION").to_string(),
            decapod_kernel_version: kernel_version,
            interop_profile_version: self.interop_profile_version.clone(),
            provider_kind: self.provider_kind,
        }
    }

    /// Build a credential-scrubbed `Command` targeting the external `decapod` binary.
    fn base_command(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.current_dir(cwd)
            .env("DECAPOD_AGENT_ID", &self.agent_id)
            .env("DECAPOD_CLAIM_AUTORUN", "0")
            .env_remove("DECAPOD_SESSION_PASSWORD")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for var in SCRUBBED_PROVIDER_ENV_VARS {
            cmd.env_remove(var);
        }
        if let Some(password) = &self.session_password {
            cmd.env("DECAPOD_SESSION_PASSWORD", password);
        }
        cmd
    }

    /// Detect the external `decapod` executable version via `interop.manifest`
    /// or `--help`.
    pub fn detect_binary_version(&self) -> String {
        if let Ok(guard) = self.detected_version.lock()
            && let Some(version) = guard.as_ref()
        {
            return version.clone();
        }

        let detected = self
            .execute_rpc(&self.repo_root, "interop.manifest", json!({}))
            .ok()
            .and_then(|resp| {
                resp.get("result")
                    .and_then(|r| r.get("manifest"))
                    .and_then(|m| m.get("implementation_version"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| {
                let out = Command::new(&self.binary)
                    .arg("--help")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output()
                    .ok()?;
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                for line in text.lines() {
                    if let Some(idx) = line.find("decapod-release-") {
                        let rest = &line[idx + "decapod-release-".len()..];
                        let ver = rest.split_whitespace().next().unwrap_or("").trim();
                        if !ver.is_empty() {
                            return Some(ver.to_string());
                        }
                    }
                }
                None
            })
            .unwrap_or_else(|| "unknown".to_string());

        if let Ok(mut guard) = self.detected_version.lock() {
            *guard = Some(detected.clone());
        }
        detected
    }

    /// Probe repository and process binary availability without mutating state.
    pub fn probe(&self) -> Result<ControlPlaneProbeReport, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "probe")?;
        let manifest_resp = self.execute_rpc(&self.repo_root, "interop.manifest", json!({}));
        let discovery_state = if self
            .repo_root
            .join(".decapod")
            .join("config.toml")
            .is_file()
        {
            "managed_compatible".to_string()
        } else if self.repo_root.join(".decapod").exists() {
            "stale_or_incompatible".to_string()
        } else {
            "uninitialized".to_string()
        };
        let (compatible, refusal_reasons) = match manifest_resp {
            Ok(val) if val.get("success").and_then(Value::as_bool) == Some(true) => {
                (true, Vec::new())
            }
            Ok(val) => (false, vec![format_json_rpc_error(&val)]),
            Err(err) => (false, vec![err.to_string()]),
        };
        Ok(ControlPlaneProbeReport {
            provenance: self.provenance(),
            repo: self.repo_root.clone(),
            discovery_state,
            compatible,
            kernel_version_compatible: compatible,
            interop_profile_compatible: compatible,
            refusal_reasons,
        })
    }

    /// Evaluate an untrusted prompt via `decapod eval --stdin --format json`.
    pub fn evaluate_prompt(&self, prompt: &str) -> Result<Value, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "evaluate_prompt")?;
        let mut cmd = self.base_command(&self.repo_root);
        cmd.args(["eval", "--stdin", "--format", "json"])
            .stdin(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| DecapodPortError::Incomplete {
            operation: "evaluate_prompt".to_string(),
            reason: format!(
                "failed to spawn decapod binary '{}': {e}",
                self.binary.display()
            ),
        })?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(prompt.as_bytes())
                .map_err(|e| DecapodPortError::Incomplete {
                    operation: "evaluate_prompt".to_string(),
                    reason: format!("failed writing prompt to decapod stdin: {e}"),
                })?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "evaluate_prompt".to_string(),
                reason: format!("failed waiting for decapod eval: {e}"),
            })?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_json_from_stdout(&stdout).ok_or_else(|| DecapodPortError::Incomplete {
            operation: "evaluate_prompt".to_string(),
            reason: redact_secrets(&format!(
                "decapod eval did not emit valid JSON: stderr={}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        })
    }

    /// Acquire a session via `decapod session acquire` and capture its token and
    /// password for subsequent process RPC calls.
    pub fn acquire_session(&mut self) -> Result<(String, String), DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "acquire_session")?;
        let output = self
            .base_command(&self.repo_root)
            .args(["session", "acquire"])
            .output()
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "acquire_session".to_string(),
                reason: format!("failed to execute decapod session acquire: {e}"),
            })?;
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        if !output.status.success() {
            return Err(DecapodPortError::Incomplete {
                operation: "acquire_session".to_string(),
                reason: redact_secrets(&combined),
            });
        }
        let mut token = None;
        let mut password = None;
        for line in combined.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("Token:") {
                token = Some(rest.trim().to_string());
            } else if let Some(rest) = trimmed.strip_prefix("Password:") {
                password = Some(rest.trim().to_string());
            }
        }
        let token = token.ok_or_else(|| DecapodPortError::Incomplete {
            operation: "acquire_session".to_string(),
            reason: "decapod session acquire did not return a Token line".to_string(),
        })?;
        let password = password.ok_or_else(|| DecapodPortError::Incomplete {
            operation: "acquire_session".to_string(),
            reason: "decapod session acquire did not return a Password line".to_string(),
        })?;
        self.session_token = Some(token.clone());
        self.session_password = Some(password.clone());
        Ok((token, password))
    }

    /// Execute a Decapod RPC operation via `decapod rpc --op <op> [--params <json>]`.
    pub fn execute_rpc(
        &self,
        cwd: &Path,
        op: &str,
        params: Value,
    ) -> Result<Value, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), op)?;
        let mut cmd = self.base_command(cwd);
        cmd.args(["rpc", "--op", op]);
        if !params.is_null() && params != json!({}) {
            let serialized =
                serde_json::to_string(&params).map_err(|e| DecapodPortError::Incomplete {
                    operation: op.to_string(),
                    reason: e.to_string(),
                })?;
            cmd.args(["--params", &serialized]);
        }
        let output = cmd.output().map_err(|e| DecapodPortError::Incomplete {
            operation: op.to_string(),
            reason: format!(
                "failed to spawn decapod binary '{}': {e}",
                self.binary.display()
            ),
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if let Some(parsed) = parse_json_from_stdout(&stdout) {
            if parsed.get("error").and_then(|e| e.get("code")) == Some(&json!("unknown_op")) {
                return Err(DecapodPortError::Unsupported {
                    operation: op.to_string(),
                    remediation: Remediation::new(format!(
                        "external decapod CLI does not support RPC op '{op}'"
                    )),
                });
            }
            return Ok(parsed);
        }
        Err(DecapodPortError::Incomplete {
            operation: op.to_string(),
            reason: redact_secrets(&format!(
                "decapod rpc --op {op} exited with {:?}: stdout='{}' stderr='{}'",
                output.status.code(),
                stdout.trim(),
                stderr.trim()
            )),
        })
    }

    /// List todos via `decapod rpc --op todo.list`, falling back to
    /// `decapod todo list --format json` for older Decapod CLI releases where
    /// `todo.list` is CLI-dispatched.
    pub fn list_todos(&self, cwd: &Path) -> Result<Value, DecapodPortError> {
        match self.execute_rpc(cwd, "todo.list", json!({})) {
            Ok(val) => Ok(val),
            Err(DecapodPortError::Unsupported { .. }) => {
                check_cancelled(self.cancelled.as_deref(), "todo.list")?;
                let output = self
                    .base_command(cwd)
                    .args(["todo", "list", "--format", "json"])
                    .output()
                    .map_err(|e| DecapodPortError::Incomplete {
                        operation: "todo.list".to_string(),
                        reason: format!("failed to run decapod todo list: {e}"),
                    })?;
                let stdout = String::from_utf8_lossy(&output.stdout);
                parse_json_from_stdout(&stdout).ok_or_else(|| DecapodPortError::Incomplete {
                    operation: "todo.list".to_string(),
                    reason: redact_secrets(&format!(
                        "decapod todo list did not emit valid JSON: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    )),
                })
            }
            Err(other) => Err(other),
        }
    }

    /// Create and exclusively claim a Decapod task via the external `decapod` CLI/RPC.
    pub fn create_and_claim_task(
        &self,
        title: &str,
        description: &str,
    ) -> Result<TaskCreationOutcome, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "create_and_claim_task")?;
        let task_id = match self.execute_rpc(
            &self.repo_root,
            "todo.add",
            json!({ "title": title, "description": description }),
        ) {
            Ok(val) if val.get("success").and_then(Value::as_bool) == Some(true) => val
                .get("result")
                .and_then(|r| r.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| DecapodPortError::Incomplete {
                    operation: "todo.add".to_string(),
                    reason: "todo.add RPC missing task id".to_string(),
                })?
                .to_string(),
            Ok(val) => {
                return Err(DecapodPortError::Incomplete {
                    operation: "todo.add".to_string(),
                    reason: format_json_rpc_error(&val),
                });
            }
            Err(DecapodPortError::Unsupported { .. }) => {
                let out = self
                    .base_command(&self.repo_root)
                    .args(["todo", "add", title, "--format", "json"])
                    .output()
                    .map_err(|e| DecapodPortError::Incomplete {
                        operation: "todo.add".to_string(),
                        reason: e.to_string(),
                    })?;
                let parsed = parse_json_from_stdout(&String::from_utf8_lossy(&out.stdout))
                    .ok_or_else(|| DecapodPortError::Incomplete {
                        operation: "todo.add".to_string(),
                        reason: redact_secrets(&String::from_utf8_lossy(&out.stderr)),
                    })?;
                parsed
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| DecapodPortError::Incomplete {
                        operation: "todo.add".to_string(),
                        reason: "decapod todo add missing task id".to_string(),
                    })?
                    .to_string()
            }
            Err(err) => return Err(err),
        };

        let receipt_hash =
            match self.execute_rpc(&self.repo_root, "todo.claim", json!({ "id": task_id })) {
                Ok(val) if val.get("success").and_then(Value::as_bool) == Some(true) => val
                    .get("receipt")
                    .and_then(|r| r.get("outputs_hash"))
                    .and_then(Value::as_str)
                    .unwrap_or("process_claim")
                    .to_string(),
                Ok(val) => {
                    return Err(DecapodPortError::Incomplete {
                        operation: "todo.claim".to_string(),
                        reason: format_json_rpc_error(&val),
                    });
                }
                Err(DecapodPortError::Unsupported { .. }) => {
                    let out = self
                        .base_command(&self.repo_root)
                        .args(["todo", "claim", "--id", &task_id])
                        .output()
                        .map_err(|e| DecapodPortError::Incomplete {
                            operation: "todo.claim".to_string(),
                            reason: e.to_string(),
                        })?;
                    if !out.status.success() {
                        return Err(DecapodPortError::Incomplete {
                            operation: "todo.claim".to_string(),
                            reason: redact_secrets(&String::from_utf8_lossy(&out.stderr)),
                        });
                    }
                    sha256_hex(&format!("process_claim:{task_id}"))
                }
                Err(err) => return Err(err),
            };

        Ok(TaskCreationOutcome {
            task_id,
            receipt_hash,
        })
    }

    /// Ensure an isolated Decapod worktree via `decapod rpc --op workspace.ensure`.
    pub fn ensure_isolated_workspace(
        &self,
        branch: &str,
    ) -> Result<WorkspaceEnsureOutcome, DecapodPortError> {
        let resp = self.execute_rpc(
            &self.repo_root,
            "workspace.ensure",
            json!({ "branch": branch }),
        )?;
        if resp.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(DecapodPortError::Incomplete {
                operation: "workspace.ensure".to_string(),
                reason: format_json_rpc_error(&resp),
            });
        }
        let result = resp
            .get("result")
            .ok_or_else(|| DecapodPortError::Incomplete {
                operation: "workspace.ensure".to_string(),
                reason: "workspace.ensure response missing result payload".to_string(),
            })?;
        let resolved_branch = result
            .get("branch")
            .and_then(Value::as_str)
            .unwrap_or(branch)
            .to_string();
        let worktree_path = result
            .get("worktree_path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or_else(|| DecapodPortError::Incomplete {
                operation: "workspace.ensure".to_string(),
                reason: "workspace.ensure response missing worktree_path".to_string(),
            })?;
        let receipt_hash = resp
            .get("receipt")
            .and_then(|r| r.get("outputs_hash"))
            .and_then(Value::as_str)
            .unwrap_or("process_ws_ensure")
            .to_string();
        Ok(WorkspaceEnsureOutcome {
            branch: resolved_branch,
            worktree_path,
            receipt_hash,
        })
    }

    fn record_envelope(&self, value: &Value) {
        if let Ok(mut guard) = self.last_rpc_envelope.lock() {
            *guard = Some(value.clone());
        }
    }
}

impl DecapodControlPlane for ProcessDecapodControlPlane {
    fn validate_custody(
        &self,
        binding: &CustodyBinding,
    ) -> Result<CustodyEvidence, DecapodPortError> {
        check_cancelled(self.cancelled.as_deref(), "validate_custody")?;
        let unpacked = unpack_custody_binding(binding)?;

        if self.session_password.is_none() {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: "no active Decapod session acquired for process control plane"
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

        let ws_resp = self
            .execute_rpc(workspace_path, "workspace.status", json!({}))
            .map_err(|err| DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: err.to_string(),
                },
            })?;
        if ws_resp.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: format_json_rpc_error(&ws_resp),
                },
            });
        }
        let ws_result = ws_resp
            .get("result")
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
        let workspace_allowed = can_work && !is_protected;

        let init_resp = self
            .execute_rpc(workspace_path, "agent.init", json!({}))
            .map_err(|err| DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: err.to_string(),
                },
            })?;
        if init_resp.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected {
                    reason: format_json_rpc_error(&init_resp),
                },
            });
        }

        let todos_json =
            self.list_todos(workspace_path)
                .map_err(|err| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Rejected {
                        reason: err.to_string(),
                    },
                })?;
        if let Err(reason) =
            verify_task_ownership_in_list(&todos_json, unpacked.task.as_str(), &self.agent_id)
        {
            return Err(DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Rejected { reason },
            });
        }

        self.record_envelope(&init_resp);

        let ws_hash = ws_resp
            .get("receipt")
            .and_then(|r| r.get("outputs_hash"))
            .and_then(Value::as_str)
            .unwrap_or("ws");
        let init_hash = init_resp
            .get("receipt")
            .and_then(|r| r.get("outputs_hash"))
            .and_then(Value::as_str)
            .unwrap_or("init");
        let receipt_digest = sha256_hex(&format!("process:custody:{ws_hash}:{init_hash}"));
        let receipt =
            CustodyReceiptRef::new(format!("decapod:process:custody:{}", &receipt_digest[..16]))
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
        if resp.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(DecapodPortError::ContextUnavailable {
                reason: format_json_rpc_error(&resp),
            });
        }
        self.record_envelope(&resp);

        let outputs_hash = resp
            .get("receipt")
            .and_then(|r| r.get("outputs_hash"))
            .and_then(Value::as_str)
            .ok_or_else(|| DecapodPortError::ContextUnavailable {
                reason: "context.resolve response missing receipt.outputs_hash".to_string(),
            })?;
        let digest_short = &outputs_hash[..16.min(outputs_hash.len())];
        let reference = ContextEvidenceRef::new(format!("decapod:process:ctx:{digest_short}"))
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
        let workspace_path = Path::new(custody.workspace.as_str());
        let ws_resp = self.execute_rpc(workspace_path, "workspace.status", json!({}))?;
        if ws_resp.get("success").and_then(Value::as_bool) != Some(true) {
            return Ok(InterlockDecision::Block {
                reference: ApprovalInterlockRef::new("interlock:workspace_status_failed")
                    .expect("non-empty ref"),
                remediation: Remediation::new(format_json_rpc_error(&ws_resp)),
            });
        }
        let can_work = ws_resp
            .get("result")
            .and_then(|r| r.get("can_work"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !can_work {
            return Ok(InterlockDecision::Block {
                reference: ApprovalInterlockRef::new("interlock:workspace_not_admitted")
                    .expect("non-empty ref"),
                remediation: Remediation::new(
                    "Decapod workspace.status reports can_work=false; move into an admitted isolated worktree",
                ),
            });
        }

        let ws_decision = evaluate_rpc_interlocks(&ws_resp);
        if matches!(ws_decision, InterlockDecision::Block { .. }) {
            return Ok(ws_decision);
        }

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
        let workspace_path = Path::new(custody.workspace.as_str());
        let before = capture_candidate_snapshot(workspace_path)?;

        let resp = self.execute_rpc(workspace_path, "validate.run", json!({}))?;
        let after = capture_candidate_snapshot(workspace_path)?;
        self.record_envelope(&resp);

        let top_success = resp
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let result_success = resp
            .get("result")
            .and_then(|r| r.get("success"))
            .and_then(Value::as_bool)
            .unwrap_or(top_success);
        let scope = resp
            .get("result")
            .and_then(|r| r.get("scope"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let publication_ready = resp
            .get("result")
            .and_then(|r| r.get("publication_ready"))
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let stable = before == after && after.is_clean;
        let passed = top_success && result_success && stable;

        let outputs_hash = resp
            .get("receipt")
            .and_then(|r| r.get("outputs_hash"))
            .and_then(Value::as_str)
            .unwrap_or("process_val")
            .to_string();
        let head_short = &after.head_sha[..12.min(after.head_sha.len())];
        let hash_short = &outputs_hash[..12.min(outputs_hash.len())];
        let val_ref_str = format!("decapod:process:val:{head_short}:{hash_short}");

        if let Ok(mut guard) = self.last_validation.lock() {
            *guard = Some(ValidatedCandidateRecord {
                validation_ref: val_ref_str.clone(),
                workspace_path: workspace_path.to_path_buf(),
                head_sha: after.head_sha,
                tree_digest: after.tree_digest,
                passed,
                receipt_outputs_hash: outputs_hash,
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

        let ws_resp = self.execute_rpc(workspace_path, "workspace.status", json!({}))?;
        let can_work = ws_resp.get("success").and_then(Value::as_bool) == Some(true)
            && ws_resp
                .get("result")
                .and_then(|r| r.get("can_work"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
        if !can_work {
            return Err(DecapodPortError::Incomplete {
                operation: "obtain_proof".to_string(),
                reason: "workspace custody is no longer admitted by Decapod".to_string(),
            });
        }

        let ws_hash = ws_resp
            .get("receipt")
            .and_then(|r| r.get("outputs_hash"))
            .and_then(Value::as_str)
            .unwrap_or("ws");
        let proof_digest = sha256_hex(&format!(
            "process:proof:{}:{}:{ws_hash}",
            recorded.head_sha, recorded.receipt_outputs_hash
        ));
        let reference = ProofEvidenceRef::new(format!(
            "decapod:process:proof:{}:{}",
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
}

/// Extract the primary JSON payload from `decapod` CLI stdout even if non-JSON
/// session/migration banners precede it.
fn parse_json_from_stdout(stdout: &str) -> Option<Value> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return Some(val);
    }
    if let Some(start) = trimmed.find('{')
        && let Ok(val) = serde_json::from_str::<Value>(&trimmed[start..])
    {
        return Some(val);
    }
    for line in trimmed.lines().rev() {
        if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
            return Some(val);
        }
    }
    None
}

fn format_json_rpc_error(resp: &Value) -> String {
    if let Some(err) = resp.get("error").filter(|v| !v.is_null()) {
        let code = err.get("code").and_then(Value::as_str).unwrap_or("error");
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return redact_secrets(&format!("{code}: {msg}"));
    }
    if let Some(blockers) = resp.get("blocked_by").and_then(Value::as_array)
        && !blockers.is_empty()
    {
        let parts: Vec<String> = blockers
            .iter()
            .map(|b| {
                format!(
                    "{}: {}",
                    b.get("kind").and_then(Value::as_str).unwrap_or("blocker"),
                    b.get("message").and_then(Value::as_str).unwrap_or("")
                )
            })
            .collect();
        return redact_secrets(&parts.join("; "));
    }
    "Decapod process RPC returned success=false".to_string()
}
