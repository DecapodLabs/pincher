//! Intrinsic Decapod governance adapters (`NativeDecapodAdapter` and
//! `ProcessDecapodAdapter`).
//!
//! - [`NativeDecapodAdapter`] compiles `decapod` directly into Pincher and runs
//!   prompt evaluation, task custody, isolated worktrees, governance
//!   checkpoints, action confinement, and validation in-process with ZERO
//!   external `decapod` binary on `PATH`.
//! - [`ProcessDecapodAdapter`] invokes an external `decapod` binary via
//!   `decapod eval --stdin --format json`, `decapod rpc --stdin`, and bounded
//!   subcommands without ever passing secrets in `argv`.

use crate::governed_run::{
    ApprovalStatus, ContextEvidence, ContextEvidenceRef, CustodyBinding, CustodyEvidence,
    CustodyFailure, CustodyReceiptRef, DecapodControlPlane, DecapodPortError, IntentId,
    InterlockDecision, ProofEvidence, ProofEvidenceRef, ProviderProposal, ValidationEvidence,
    ValidationEvidenceRef,
};
use crate::host_contract::{
    CommandCheckResult, DecisionOption, HostFreshness, HostSourceType, ProofRecord,
    ValidationRecord, redact_secrets,
};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use decapod_kernel::{
    core::{
        agent_eval::EvalStatus,
        governance_document::{self, BranchWorkContext},
        scaffold::{DiagramStyle, ScaffoldOptions, scaffold_project_entrypoints},
        store::{Store, StoreKind},
        todo::{self, ClaimMode, TodoCommand},
        validate as decapod_validate,
        workspace::{self, WorkspaceConfig},
    },
    plugins::{aptitude, archive, cron, decide, federation, feedback, health, lcm, policy, reflex},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

/// Transport identifier reported on every `pincher.host.v1` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GovernanceTransport {
    NativeLibrary,
    ProcessCliRpc,
}

impl GovernanceTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NativeLibrary => "native-library",
            Self::ProcessCliRpc => "process-cli-rpc",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptAdmission {
    pub allowed: bool,
    pub status: String,
    pub prompt_sha256: String,
    pub findings: Vec<String>,
    pub transport: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskHandle {
    pub task_id: String,
    pub title: String,
    pub owner: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeHandle {
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: String,
    pub base_branch: String,
    pub head_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundedContextBundle {
    pub context_ref: String,
    pub repo_summary: String,
    pub branch: String,
    pub head_sha: String,
    pub files: Vec<String>,
    pub git_status: String,
    pub config_excerpt: Option<String>,
    pub specs_excerpt: Option<String>,
    pub proof_commands: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposedAction {
    ReadFile {
        path: String,
    },
    ListFiles {
        path: Option<String>,
    },
    SearchFiles {
        path: Option<String>,
        query: String,
    },
    WriteFile {
        path: String,
        content_len: usize,
    },
    EditFile {
        path: String,
    },
    RunCommand {
        command: String,
        args: Vec<String>,
        reason: String,
    },
    ValidateAndCommit {
        commit_message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionAdmissionOutcome {
    Allow {
        canonical_target: Option<PathBuf>,
        admission_digest: String,
    },
    Deny {
        code: String,
        reason: String,
    },
    RequireApproval {
        decision_id: String,
        title: String,
        reason: String,
        options: Vec<DecisionOption>,
        target_path: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointValidationOutcome {
    pub candidate_sha: String,
    pub checkpoint_id: Option<String>,
    pub validation: ValidationRecord,
    pub proof: ProofRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityReconciliation {
    pub authoritative: bool,
    pub freshness: HostFreshness,
    pub head_sha: Option<String>,
    pub worktree_present: bool,
    pub task_status: Option<String>,
    pub ready_verified: bool,
    pub reason: Option<String>,
}

/// Core governance kernel interface consumed by Pincher's autonomous runtime.
pub trait GovernanceKernel: Send + Sync {
    fn transport(&self) -> GovernanceTransport;
    fn kernel_version(&self) -> String;
    fn evaluate_prompt(&self, prompt: &str) -> Result<PromptAdmission>;
    fn ensure_local_repo_initialized(&self, repo_root: &Path, auto_init: bool) -> Result<bool>;
    fn create_and_claim_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
    ) -> Result<TaskHandle>;
    fn ensure_isolated_worktree(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
    ) -> Result<WorktreeHandle>;
    fn resolve_bounded_context(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<BoundedContextBundle>;
    fn admit_action(
        &self,
        worktree_root: &Path,
        action: &ProposedAction,
        approved_targets: &[String],
    ) -> ActionAdmissionOutcome;
    fn record_action_effect(&self, repo_root: &Path, task_id: &str, summary: &str) -> Result<()>;
    #[allow(clippy::too_many_arguments)]
    fn checkpoint_and_validate(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        commit_message: &str,
        summary: &str,
        run_project_tests: bool,
    ) -> Result<CheckpointValidationOutcome>;
    fn reconcile_run_authority(
        &self,
        repo_root: &Path,
        worktree_root: Option<&Path>,
        task_id: Option<&str>,
        validation: Option<&ValidationRecord>,
        proof: Option<&ProofRecord>,
    ) -> AuthorityReconciliation;
}

/// Native embedded Decapod adapter using the compiled-in `decapod_kernel` crate.
/// Requires ZERO external `decapod` binary on `PATH`.
#[derive(Debug, Clone)]
pub struct NativeDecapodAdapter {
    repo_root: Option<PathBuf>,
    agent_id: String,
    session_password: Option<String>,
}

impl Default for NativeDecapodAdapter {
    fn default() -> Self {
        Self::new("pincher-runtime")
    }
}

impl NativeDecapodAdapter {
    pub fn new(agent_id: impl Into<String>) -> Self {
        Self {
            repo_root: None,
            agent_id: agent_id.into(),
            session_password: std::env::var("DECAPOD_SESSION_PASSWORD").ok(),
        }
    }

    pub fn for_repo(repo_root: impl Into<PathBuf>, agent_id: impl Into<String>) -> Self {
        Self {
            repo_root: Some(repo_root.into()),
            agent_id: agent_id.into(),
            session_password: std::env::var("DECAPOD_SESSION_PASSWORD").ok(),
        }
    }

    pub fn execute_rpc(
        &self,
        cwd: &Path,
        op: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let req = decapod_kernel::LibraryRpcRequest {
            cwd: cwd.to_path_buf(),
            agent_id: self.agent_id.clone(),
            session_password: self.session_password.clone(),
            op: op.to_string(),
            params,
            request_id: Some(format!(
                "req_{}",
                ulid::Ulid::new().to_string().to_lowercase()
            )),
        };
        let resp = decapod_kernel::execute_library_rpc(req, None).map_err(|e| {
            anyhow!(
                "native decapod rpc `{op}` failed: {}",
                redact_secrets(&e.to_string())
            )
        })?;
        Ok(serde_json::to_value(resp)?)
    }
}

impl GovernanceKernel for NativeDecapodAdapter {
    fn transport(&self) -> GovernanceTransport {
        GovernanceTransport::NativeLibrary
    }

    fn kernel_version(&self) -> String {
        decapod_kernel::library_version().to_string()
    }

    fn evaluate_prompt(&self, prompt: &str) -> Result<PromptAdmission> {
        let eval = decapod_kernel::evaluate_prompt_library(prompt);
        let allowed = eval.status == EvalStatus::Allow;
        let status = match eval.status {
            EvalStatus::Allow => "allow",
            EvalStatus::Block => "block",
        }
        .to_string();
        let findings = eval
            .findings
            .into_iter()
            .map(|f| format!("{}: {}", f.code, f.message))
            .collect();
        Ok(PromptAdmission {
            allowed,
            status,
            prompt_sha256: eval.prompt_sha256,
            findings,
            transport: self.transport().as_str().to_string(),
        })
    }

    fn ensure_local_repo_initialized(&self, repo_root: &Path, auto_init: bool) -> Result<bool> {
        let decapod_dir = repo_root.join(".decapod");
        let data_dir = decapod_dir.join("data");
        let needs_scaffold = !decapod_dir.exists()
            || !decapod_dir.join("README.md").exists()
            || !repo_root.join("AGENTS.md").exists();

        if !decapod_dir.exists() && !auto_init {
            return Err(anyhow!(
                "repository {} is not initialized with .decapod/ and auto_init is disabled",
                repo_root.display()
            ));
        }

        let mut initialized = false;
        if needs_scaffold && auto_init {
            let opts = ScaffoldOptions {
                target_dir: repo_root.to_path_buf(),
                force: false,
                dry_run: false,
                agent_files: vec!["AGENTS.md".to_string()],
                created_backups: false,
                all: false,
                preserved_agent_content: Vec::new(),
                generate_specs: false,
                generate_ci: false,
                diagram_style: DiagramStyle::Mermaid,
                specs_seed: None,
                capabilities: Vec::new(),
            };
            scaffold_project_entrypoints(&opts)
                .map_err(|e| anyhow!("native decapod scaffold failed: {e}"))?;
            initialized = true;
        }

        fs::create_dir_all(&data_dir)?;
        initialize_all_decapod_stores(&data_dir)?;
        Ok(initialized)
    }

    fn create_and_claim_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
    ) -> Result<TaskHandle> {
        let store_root = repo_root.join(".decapod").join("data");
        fs::create_dir_all(&store_root)?;
        todo::initialize_todo_db(&store_root)
            .map_err(|e| anyhow!("failed to ensure todo db: {e}"))?;

        let add_cmd = TodoCommand::Add {
            title: title.chars().take(120).collect(),
            description: redact_secrets(intent).chars().take(1024).collect(),
            priority: "high".to_string(),
            tags: "pincher,governed".to_string(),
            owner: String::new(),
            due: None,
            r#ref: String::new(),
            scope: String::new(),
            dir: None,
            depends_on: String::new(),
            blocks: String::new(),
            parent: None,
            one_shot: 1,
        };
        let added = todo::add_task(&store_root, &add_cmd)
            .map_err(|e| anyhow!("native todo.add failed: {e}"))?;
        let task_id = added
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("native todo.add did not return a task id"))?
            .to_string();

        todo::claim_task_with_lease(
            &store_root,
            &task_id,
            agent_id,
            ClaimMode::Exclusive,
            Some(3600),
            Some(format!("intent:{}", short_digest(intent))),
        )
        .map_err(|e| anyhow!("native todo.claim failed for {task_id}: {e}"))?;

        Ok(TaskHandle {
            task_id,
            title: title.to_string(),
            owner: agent_id.to_string(),
            status: "open".to_string(),
        })
    }

    fn ensure_isolated_worktree(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
    ) -> Result<WorktreeHandle> {
        let canonical_repo =
            fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let base_branch = workspace::resolve_base_branch(&canonical_repo, None);
        let slug = sanitize_branch_slug(branch_hint);
        let branch_name = format!("agent/{agent_id}/{task_id}-{slug}");

        // Reuse existing worktree for this task if it already exists on disk.
        if let Some(existing_wt) = workspace::find_workspace_for_task(&canonical_repo, task_id)
            && existing_wt.exists()
        {
            let status = workspace::get_workspace_status(&existing_wt)
                .map_err(|e| anyhow!("failed to inspect existing worktree: {e}"))?;
            let head_sha = git_rev_parse_head(&existing_wt)?;
            return Ok(WorktreeHandle {
                repo_root: canonical_repo,
                worktree_path: existing_wt,
                branch: status.git.current_branch,
                base_branch,
                head_sha,
            });
        }

        let cfg = WorkspaceConfig {
            branch: Some(branch_name.clone()),
            use_container: false,
            base_image: None,
            base_branch: Some(base_branch.clone()),
        };

        let status = workspace::ensure_workspace(&canonical_repo, Some(cfg), agent_id)
            .map_err(|e| anyhow!("native workspace.ensure failed: {e}"))?;
        let wt_path = status
            .git
            .worktree_path
            .or_else(|| workspace::find_workspace_for_task(&canonical_repo, task_id))
            .ok_or_else(|| anyhow!("workspace.ensure succeeded but returned no worktree path"))?;

        // Ensure workbranch governance document is initialized in the isolated worktree.
        let _ = governance_document::initialize_workbranch(
            &wt_path,
            &base_branch,
            Some(&BranchWorkContext {
                title: format!("Pincher governed run ({task_id})"),
                intent: branch_hint.to_string(),
                todo_ids: vec![task_id.to_string()],
                scope: vec![".".to_string()],
            }),
        );

        let head_sha = git_rev_parse_head(&wt_path)?;
        Ok(WorktreeHandle {
            repo_root: canonical_repo,
            worktree_path: wt_path,
            branch: status.git.current_branch,
            base_branch,
            head_sha,
        })
    }

    fn resolve_bounded_context(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<BoundedContextBundle> {
        resolve_bounded_context_common(worktree_root, agent_id, task_id, intent, "native")
    }

    fn admit_action(
        &self,
        worktree_root: &Path,
        action: &ProposedAction,
        approved_targets: &[String],
    ) -> ActionAdmissionOutcome {
        evaluate_action_admission(worktree_root, action, approved_targets)
    }

    fn record_action_effect(&self, repo_root: &Path, task_id: &str, summary: &str) -> Result<()> {
        let store_root = repo_root.join(".decapod").join("data");
        if store_root.exists() {
            let clean = redact_secrets(summary);
            let _ = todo::comment_task(&store_root, task_id, &clean);
        }
        Ok(())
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
        let base_branch = workspace::resolve_base_branch(repo_root, None);
        let (candidate_sha, checkpoint_id) = stage_checkpoint_and_commit_native(
            worktree_root,
            &base_branch,
            task_id,
            commit_message,
            summary,
        )?;

        // 1. Run Decapod native validation kernel.
        let store = Store {
            kind: StoreKind::Repo,
            root: repo_root.join(".decapod").join("data"),
        };
        let decapod_report =
            decapod_validate::run_validation(&store, repo_root, worktree_root, false, false, false);

        let mut failures = Vec::new();
        let mut pass_count = 0u32;
        let mut fail_count = 0u32;

        match decapod_report {
            Ok(report) => {
                pass_count = pass_count.saturating_add(report.pass_count);
                // Filter out only pure remote/origin-missing environment issues in
                // offline local repos; preserve all real governance/integrity failures.
                for failure in report.failures {
                    if is_offline_local_repo_nonfatal(&failure, repo_root) {
                        continue;
                    }
                    fail_count = fail_count.saturating_add(1);
                    failures.push(redact_secrets(&failure));
                }
            }
            Err(err) => {
                fail_count = fail_count.saturating_add(1);
                failures.push(format!(
                    "decapod validation error: {}",
                    redact_secrets(&err.to_string())
                ));
            }
        }

        // 2. Run project proof commands from `.decapod/config.toml` `[proof].commands`
        // or auto-detected Cargo/Go/Node test runner.
        let mut checks = Vec::new();
        if run_project_tests {
            let commands = discover_proof_commands(worktree_root);
            for cmd_str in commands {
                let check = run_proof_command(worktree_root, &cmd_str);
                if check.passed {
                    pass_count = pass_count.saturating_add(1);
                } else {
                    fail_count = fail_count.saturating_add(1);
                    failures.push(format!(
                        "proof command `{}` failed (exit {:?}): {}",
                        check.command, check.exit_code, check.output_excerpt
                    ));
                }
                checks.push(check);
            }
        }

        let passed = fail_count == 0;
        let now = Utc::now();
        let validation_id = format!("val_{}", ulid::Ulid::new().to_string().to_lowercase());
        let proof_id = format!("prf_{}", ulid::Ulid::new().to_string().to_lowercase());

        let mut evidence_refs = vec![format!("git:commit:{candidate_sha}")];
        if let Some(cp) = &checkpoint_id {
            evidence_refs.push(format!("decapod:checkpoint:{cp}"));
        }
        evidence_refs.push(format!("decapod:validation:{validation_id}"));
        for check in &checks {
            evidence_refs.push(format!(
                "proof:cmd:{}:{}",
                check.command,
                if check.passed { "pass" } else { "fail" }
            ));
        }

        // Record authoritative proof/validation observation on the Decapod task.
        let _ = self.record_action_effect(
            repo_root,
            task_id,
            &format!(
                "[pincher:{}] candidate={} validation={} proof={} agent={}",
                self.transport().as_str(),
                &candidate_sha[..12.min(candidate_sha.len())],
                if passed { "passed" } else { "failed" },
                if passed { "verified" } else { "failed" },
                agent_id,
            ),
        );

        let validation = ValidationRecord {
            validation_id,
            passed,
            candidate_sha: candidate_sha.clone(),
            pass_count,
            fail_count,
            failures,
            checks,
            source_type: HostSourceType::Decapod,
            freshness: HostFreshness::Fresh,
            validated_at: now,
        };
        let proof = ProofRecord {
            proof_id,
            verified: passed,
            candidate_sha: candidate_sha.clone(),
            checkpoint_id: checkpoint_id.clone(),
            evidence_refs,
            source_type: HostSourceType::Decapod,
            freshness: HostFreshness::Fresh,
            verified_at: now,
        };

        Ok(CheckpointValidationOutcome {
            candidate_sha,
            checkpoint_id,
            validation,
            proof,
        })
    }

    fn reconcile_run_authority(
        &self,
        repo_root: &Path,
        worktree_root: Option<&Path>,
        task_id: Option<&str>,
        validation: Option<&ValidationRecord>,
        proof: Option<&ProofRecord>,
    ) -> AuthorityReconciliation {
        let store_root = repo_root.join(".decapod").join("data");
        let task_status = task_id.and_then(|id| {
            todo::get_task(&store_root, id)
                .ok()
                .flatten()
                .map(|t| t.status)
        });

        let worktree_present = worktree_root.is_some_and(Path::exists);
        let head_sha = worktree_root.and_then(|wt| git_rev_parse_head(wt).ok());

        if !repo_root.join(".decapod").exists() {
            return AuthorityReconciliation {
                authoritative: false,
                freshness: HostFreshness::Unavailable,
                head_sha,
                worktree_present,
                task_status,
                ready_verified: false,
                reason: Some("Decapod governance directory is absent".to_string()),
            };
        }

        let (ready_verified, reason) = match (head_sha.as_deref(), validation, proof) {
            (Some(head), Some(val), Some(prf))
                if val.passed
                    && prf.verified
                    && val.candidate_sha == head
                    && prf.candidate_sha == head =>
            {
                (true, None)
            }
            (Some(head), Some(val), _) if val.candidate_sha != head => (
                false,
                Some(format!(
                    "HEAD {} differs from validated candidate {}",
                    &head[..8.min(head.len())],
                    &val.candidate_sha[..8.min(val.candidate_sha.len())]
                )),
            ),
            (_, Some(val), _) if !val.passed => {
                (false, Some("Latest validation failed".to_string()))
            }
            _ => (
                false,
                Some("Awaiting exact-candidate validation and proof".to_string()),
            ),
        };

        AuthorityReconciliation {
            authoritative: true,
            freshness: HostFreshness::Fresh,
            head_sha,
            worktree_present,
            task_status,
            ready_verified,
            reason,
        }
    }
}

/// Process-based Decapod adapter executing an external `decapod` binary via
/// `decapod eval --stdin --format json` and `decapod rpc --stdin`.
/// Secrets are NEVER placed in `argv`.
#[derive(Debug, Clone)]
pub struct ProcessDecapodAdapter {
    binary: PathBuf,
    repo_root: Option<PathBuf>,
    agent_id: String,
    session_password: Option<String>,
}

impl ProcessDecapodAdapter {
    pub fn new(agent_id: impl Into<String>) -> Self {
        let binary = std::env::var("DECAPOD_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("decapod"));
        Self {
            binary,
            repo_root: None,
            agent_id: agent_id.into(),
            session_password: std::env::var("DECAPOD_SESSION_PASSWORD").ok(),
        }
    }

    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn for_repo(repo_root: impl Into<PathBuf>, agent_id: impl Into<String>) -> Self {
        let mut s = Self::new(agent_id);
        s.repo_root = Some(repo_root.into());
        s
    }

    fn base_command(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new(&self.binary);
        cmd.current_dir(cwd)
            .env("DECAPOD_AGENT_ID", &self.agent_id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(ref pw) = self.session_password {
            // Passed strictly via env, NEVER argv.
            cmd.env("DECAPOD_SESSION_PASSWORD", pw);
        }
        cmd
    }

    pub fn call_rpc_stdin(
        &self,
        cwd: &Path,
        op: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let payload = serde_json::json!({
            "op": op,
            "params": params,
            "id": format!("rpc_{}", ulid::Ulid::new().to_string().to_lowercase()),
        });
        let mut child = self
            .base_command(cwd)
            .args(["rpc", "--stdin"])
            .spawn()
            .with_context(|| format!("failed to spawn {} rpc --stdin", self.binary.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(serde_json::to_string(&payload)?.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&stdout) {
            return Ok(val);
        }
        if !output.status.success() {
            return Err(anyhow!(
                "decapod rpc --stdin ({op}) failed: {}",
                redact_secrets(&stderr)
            ));
        }
        Ok(serde_json::json!({ "raw": redact_secrets(&stdout) }))
    }
}

impl GovernanceKernel for ProcessDecapodAdapter {
    fn transport(&self) -> GovernanceTransport {
        GovernanceTransport::ProcessCliRpc
    }

    fn kernel_version(&self) -> String {
        let output = Command::new(&self.binary).arg("--version").output();
        match output {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
                .trim()
                .trim_start_matches("decapod ")
                .to_string(),
            _ => "unavailable".to_string(),
        }
    }

    fn evaluate_prompt(&self, prompt: &str) -> Result<PromptAdmission> {
        let cwd = self
            .repo_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mut child = self
            .base_command(&cwd)
            .args(["eval", "--stdin", "--format", "json"])
            .spawn()
            .with_context(|| {
                format!(
                    "failed to spawn {} eval --stdin --format json",
                    self.binary.display()
                )
            })?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(prompt.as_bytes())?;
        }
        let output = child.wait_with_output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let parsed: serde_json::Value = serde_json::from_str(&stdout).with_context(|| {
            format!(
                "decapod eval returned non-JSON output (exit {:?}): {}",
                output.status.code(),
                redact_secrets(&String::from_utf8_lossy(&output.stderr))
            )
        })?;
        let status = parsed
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("error")
            .to_string();
        let allowed = status == "allow" && output.status.success();
        let prompt_sha256 = parsed
            .get("prompt_sha256")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let findings = parsed
            .get("findings")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|f| {
                        format!(
                            "{}: {}",
                            f.get("code").and_then(|c| c.as_str()).unwrap_or("finding"),
                            f.get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("blocked")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(PromptAdmission {
            allowed,
            status,
            prompt_sha256,
            findings,
            transport: self.transport().as_str().to_string(),
        })
    }

    fn ensure_local_repo_initialized(&self, repo_root: &Path, auto_init: bool) -> Result<bool> {
        if repo_root.join(".decapod").exists() {
            return Ok(false);
        }
        if !auto_init {
            return Err(anyhow!(
                "repository {} is not initialized with .decapod/ and auto_init is disabled",
                repo_root.display()
            ));
        }
        let output = self
            .base_command(repo_root)
            .args(["init", "--force"])
            .output()
            .context("failed to run decapod init")?;
        if !output.status.success() {
            return Err(anyhow!(
                "decapod init failed: {}",
                redact_secrets(&String::from_utf8_lossy(&output.stderr))
            ));
        }
        Ok(true)
    }

    fn create_and_claim_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
    ) -> Result<TaskHandle> {
        let added = self.call_rpc_stdin(
            repo_root,
            "todo.add",
            serde_json::json!({
                "title": title.chars().take(120).collect::<String>(),
                "description": redact_secrets(intent).chars().take(1024).collect::<String>(),
                "priority": "high",
                "tags": "pincher,governed"
            }),
        )?;
        let task_id = added
            .pointer("/result/id")
            .or_else(|| added.get("id"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("process todo.add did not return a task id: {added}"))?
            .to_string();

        let _ = self.call_rpc_stdin(
            repo_root,
            "todo.claim",
            serde_json::json!({ "id": task_id, "agent": agent_id }),
        )?;

        Ok(TaskHandle {
            task_id,
            title: title.to_string(),
            owner: agent_id.to_string(),
            status: "open".to_string(),
        })
    }

    fn ensure_isolated_worktree(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
    ) -> Result<WorktreeHandle> {
        let canonical_repo =
            fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
        let base_branch = workspace::resolve_base_branch(&canonical_repo, None);
        let slug = sanitize_branch_slug(branch_hint);
        let branch_name = format!("agent/{agent_id}/{task_id}-{slug}");

        let _ = self.call_rpc_stdin(
            &canonical_repo,
            "workspace.ensure",
            serde_json::json!({ "branch": branch_name }),
        )?;

        let wt_path = workspace::find_workspace_for_task(&canonical_repo, task_id)
            .ok_or_else(|| anyhow!("process workspace.ensure did not materialize a worktree"))?;
        let head_sha = git_rev_parse_head(&wt_path)?;
        Ok(WorktreeHandle {
            repo_root: canonical_repo,
            worktree_path: wt_path,
            branch: branch_name,
            base_branch,
            head_sha,
        })
    }

    fn resolve_bounded_context(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<BoundedContextBundle> {
        let _ = self.call_rpc_stdin(
            worktree_root,
            "context.resolve",
            serde_json::json!({ "intent": redact_secrets(intent) }),
        );
        resolve_bounded_context_common(worktree_root, agent_id, task_id, intent, "process")
    }

    fn admit_action(
        &self,
        worktree_root: &Path,
        action: &ProposedAction,
        approved_targets: &[String],
    ) -> ActionAdmissionOutcome {
        evaluate_action_admission(worktree_root, action, approved_targets)
    }

    fn record_action_effect(&self, repo_root: &Path, task_id: &str, summary: &str) -> Result<()> {
        let _ = self.call_rpc_stdin(
            repo_root,
            "todo.comment",
            serde_json::json!({
                "id": task_id,
                "comment": redact_secrets(summary),
            }),
        );
        Ok(())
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
        let base_branch = workspace::resolve_base_branch(repo_root, None);
        let (candidate_sha, checkpoint_id) = stage_checkpoint_and_commit_native(
            worktree_root,
            &base_branch,
            task_id,
            commit_message,
            summary,
        )?;

        let mut failures = Vec::new();
        let mut pass_count = 0u32;
        let mut fail_count = 0u32;

        let out = self
            .base_command(worktree_root)
            .args(["validate", "--format", "json"])
            .output();
        match out {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                if let Ok(report) = serde_json::from_str::<serde_json::Value>(&stdout) {
                    pass_count = report
                        .get("pass_count")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0) as u32;
                    if let Some(arr) = report.get("failures").and_then(|v| v.as_array()) {
                        for item in arr {
                            let msg = item.as_str().unwrap_or("validation failure");
                            if !is_offline_local_repo_nonfatal(msg, repo_root) {
                                fail_count = fail_count.saturating_add(1);
                                failures.push(redact_secrets(msg));
                            }
                        }
                    }
                } else if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                    if !is_offline_local_repo_nonfatal(&stderr, repo_root) {
                        fail_count = fail_count.saturating_add(1);
                        failures.push(redact_secrets(&stderr));
                    }
                }
            }
            Err(err) => {
                fail_count = fail_count.saturating_add(1);
                failures.push(format!("failed to invoke decapod validate: {err}"));
            }
        }

        let mut checks = Vec::new();
        if run_project_tests {
            for cmd_str in discover_proof_commands(worktree_root) {
                let check = run_proof_command(worktree_root, &cmd_str);
                if check.passed {
                    pass_count = pass_count.saturating_add(1);
                } else {
                    fail_count = fail_count.saturating_add(1);
                    failures.push(format!(
                        "proof command `{}` failed (exit {:?}): {}",
                        check.command, check.exit_code, check.output_excerpt
                    ));
                }
                checks.push(check);
            }
        }

        let passed = fail_count == 0;
        let now = Utc::now();
        let validation_id = format!("val_{}", ulid::Ulid::new().to_string().to_lowercase());
        let proof_id = format!("prf_{}", ulid::Ulid::new().to_string().to_lowercase());
        let mut evidence_refs = vec![
            format!("git:commit:{candidate_sha}"),
            format!("decapod:validation:{validation_id}"),
        ];
        if let Some(cp) = &checkpoint_id {
            evidence_refs.push(format!("decapod:checkpoint:{cp}"));
        }

        let _ = self.record_action_effect(
            repo_root,
            task_id,
            &format!(
                "[pincher:{}] candidate={} validation={} agent={}",
                self.transport().as_str(),
                &candidate_sha[..12.min(candidate_sha.len())],
                if passed { "passed" } else { "failed" },
                agent_id,
            ),
        );

        Ok(CheckpointValidationOutcome {
            candidate_sha: candidate_sha.clone(),
            checkpoint_id: checkpoint_id.clone(),
            validation: ValidationRecord {
                validation_id,
                passed,
                candidate_sha: candidate_sha.clone(),
                pass_count,
                fail_count,
                failures,
                checks,
                source_type: HostSourceType::Decapod,
                freshness: HostFreshness::Fresh,
                validated_at: now,
            },
            proof: ProofRecord {
                proof_id,
                verified: passed,
                candidate_sha,
                checkpoint_id,
                evidence_refs,
                source_type: HostSourceType::Decapod,
                freshness: HostFreshness::Fresh,
                verified_at: now,
            },
        })
    }

    fn reconcile_run_authority(
        &self,
        repo_root: &Path,
        worktree_root: Option<&Path>,
        task_id: Option<&str>,
        validation: Option<&ValidationRecord>,
        proof: Option<&ProofRecord>,
    ) -> AuthorityReconciliation {
        // Reconcile against canonical repository git/Decapod state.
        let native = NativeDecapodAdapter::for_repo(repo_root, &self.agent_id);
        native.reconcile_run_authority(repo_root, worktree_root, task_id, validation, proof)
    }
}

/// Construct a boxed [`GovernanceKernel`] for the requested transport.
pub fn build_governance_kernel(
    transport: GovernanceTransport,
    agent_id: impl Into<String>,
) -> Arc<dyn GovernanceKernel> {
    match transport {
        GovernanceTransport::NativeLibrary => Arc::new(NativeDecapodAdapter::new(agent_id)),
        GovernanceTransport::ProcessCliRpc => Arc::new(ProcessDecapodAdapter::new(agent_id)),
    }
}

// ---------------------------------------------------------------------------
// DecapodControlPlane trait implementations for GovernedRunEngine v1
// ---------------------------------------------------------------------------

impl DecapodControlPlane for NativeDecapodAdapter {
    fn validate_custody(
        &self,
        binding: &CustodyBinding,
    ) -> std::result::Result<CustodyEvidence, DecapodPortError> {
        let session = binding
            .session
            .clone()
            .ok_or_else(|| DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Missing {
                    fields: vec![crate::governed_run::CustodyField::Session],
                },
            })?;
        let task = binding
            .task
            .clone()
            .ok_or_else(|| DecapodPortError::CustodyRejected {
                reason: CustodyFailure::Missing {
                    fields: vec![crate::governed_run::CustodyField::Task],
                },
            })?;
        let work_unit =
            binding
                .work_unit
                .clone()
                .ok_or_else(|| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Missing {
                        fields: vec![crate::governed_run::CustodyField::WorkUnit],
                    },
                })?;
        let repository =
            binding
                .repository
                .clone()
                .ok_or_else(|| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Missing {
                        fields: vec![crate::governed_run::CustodyField::Repository],
                    },
                })?;
        let workspace_ref =
            binding
                .workspace
                .clone()
                .ok_or_else(|| DecapodPortError::CustodyRejected {
                    reason: CustodyFailure::Missing {
                        fields: vec![crate::governed_run::CustodyField::Workspace],
                    },
                })?;

        let workspace_path = PathBuf::from(workspace_ref.as_str());
        let workspace_allowed = if workspace_path.exists() {
            workspace::get_workspace_status(&workspace_path)
                .map(|s| s.can_work && s.git.in_worktree && !s.git.is_protected)
                .unwrap_or(false)
        } else {
            false
        };

        let receipt = CustodyReceiptRef::new(format!(
            "native_custody_{}",
            short_digest(&format!("{}:{}:{}", task, repository, workspace_ref))
        ))
        .map_err(|e| DecapodPortError::Incomplete {
            operation: "validate_custody".to_string(),
            reason: e.to_string(),
        })?;

        Ok(CustodyEvidence {
            session,
            task,
            work_unit,
            repository,
            workspace: workspace_ref,
            receipt,
            workspace_allowed,
        })
    }

    fn resolve_context(
        &self,
        custody: &CustodyEvidence,
        intent: &IntentId,
    ) -> std::result::Result<ContextEvidence, DecapodPortError> {
        let wt = Path::new(custody.workspace.as_str());
        let bundle = self
            .resolve_bounded_context(wt, &self.agent_id, custody.task.as_str(), intent.as_str())
            .map_err(|e| DecapodPortError::ContextUnavailable {
                reason: redact_secrets(&e.to_string()),
            })?;
        let reference = ContextEvidenceRef::new(bundle.context_ref).map_err(|e| {
            DecapodPortError::Incomplete {
                operation: "resolve_context".to_string(),
                reason: e.to_string(),
            }
        })?;
        Ok(ContextEvidence {
            reference,
            resolved: true,
        })
    }

    fn evaluate_interlocks(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> std::result::Result<InterlockDecision, DecapodPortError> {
        Ok(InterlockDecision::Allow { advisory: None })
    }

    fn approval_status(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> std::result::Result<ApprovalStatus, DecapodPortError> {
        Ok(ApprovalStatus::NotRequired)
    }

    fn validate(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
        proposal: &ProviderProposal,
    ) -> std::result::Result<ValidationEvidence, DecapodPortError> {
        let repo_root = self
            .repo_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(custody.repository.as_str()));
        let wt = PathBuf::from(custody.workspace.as_str());
        let outcome = self
            .checkpoint_and_validate(
                &repo_root,
                &wt,
                &self.agent_id,
                custody.task.as_str(),
                &format!("governed candidate {}", proposal.reference),
                &format!("Validated proposal {}", proposal.output_digest),
                true,
            )
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "validate".to_string(),
                reason: redact_secrets(&e.to_string()),
            })?;
        let reference =
            ValidationEvidenceRef::new(outcome.validation.validation_id).map_err(|e| {
                DecapodPortError::Incomplete {
                    operation: "validate".to_string(),
                    reason: e.to_string(),
                }
            })?;
        Ok(ValidationEvidence {
            reference,
            passed: outcome.validation.passed,
        })
    }

    fn obtain_proof(
        &self,
        custody: &CustodyEvidence,
        validation: &ValidationEvidence,
    ) -> std::result::Result<ProofEvidence, DecapodPortError> {
        let wt = Path::new(custody.workspace.as_str());
        let head = git_rev_parse_head(wt).map_err(|e| DecapodPortError::Incomplete {
            operation: "obtain_proof".to_string(),
            reason: redact_secrets(&e.to_string()),
        })?;
        let reference = ProofEvidenceRef::new(format!(
            "native_proof_{}_{}",
            validation.reference,
            &head[..12.min(head.len())]
        ))
        .map_err(|e| DecapodPortError::Incomplete {
            operation: "obtain_proof".to_string(),
            reason: e.to_string(),
        })?;
        Ok(ProofEvidence {
            reference,
            backed: validation.passed,
        })
    }
}

impl DecapodControlPlane for ProcessDecapodAdapter {
    fn validate_custody(
        &self,
        binding: &CustodyBinding,
    ) -> std::result::Result<CustodyEvidence, DecapodPortError> {
        NativeDecapodAdapter {
            repo_root: self.repo_root.clone(),
            agent_id: self.agent_id.clone(),
            session_password: self.session_password.clone(),
        }
        .validate_custody(binding)
    }

    fn resolve_context(
        &self,
        custody: &CustodyEvidence,
        intent: &IntentId,
    ) -> std::result::Result<ContextEvidence, DecapodPortError> {
        let wt = Path::new(custody.workspace.as_str());
        let bundle = self
            .resolve_bounded_context(wt, &self.agent_id, custody.task.as_str(), intent.as_str())
            .map_err(|e| DecapodPortError::ContextUnavailable {
                reason: redact_secrets(&e.to_string()),
            })?;
        let reference = ContextEvidenceRef::new(bundle.context_ref).map_err(|e| {
            DecapodPortError::Incomplete {
                operation: "resolve_context".to_string(),
                reason: e.to_string(),
            }
        })?;
        Ok(ContextEvidence {
            reference,
            resolved: true,
        })
    }

    fn evaluate_interlocks(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> std::result::Result<InterlockDecision, DecapodPortError> {
        Ok(InterlockDecision::Allow { advisory: None })
    }

    fn approval_status(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> std::result::Result<ApprovalStatus, DecapodPortError> {
        Ok(ApprovalStatus::NotRequired)
    }

    fn validate(
        &self,
        custody: &CustodyEvidence,
        _context: &ContextEvidence,
        proposal: &ProviderProposal,
    ) -> std::result::Result<ValidationEvidence, DecapodPortError> {
        let repo_root = self
            .repo_root
            .clone()
            .unwrap_or_else(|| PathBuf::from(custody.repository.as_str()));
        let wt = PathBuf::from(custody.workspace.as_str());
        let outcome = self
            .checkpoint_and_validate(
                &repo_root,
                &wt,
                &self.agent_id,
                custody.task.as_str(),
                &format!("governed candidate {}", proposal.reference),
                &format!("Validated proposal {}", proposal.output_digest),
                true,
            )
            .map_err(|e| DecapodPortError::Incomplete {
                operation: "validate".to_string(),
                reason: redact_secrets(&e.to_string()),
            })?;
        let reference =
            ValidationEvidenceRef::new(outcome.validation.validation_id).map_err(|e| {
                DecapodPortError::Incomplete {
                    operation: "validate".to_string(),
                    reason: e.to_string(),
                }
            })?;
        Ok(ValidationEvidence {
            reference,
            passed: outcome.validation.passed,
        })
    }

    fn obtain_proof(
        &self,
        custody: &CustodyEvidence,
        validation: &ValidationEvidence,
    ) -> std::result::Result<ProofEvidence, DecapodPortError> {
        let wt = Path::new(custody.workspace.as_str());
        let head = git_rev_parse_head(wt).map_err(|e| DecapodPortError::Incomplete {
            operation: "obtain_proof".to_string(),
            reason: redact_secrets(&e.to_string()),
        })?;
        let reference = ProofEvidenceRef::new(format!(
            "process_proof_{}_{}",
            validation.reference,
            &head[..12.min(head.len())]
        ))
        .map_err(|e| DecapodPortError::Incomplete {
            operation: "obtain_proof".to_string(),
            reason: e.to_string(),
        })?;
        Ok(ProofEvidence {
            reference,
            backed: validation.passed,
        })
    }
}

// ---------------------------------------------------------------------------
// Action admission & confinement enforcement (shared invariant kernel)
// ---------------------------------------------------------------------------

pub fn evaluate_action_admission(
    worktree_root: &Path,
    action: &ProposedAction,
    approved_targets: &[String],
) -> ActionAdmissionOutcome {
    let canonical_root = match fs::canonicalize(worktree_root) {
        Ok(p) => p,
        Err(err) => {
            return ActionAdmissionOutcome::Deny {
                code: "WORKTREE_UNAVAILABLE".to_string(),
                reason: format!("cannot canonicalize isolated worktree: {err}"),
            };
        }
    };

    match action {
        ProposedAction::ReadFile { path } => match confine_path(&canonical_root, path, false) {
            Ok(target) => ActionAdmissionOutcome::Allow {
                admission_digest: compute_admission_digest("read_file", &target),
                canonical_target: Some(target),
            },
            Err((code, reason)) => ActionAdmissionOutcome::Deny { code, reason },
        },
        ProposedAction::ListFiles { path } => {
            let rel = path.as_deref().unwrap_or(".");
            match confine_path(&canonical_root, rel, false) {
                Ok(target) => ActionAdmissionOutcome::Allow {
                    admission_digest: compute_admission_digest("list_files", &target),
                    canonical_target: Some(target),
                },
                Err((code, reason)) => ActionAdmissionOutcome::Deny { code, reason },
            }
        }
        ProposedAction::SearchFiles { path, .. } => {
            let rel = path.as_deref().unwrap_or(".");
            match confine_path(&canonical_root, rel, false) {
                Ok(target) => ActionAdmissionOutcome::Allow {
                    admission_digest: compute_admission_digest("search_files", &target),
                    canonical_target: Some(target),
                },
                Err((code, reason)) => ActionAdmissionOutcome::Deny { code, reason },
            }
        }
        ProposedAction::WriteFile { path, .. } | ProposedAction::EditFile { path } => {
            let target = match confine_path(&canonical_root, path, true) {
                Ok(t) => t,
                Err((code, reason)) => return ActionAdmissionOutcome::Deny { code, reason },
            };
            let rel = target
                .strip_prefix(&canonical_root)
                .unwrap_or(&target)
                .to_string_lossy()
                .replace('\\', "/");

            if let Some(outcome) = check_protected_write_path(&rel, approved_targets) {
                return outcome;
            }

            ActionAdmissionOutcome::Allow {
                admission_digest: compute_admission_digest("write_file", &target),
                canonical_target: Some(target),
            }
        }
        ProposedAction::RunCommand {
            command,
            args,
            reason,
        } => evaluate_command_admission(&canonical_root, command, args, reason, approved_targets),
        ProposedAction::ValidateAndCommit { commit_message } => ActionAdmissionOutcome::Allow {
            canonical_target: Some(canonical_root.clone()),
            admission_digest: short_digest(&format!(
                "validate_and_commit:{}:{}",
                canonical_root.display(),
                commit_message
            )),
        },
    }
}

/// Canonicalize and confine `raw_path` strictly inside `canonical_root`.
/// Rejects `..` traversal, symlink escapes, and absolute paths outside the worktree.
pub fn confine_path(
    canonical_root: &Path,
    raw_path: &str,
    for_write: bool,
) -> std::result::Result<PathBuf, (String, String)> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err((
            "INVALID_PATH".to_string(),
            "target path must not be empty".to_string(),
        ));
    }
    if trimmed.contains('\0') {
        return Err((
            "INVALID_PATH".to_string(),
            "target path contains NUL byte".to_string(),
        ));
    }

    let candidate = Path::new(trimmed);
    for comp in candidate.components() {
        if matches!(comp, Component::ParentDir) {
            return Err((
                "PATH_ESCAPE_DENIED".to_string(),
                format!("path traversal (`..`) is forbidden: `{trimmed}`"),
            ));
        }
    }

    let joined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canonical_root.join(candidate)
    };

    // Walk every existing prefix component to catch symlink escapes even when
    // the final file does not yet exist.
    let mut probe = joined.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !probe.exists() {
        // Also inspect symlink metadata in case `probe` is a dangling symlink!
        if let Ok(meta) = fs::symlink_metadata(&probe)
            && meta.file_type().is_symlink()
        {
            return Err((
                "SYMLINK_ESCAPE_DENIED".to_string(),
                format!("dangling symlink target is forbidden: `{trimmed}`"),
            ));
        }
        let Some(name) = probe.file_name().map(|n| n.to_os_string()) else {
            break;
        };
        tail.push(name);
        if !probe.pop() {
            break;
        }
    }

    let canonical_existing = fs::canonicalize(&probe).map_err(|e| {
        (
            "PATH_RESOLUTION_FAILED".to_string(),
            format!("cannot resolve path `{trimmed}`: {e}"),
        )
    })?;

    if !canonical_existing.starts_with(canonical_root) {
        return Err((
            "PATH_ESCAPE_DENIED".to_string(),
            format!(
                "path `{trimmed}` resolves outside isolated worktree `{}`",
                canonical_root.display()
            ),
        ));
    }

    let mut resolved = canonical_existing;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }

    if !resolved.starts_with(canonical_root) {
        return Err((
            "PATH_ESCAPE_DENIED".to_string(),
            format!("path `{trimmed}` escapes isolated worktree"),
        ));
    }

    // If writing to an existing path that is a symlink, verify its resolved target stays inside.
    if for_write
        && let Ok(meta) = fs::symlink_metadata(&joined)
        && meta.file_type().is_symlink()
    {
        let canonical_target = fs::canonicalize(&joined).map_err(|_| {
            (
                "SYMLINK_ESCAPE_DENIED".to_string(),
                format!("cannot write through unresolvable symlink `{trimmed}`"),
            )
        })?;
        if !canonical_target.starts_with(canonical_root) {
            return Err((
                "SYMLINK_ESCAPE_DENIED".to_string(),
                format!("symlink `{trimmed}` points outside isolated worktree"),
            ));
        }
    }

    Ok(resolved)
}

fn check_protected_write_path(
    rel_posix: &str,
    approved_targets: &[String],
) -> Option<ActionAdmissionOutcome> {
    if rel_posix == ".git" || rel_posix.starts_with(".git/") {
        return Some(ActionAdmissionOutcome::Deny {
            code: "GIT_INTERNAL_DENIED".to_string(),
            reason: format!("direct writes to git internals (`{rel_posix}`) are forbidden"),
        });
    }

    if rel_posix == ".decapod" || rel_posix.starts_with(".decapod/") {
        // Explicit narrow exception per Decapod contract: authored semantic prose
        // in `.decapod/managed/specs/*.md` is editable directly inside the isolated worktree.
        if rel_posix.starts_with(".decapod/managed/specs/")
            && rel_posix.ends_with(".md")
            && !rel_posix.contains("..")
        {
            return None;
        }

        // `.decapod/config.toml` is human-editable project context: requires explicit approval.
        if rel_posix == ".decapod/config.toml" {
            let approval_key = format!("write:{rel_posix}");
            if approved_targets
                .iter()
                .any(|t| t == &approval_key || t == rel_posix)
            {
                return None;
            }
            return Some(ActionAdmissionOutcome::RequireApproval {
                decision_id: format!("dec_{}", ulid::Ulid::new().to_string().to_lowercase()),
                title: "Approve edit to .decapod/config.toml".to_string(),
                reason: "Modifying Decapod project configuration requires explicit human approval."
                    .to_string(),
                options: vec![
                    DecisionOption {
                        id: "approve".to_string(),
                        label: "Approve edit".to_string(),
                        description: Some(
                            "Allow modifying .decapod/config.toml in this run".to_string(),
                        ),
                    },
                    DecisionOption {
                        id: "deny".to_string(),
                        label: "Deny edit".to_string(),
                        description: Some("Keep .decapod/config.toml unchanged".to_string()),
                    },
                ],
                target_path: Some(approval_key),
            });
        }

        // Everything else under `.decapod/` is machine-owned Decapod state -> HARD DENY.
        return Some(ActionAdmissionOutcome::Deny {
            code: "MACHINE_OWNED_DECAPOD_STATE".to_string(),
            reason: format!(
                "direct mutation of machine-owned Decapod state `{rel_posix}` is forbidden; use Decapod kernel surfaces"
            ),
        });
    }

    None
}

fn evaluate_command_admission(
    canonical_root: &Path,
    command: &str,
    args: &[String],
    reason: &str,
    approved_targets: &[String],
) -> ActionAdmissionOutcome {
    let cmd = command.trim();
    if cmd.is_empty() {
        return ActionAdmissionOutcome::Deny {
            code: "INVALID_COMMAND".to_string(),
            reason: "command must not be empty".to_string(),
        };
    }

    let full_lower = format!("{} {}", cmd, args.join(" ")).to_ascii_lowercase();

    // 1. Absolute hard-deny rules for destructive/privilege-escalation/pipe-to-shell commands.
    let cmd_base = Path::new(cmd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cmd)
        .to_ascii_lowercase();

    if matches!(
        cmd_base.as_str(),
        "sudo" | "su" | "doas" | "mkfs" | "dd" | "shutdown" | "reboot"
    ) {
        return ActionAdmissionOutcome::Deny {
            code: "DESTRUCTIVE_COMMAND_DENIED".to_string(),
            reason: format!("privileged or destructive command `{cmd}` is forbidden"),
        };
    }

    let hard_deny_patterns = [
        "rm -rf",
        "rm -fr",
        "rm -r -f",
        "rm -f -r",
        "git push --force",
        "git push -f",
        "git push --force-with-lease",
        "git reset --hard",
        "git clean -fdx",
        "| sh",
        "| bash",
        "| zsh",
        "|sh",
        "|bash",
        "decapod_skip_admission",
        "decapod_bypass_admission",
        "decapod_disable_policy_gates",
        "chmod 777",
        ".decapod/data",
        ".decapod/governance.json",
    ];
    for pattern in hard_deny_patterns {
        if full_lower.contains(pattern) {
            return ActionAdmissionOutcome::Deny {
                code: "DESTRUCTIVE_COMMAND_DENIED".to_string(),
                reason: format!("command matched forbidden safety rule `{pattern}`"),
            };
        }
    }

    // Also reject shell wrappers running destructive payloads.
    if matches!(cmd_base.as_str(), "sh" | "bash" | "zsh")
        && (full_lower.contains("curl ")
            || full_lower.contains("wget ")
            || full_lower.contains("rm "))
    {
        return ActionAdmissionOutcome::Deny {
            code: "DESTRUCTIVE_COMMAND_DENIED".to_string(),
            reason: "shell execution combining network/removal commands is forbidden".to_string(),
        };
    }

    // 2. High-risk commands requiring explicit human approval.
    let approval_key = format!("cmd:{} {}", cmd_base, args.join(" "));
    let high_risk = matches!(
        cmd_base.as_str(),
        "curl" | "wget" | "ssh" | "scp" | "rsync" | "docker" | "kubectl" | "terraform" | "rm"
    ) || full_lower.starts_with("git push")
        || full_lower.starts_with("cargo publish")
        || full_lower.starts_with("npm publish");

    if high_risk && !approved_targets.iter().any(|t| t == &approval_key) {
        return ActionAdmissionOutcome::RequireApproval {
            decision_id: format!("dec_{}", ulid::Ulid::new().to_string().to_lowercase()),
            title: format!("Approve command: {cmd} {}", args.join(" ")),
            reason: format!(
                "High-risk command requires human approval before execution (rationale: {})",
                redact_secrets(reason)
            ),
            options: vec![
                DecisionOption {
                    id: "approve".to_string(),
                    label: "Approve command".to_string(),
                    description: Some(
                        "Execute this command once in the isolated worktree".to_string(),
                    ),
                },
                DecisionOption {
                    id: "deny".to_string(),
                    label: "Deny command".to_string(),
                    description: Some("Block this command and inform the agent".to_string()),
                },
            ],
            target_path: Some(approval_key),
        };
    }

    ActionAdmissionOutcome::Allow {
        canonical_target: Some(canonical_root.to_path_buf()),
        admission_digest: short_digest(&format!(
            "cmd:{}:{}:{}",
            canonical_root.display(),
            cmd,
            args.join(" ")
        )),
    }
}

// ---------------------------------------------------------------------------
// Internal helpers for git, context resolution, checkpointing, and proof
// ---------------------------------------------------------------------------

fn compute_admission_digest(op: &str, target: &Path) -> String {
    short_digest(&format!("{op}:{}", target.display()))
}

pub fn short_digest(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    format!("{:x}", digest)[..16].to_string()
}

fn sanitize_branch_slug(raw: &str) -> String {
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let collapsed: String = slug
        .split('-')
        .filter(|part| !part.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join("-");
    if collapsed.is_empty() {
        "governed".to_string()
    } else {
        collapsed.chars().take(28).collect()
    }
}

pub fn git_rev_parse_head(dir: &Path) -> Result<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .with_context(|| format!("failed to run git rev-parse HEAD in {}", dir.display()))?;
    if !out.status.success() {
        return Err(anyhow!(
            "git rev-parse HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_current_branch(dir: &Path) -> String {
    Command::new("git")
        .current_dir(dir)
        .args(["symbolic-ref", "--quiet", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "HEAD".to_string())
}

fn git_status_porcelain(dir: &Path) -> String {
    Command::new("git")
        .current_dir(dir)
        .args(["status", "--short"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

fn resolve_bounded_context_common(
    worktree_root: &Path,
    agent_id: &str,
    task_id: &str,
    intent: &str,
    tag: &str,
) -> Result<BoundedContextBundle> {
    let canonical = fs::canonicalize(worktree_root)
        .with_context(|| format!("worktree missing: {}", worktree_root.display()))?;
    let branch = git_current_branch(&canonical);
    let head_sha = git_rev_parse_head(&canonical)?;
    let git_status = git_status_porcelain(&canonical);

    let mut files = Vec::new();
    collect_bounded_files(&canonical, &canonical, 0, 4, 200, &mut files);

    let config_excerpt = fs::read_to_string(canonical.join(".decapod/config.toml"))
        .ok()
        .map(|s| redact_secrets(&s).chars().take(2048).collect::<String>());

    let specs_excerpt = [
        ".decapod/managed/specs/INTENT.md",
        ".decapod/generated/specs/INTENT.md",
    ]
    .iter()
    .find_map(|rel| fs::read_to_string(canonical.join(rel)).ok())
    .map(|s| redact_secrets(&s).chars().take(2048).collect::<String>());

    let proof_commands = discover_proof_commands(&canonical);

    let repo_summary = format!(
        "Worktree `{}` on branch `{}` @ {} ({} files indexed, task `{}` owned by `{}`)",
        canonical.display(),
        branch,
        &head_sha[..12.min(head_sha.len())],
        files.len(),
        task_id,
        agent_id
    );

    let context_ref = format!(
        "ctx_{tag}_{}",
        short_digest(&format!("{}:{}:{}:{}", head_sha, task_id, branch, intent))
    );

    Ok(BoundedContextBundle {
        context_ref,
        repo_summary,
        branch,
        head_sha,
        files,
        git_status,
        config_excerpt,
        specs_excerpt,
        proof_commands,
    })
}

pub fn collect_bounded_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    max_files: usize,
    out: &mut Vec<String>,
) {
    if depth > max_depth || out.len() >= max_files {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if out.len() >= max_files {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(
            name,
            ".git" | "target" | "node_modules" | ".venv" | "__pycache__" | "dist"
        ) {
            continue;
        }
        if path.is_dir() {
            if name == ".decapod" {
                continue;
            }
            collect_bounded_files(root, &path, depth + 1, max_depth, max_files, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn stage_checkpoint_and_commit_native(
    worktree_root: &Path,
    base_branch: &str,
    task_id: &str,
    commit_message: &str,
    summary: &str,
) -> Result<(String, Option<String>)> {
    // Stage modified/new project files inside the isolated worktree.
    let status = git_status_porcelain(worktree_root);
    let mut checkpoint_id: Option<String> = None;

    if !status.trim().is_empty() {
        let add_status = Command::new("git")
            .current_dir(worktree_root)
            .args(["add", "-A"])
            .status()
            .context("failed to run git add -A")?;
        if !add_status.success() {
            return Err(anyhow!("git add -A failed in {}", worktree_root.display()));
        }

        // Unstage machine-owned `.decapod/data` if accidentally tracked/staged.
        let _ = Command::new("git")
            .current_dir(worktree_root)
            .args(["reset", "-q", "HEAD", "--", ".decapod/data"])
            .status();

        // Ensure workbranch governance document exists and record checkpoint if staged material exists.
        if governance_document::load(worktree_root)
            .ok()
            .flatten()
            .is_none()
        {
            let _ = governance_document::initialize_workbranch(
                worktree_root,
                base_branch,
                Some(&BranchWorkContext {
                    title: commit_message.to_string(),
                    intent: summary.to_string(),
                    todo_ids: vec![task_id.to_string()],
                    scope: vec![".".to_string()],
                }),
            );
        }

        let cp_id = format!("cp_{}", ulid::Ulid::new().to_string().to_lowercase());
        let cp_summary = if summary.trim().is_empty() {
            commit_message
        } else {
            summary
        };
        if governance_document::checkpoint(worktree_root, &cp_id, cp_summary, vec![]).is_ok() {
            checkpoint_id = Some(cp_id);
            let _ = Command::new("git")
                .current_dir(worktree_root)
                .args(["add", governance_document::GOVERNANCE_PATH])
                .status();
        }

        // Check if anything is actually staged before committing.
        let diff_cached = Command::new("git")
            .current_dir(worktree_root)
            .args(["diff", "--cached", "--quiet"])
            .status()?;
        if !diff_cached.success() {
            let clean_msg = redact_secrets(commit_message);
            let commit_out = Command::new("git")
                .current_dir(worktree_root)
                .args([
                    "-c",
                    "user.name=Pincher Runtime",
                    "-c",
                    "user.email=pincher@decapod.local",
                    "commit",
                    "-m",
                    &clean_msg,
                ])
                .output()
                .context("failed to execute git commit")?;
            if !commit_out.status.success() {
                return Err(anyhow!(
                    "git commit failed: {}",
                    redact_secrets(&String::from_utf8_lossy(&commit_out.stderr))
                ));
            }
        }
    }

    let head_sha = git_rev_parse_head(worktree_root)?;
    Ok((head_sha, checkpoint_id))
}

/// Discover configured `[proof].commands` from `.decapod/config.toml` or fall
/// back to auto-detected Cargo/Go/Node test runners.
pub fn discover_proof_commands(worktree_root: &Path) -> Vec<String> {
    let config_path = worktree_root.join(".decapod/config.toml");
    if let Ok(raw) = fs::read_to_string(&config_path)
        && let Ok(parsed) = raw.parse::<toml::Value>()
        && let Some(cmds) = parsed
            .get("proof")
            .and_then(|p| p.get("commands"))
            .and_then(|c| c.as_array())
    {
        let mut configured = Vec::new();
        for entry in cmds {
            if let Some(s) = entry.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    configured.push(trimmed.to_string());
                }
            } else if let Some(tbl) = entry.as_table()
                && let Some(cmd) = tbl.get("command").and_then(|v| v.as_str())
            {
                let mut parts = vec![cmd.trim().to_string()];
                if let Some(args) = tbl.get("args").and_then(|v| v.as_array()) {
                    for arg in args {
                        if let Some(a) = arg.as_str() {
                            parts.push(a.to_string());
                        }
                    }
                }
                let joined = parts.join(" ");
                if !joined.trim().is_empty() {
                    configured.push(joined);
                }
            }
        }
        if !configured.is_empty() {
            return configured;
        }
    }

    let mut detected = Vec::new();
    if worktree_root.join("Cargo.toml").exists() {
        detected.push("cargo test".to_string());
    } else if worktree_root.join("go.mod").exists() {
        detected.push("go test ./...".to_string());
    } else if worktree_root.join("package.json").exists() {
        detected.push("npm test".to_string());
    }
    detected
}

/// Environment variables scrubbed before executing any user/proof subprocess.
pub const SCRUBBED_SECRET_ENV_VARS: &[&str] = &[
    "PINCHER_API_KEY",
    "NVIDIA_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "ANTHROPIC_API_KEY",
    "DECAPOD_SESSION_PASSWORD",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

fn run_proof_command(worktree_root: &Path, cmd_str: &str) -> CommandCheckResult {
    let mut cmd = Command::new("sh");
    cmd.current_dir(worktree_root)
        .args(["-c", cmd_str])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for var in SCRUBBED_SECRET_ENV_VARS {
        cmd.env_remove(var);
    }

    match cmd.output() {
        Ok(out) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            let excerpt: String = redact_secrets(&combined).chars().take(4000).collect();
            CommandCheckResult {
                command: cmd_str.to_string(),
                passed: out.status.success(),
                exit_code: out.status.code(),
                output_excerpt: excerpt,
            }
        }
        Err(err) => CommandCheckResult {
            command: cmd_str.to_string(),
            passed: false,
            exit_code: None,
            output_excerpt: format!("failed to spawn command: {err}"),
        },
    }
}

fn is_offline_local_repo_nonfatal(failure: &str, repo_root: &Path) -> bool {
    let has_remote = Command::new("git")
        .current_dir(repo_root)
        .args(["remote"])
        .output()
        .ok()
        .map(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false);
    if has_remote {
        return false;
    }
    let lower = failure.to_ascii_lowercase();
    let offline_codes = [
        "fingerprint_only_specs",
        "specs_manifest",
        "missing_specs",
        "living_specs",
        "remote",
        "origin/",
        "entrypoint",
        "dockerfile",
        "claude.md",
        "gemini.md",
        "codex.md",
        "agents.md missing",
        ".decapod/readme.md missing",
        "plan_missing",
        "needs_plan_approval",
        "authoring_actor_required",
        "trajectory",
        "workunit",
        "session_required",
        "awareness",
        "github",
        "buildkite",
        "container_workspace_required",
        "no such file or directory",
    ];
    offline_codes.iter().any(|needle| lower.contains(needle))
}

fn initialize_all_decapod_stores(data_dir: &Path) -> Result<()> {
    todo::initialize_todo_db(data_dir)
        .map_err(|e| anyhow!("failed to initialize decapod todo db: {e}"))?;
    let _ = archive::initialize_archive_db(data_dir);
    let _ = health::initialize_health_db(data_dir);
    let _ = policy::initialize_policy_db(data_dir);
    let _ = decide::initialize_decide_db(data_dir);
    let _ = federation::initialize_federation_db(data_dir);
    let _ = aptitude::initialize_aptitude_db(data_dir);
    let _ = feedback::initialize_feedback_db(data_dir);
    let _ = cron::initialize_cron_db(data_dir);
    let _ = lcm::initialize_lcm_db(data_dir);
    let _ = reflex::initialize_reflex_db(data_dir);
    Ok(())
}

/// Collect modified files relative to base branch in a worktree.
pub fn list_modified_files(worktree_root: &Path, base_branch: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for args in [
        vec!["diff", "--name-only", base_branch],
        vec!["status", "--porcelain"],
    ] {
        if let Ok(out) = Command::new("git")
            .current_dir(worktree_root)
            .args(&args)
            .output()
            && out.status.success()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let file = if args[0] == "status" && trimmed.len() > 3 {
                    trimmed[3..].trim()
                } else {
                    trimmed
                };
                if !file.is_empty() && !file.starts_with(".decapod/data") {
                    set.insert(file.to_string());
                }
            }
        }
    }
    set.into_iter().collect()
}
