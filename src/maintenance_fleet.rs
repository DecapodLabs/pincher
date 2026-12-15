//! Policy-bounded autonomous maintenance fleet runner (`pincher.maintenance-runner.v1`,
//! consuming `decapod.maintenance-program.v1` and pre-merge `inquisition.simulate`
//! `decapod.simulation-report.v1`) (#43).
//!
//! Supports all four autonomous maintenance loop classes:
//! - [`MaintenanceLoopClass::CveRemediation`] (`cve_reachable`)
//! - [`MaintenanceLoopClass::FlakyTestQuarantineAndFix`] (`flake_rate_exceeded`)
//! - [`MaintenanceLoopClass::IacDriftReconciliation`] (`iac_drifted`)
//! - [`MaintenanceLoopClass::PqCryptoMigration`] (`cbom_classical_crypto`)
//!
//! Hard anti-runaway & zero-fabrication invariants:
//! - Exact-integer [`ResourceBudgetCap`] and [`ResourceMeterReceipt`] accounting.
//! - Monotonic retry ceilings (`<= MAX_BOUNDED_RETRY_ATTEMPTS`), concurrency
//!   worktree ceilings, canonical path allowlists, and blast-radius caps.
//! - Automatic circuit-breaker trip on repeated consecutive failures or stale
//!   repository baseline (`accepted_base_sha` drift).
//! - Pre-merge `inquisition.simulate` counterfactual self-checks (`grants_readiness == false`,
//!   `authoritative == false`) before any PR proposal.
//! - Authoritative commit-anchored `decapod validate` proof REQUIRED before any
//!   promotion/merge proposal — zero self-certification, zero auto-merge without proof.
//! - Zero-transcript [`HandoffEnvelopeV2`] (`decapod.handoff-envelope.v2`) emitted
//!   on every escalation or circuit-breaker halt.

use crate::governed_run::{
    CustodyBinding, MAX_BOUNDED_RETRY_ATTEMPTS, RepositoryRef, ResourceBudgetCap,
    ResourceMeterAccumulator, ResourceMeterReceipt, SessionRef, TaskRef, WorkUnitRef, WorkspaceRef,
};
use crate::host_contract::{
    HANDOFF_ENVELOPE_V2_SCHEMA_VERSION, HandoffEnvelopeV2, RejectedHypothesisRecord,
    deserialize_non_readiness_flag, redact_secrets,
};
use crate::kernel_adapter::path_within_scope;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Component, Path};

/// Canonical schema version for declarative maintenance program contracts (#43).
pub const MAINTENANCE_PROGRAM_SCHEMA_VERSION: &str = "decapod.maintenance-program.v1";

/// Canonical schema version for Pincher's maintenance fleet runner receipts (#43).
pub const MAINTENANCE_RUNNER_SCHEMA_VERSION: &str = "pincher.maintenance-runner.v1";

/// Canonical schema version for pre-merge counterfactual simulation reports (`inquisition.simulate`, #43).
pub const SIMULATION_REPORT_SCHEMA_VERSION: &str = "decapod.simulation-report.v1";

/// Hard upper bound on concurrent maintenance worktrees per fleet wave.
pub const MAX_MAINTENANCE_CONCURRENT_WORKTREES: u32 = 16;

/// Supported autonomous maintenance loop classes (#43).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceLoopClass {
    CveRemediation,
    FlakyTestQuarantineAndFix,
    IacDriftReconciliation,
    PqCryptoMigration,
}

impl MaintenanceLoopClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CveRemediation => "cve_remediation",
            Self::FlakyTestQuarantineAndFix => "flaky_test_quarantine_and_fix",
            Self::IacDriftReconciliation => "iac_drift_reconciliation",
            Self::PqCryptoMigration => "pq_crypto_migration",
        }
    }

    pub fn expected_trigger(self) -> MaintenanceTriggerPredicate {
        match self {
            Self::CveRemediation => MaintenanceTriggerPredicate::CveReachable,
            Self::FlakyTestQuarantineAndFix => MaintenanceTriggerPredicate::FlakeRateExceeded,
            Self::IacDriftReconciliation => MaintenanceTriggerPredicate::IacDrifted,
            Self::PqCryptoMigration => MaintenanceTriggerPredicate::CbomClassicalCrypto,
        }
    }
}

/// Declarative trigger predicates defined by `decapod.maintenance-program.v1` (#43).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceTriggerPredicate {
    CveReachable,
    FlakeRateExceeded,
    IacDrifted,
    CbomClassicalCrypto,
    SpecStale,
}

fn default_maintenance_program_schema_version() -> String {
    MAINTENANCE_PROGRAM_SCHEMA_VERSION.to_string()
}

/// Policy-bounded maintenance program contract (`decapod.maintenance-program.v1`, #43).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceProgramContract {
    #[serde(default = "default_maintenance_program_schema_version")]
    pub schema_version: String,
    pub program_id: String,
    pub loop_class: MaintenanceLoopClass,
    pub trigger_predicate: MaintenanceTriggerPredicate,
    pub repo_id: String,
    pub accepted_base_sha: String,
    /// Canonical repository-relative path allowlist constraining blast radius.
    #[serde(default)]
    pub path_allowlist: Vec<String>,
    pub max_blast_radius_files: u32,
    pub max_concurrent_worktrees: u32,
    pub max_retry_attempts: u32,
    pub consecutive_failure_breaker_threshold: u32,
    pub budget_cap: ResourceBudgetCap,
    #[serde(default)]
    pub required_proof_lanes: Vec<String>,
    #[serde(default)]
    pub escalation_conditions: Vec<String>,
}

/// Typed validation/runtime error for maintenance program policy checks (#43).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MaintenanceContractError {
    #[error("{code}: {reason}")]
    InvalidContract { code: String, reason: String },
}

impl MaintenanceProgramContract {
    /// Fail-closed validation of all anti-runaway bounds, scope allowlists, and proof lanes.
    pub fn validate(&self) -> Result<Vec<String>, MaintenanceContractError> {
        if self.schema_version != MAINTENANCE_PROGRAM_SCHEMA_VERSION {
            return Err(MaintenanceContractError::InvalidContract {
                code: "MAINTENANCE_SCHEMA_INVALID".to_string(),
                reason: format!(
                    "expected `{MAINTENANCE_PROGRAM_SCHEMA_VERSION}`, got `{}`",
                    self.schema_version
                ),
            });
        }
        if self.program_id.trim().is_empty()
            || self.repo_id.trim().is_empty()
            || self.accepted_base_sha.trim().is_empty()
        {
            return Err(MaintenanceContractError::InvalidContract {
                code: "MAINTENANCE_IDENTITY_MISSING".to_string(),
                reason: "program_id, repo_id, and accepted_base_sha must be non-empty".to_string(),
            });
        }
        if self.max_blast_radius_files == 0 {
            return Err(MaintenanceContractError::InvalidContract {
                code: "MAINTENANCE_BLAST_RADIUS_INVALID".to_string(),
                reason: "max_blast_radius_files must be >= 1".to_string(),
            });
        }
        if self.max_concurrent_worktrees == 0
            || self.max_concurrent_worktrees > MAX_MAINTENANCE_CONCURRENT_WORKTREES
        {
            return Err(MaintenanceContractError::InvalidContract {
                code: "MAINTENANCE_CONCURRENCY_INVALID".to_string(),
                reason: format!(
                    "max_concurrent_worktrees must be in 1..={MAX_MAINTENANCE_CONCURRENT_WORKTREES}"
                ),
            });
        }
        if self.max_retry_attempts == 0 || self.max_retry_attempts > MAX_BOUNDED_RETRY_ATTEMPTS {
            return Err(MaintenanceContractError::InvalidContract {
                code: "MAINTENANCE_RETRY_CAP_INVALID".to_string(),
                reason: format!("max_retry_attempts must be in 1..={MAX_BOUNDED_RETRY_ATTEMPTS}"),
            });
        }
        if self.consecutive_failure_breaker_threshold == 0 {
            return Err(MaintenanceContractError::InvalidContract {
                code: "MAINTENANCE_CIRCUIT_BREAKER_INVALID".to_string(),
                reason: "consecutive_failure_breaker_threshold must be >= 1".to_string(),
            });
        }
        let has_validate_lane = self.required_proof_lanes.iter().any(|l| {
            let norm = l.trim().to_ascii_lowercase();
            norm == "decapod validate" || norm == "decapod_validate" || norm == "validate"
        });
        if !has_validate_lane {
            return Err(MaintenanceContractError::InvalidContract {
                code: "MAINTENANCE_PROOF_LANE_REQUIRED".to_string(),
                reason:
                    "required_proof_lanes must include `decapod validate` (zero self-certification)"
                        .to_string(),
            });
        }
        if self.path_allowlist.is_empty() {
            return Err(MaintenanceContractError::InvalidContract {
                code: "MAINTENANCE_ALLOWLIST_EMPTY".to_string(),
                reason: "path_allowlist must explicitly bound maintenance blast radius".to_string(),
            });
        }
        canonicalize_relative_scope_paths(&self.path_allowlist)
            .map_err(|(code, reason)| MaintenanceContractError::InvalidContract { code, reason })
    }

    pub fn contract_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "program_id": &self.program_id,
            "loop_class": self.loop_class,
            "trigger_predicate": self.trigger_predicate,
            "repo_id": &self.repo_id,
            "accepted_base_sha": &self.accepted_base_sha,
            "path_allowlist": &self.path_allowlist,
            "max_blast_radius_files": self.max_blast_radius_files,
            "max_concurrent_worktrees": self.max_concurrent_worktrees,
            "max_retry_attempts": self.max_retry_attempts,
            "consecutive_failure_breaker_threshold": self.consecutive_failure_breaker_threshold,
            "budget_cap": &self.budget_cap,
            "required_proof_lanes": &self.required_proof_lanes,
            "escalation_conditions": &self.escalation_conditions,
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }
}

fn default_simulation_report_schema_version() -> String {
    SIMULATION_REPORT_SCHEMA_VERSION.to_string()
}

fn default_true_flag() -> bool {
    true
}

/// Pre-merge counterfactual impact & what-if simulation report (`inquisition.simulate`, #43).
/// Strictly non-authoritative (`grants_readiness == false`, `authoritative == false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreMergeSimulationReport {
    #[serde(default = "default_simulation_report_schema_version")]
    pub schema_version: String,
    pub simulation_id: String,
    pub base_sha: String,
    pub head_sha: String,
    pub predicted_blast_radius_files: u32,
    #[serde(default)]
    pub breaking_schema_changes: Vec<String>,
    pub secret_or_iam_drift_detected: bool,
    #[serde(default)]
    pub affected_compliance_controls: Vec<String>,
    #[serde(default)]
    pub blind_spots: Vec<String>,
    #[serde(default = "default_true_flag")]
    pub counterfactual_estimate: bool,
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub authoritative: bool,
}

impl PreMergeSimulationReport {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != SIMULATION_REPORT_SCHEMA_VERSION {
            return Err(format!(
                "expected `{SIMULATION_REPORT_SCHEMA_VERSION}`, got `{}`",
                self.schema_version
            ));
        }
        if self.grants_readiness || self.authoritative {
            return Err(
                "SIMULATION_AUTHORITY_SPOOFING_DENIED: inquisition.simulate never grants readiness"
                    .to_string(),
            );
        }
        if !self.counterfactual_estimate {
            return Err(
                "SIMULATION_MUST_BE_COUNTERFACTUAL: simulation predictions must set counterfactual_estimate=true"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn has_blocking_regression(&self, max_blast_radius_files: u32) -> Option<String> {
        if !self.breaking_schema_changes.is_empty() {
            return Some(format!(
                "SIMULATION_BREAKING_SCHEMA_REGRESSION: {}",
                self.breaking_schema_changes.join(", ")
            ));
        }
        if self.secret_or_iam_drift_detected {
            return Some(
                "SIMULATION_SECRET_OR_IAM_DRIFT: unexpected credential/IAM binding drift predicted"
                    .to_string(),
            );
        }
        if self.predicted_blast_radius_files > max_blast_radius_files {
            return Some(format!(
                "SIMULATION_BLAST_RADIUS_EXCEEDED: predicted {} files > limit {}",
                self.predicted_blast_radius_files, max_blast_radius_files
            ));
        }
        None
    }
}

/// One maintenance work item discovered by a trigger predicate (#43).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceCandidateItem {
    pub item_id: String,
    pub trigger_id: String,
    pub loop_class: MaintenanceLoopClass,
    pub summary: String,
    pub baseline_commit_sha: String,
    /// Repository-relative paths proposed for modification by this item.
    #[serde(default)]
    pub target_paths: Vec<String>,
    /// Optional structured finding identifier (e.g., `CVE-2026-1234`, test name, IaC stack, CBOM cipher).
    pub finding_ref: String,
    #[serde(default)]
    pub ambiguous: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ambiguity_reason: Option<String>,
}

/// Result of one bounded maintenance remediation attempt inside an isolated worktree (#43).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceAttemptResult {
    pub todo_id: String,
    pub worktree_branch: String,
    pub candidate_sha: String,
    pub touched_paths: Vec<String>,
    pub simulation: Option<PreMergeSimulationReport>,
    pub decapod_validate_passed: bool,
    pub validation_receipt_digest: Option<String>,
    pub satisfied_proof_lanes: Vec<String>,
    pub failure_reason: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub wall_clock_ms: u64,
    pub bytes_written: u128,
}

/// Pluggable isolated-worktree executor for maintenance candidate items (#43).
pub trait MaintenanceItemExecutor: Send + Sync {
    fn execute_attempt(
        &self,
        contract: &MaintenanceProgramContract,
        item: &MaintenanceCandidateItem,
        attempt: u32,
    ) -> MaintenanceAttemptResult;
}

/// Explicit circuit-breaker state for the maintenance fleet runner (#43).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CircuitBreakerState {
    Closed {
        consecutive_failures: u32,
    },
    Tripped {
        code: String,
        reason: String,
        consecutive_failures: u32,
        tripped_at: DateTime<Utc>,
    },
}

/// Full causal lineage linking trigger observation -> todo -> worktree -> candidate -> validation (#43).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceCausalLineage {
    pub trigger_id: String,
    pub finding_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_todo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_receipt_digest: Option<String>,
}

/// Per-item truthful maintenance outcome (#43).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceItemStatus {
    /// Independently verified by commit-anchored `decapod validate` + non-breaking simulation.
    /// Ready for PR review (NEVER self-certified or auto-merged without accepted policy proof).
    PromotionProposed,
    /// Escalated with a zero-transcript `HandoffEnvelopeV2` (ambiguity, retries exhausted, or policy hold).
    EscalatedHandoff,
    /// Stopped immediately because the fleet circuit breaker tripped.
    CircuitBreakerHalted,
    /// Rejected because item or repository baseline drifted from `accepted_base_sha`.
    RejectedStaleBaseline,
    /// Rejected because target/touched paths escape `path_allowlist` or exceed `max_blast_radius_files`.
    RejectedScopeBlastRadius,
    /// Rejected because exact-integer `ResourceBudgetCap` was crossed.
    RejectedBudgetExceeded,
    /// Rejected because pre-merge `inquisition.simulate` predicted a breaking regression.
    RejectedSimulationRegression,
    /// Rejected because authoritative `decapod validate` proof was missing or failed.
    ValidationProofRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceItemOutcome {
    pub item_id: String,
    pub loop_class: MaintenanceLoopClass,
    pub status: MaintenanceItemStatus,
    pub attempts_used: u32,
    pub lineage: MaintenanceCausalLineage,
    pub auto_merged: bool,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_envelope_id: Option<String>,
}

fn default_maintenance_runner_schema_version() -> String {
    MAINTENANCE_RUNNER_SCHEMA_VERSION.to_string()
}

/// Deterministic tamper-evident receipt emitted for one autonomous maintenance fleet wave (#43).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceFleetRunReceipt {
    #[serde(default = "default_maintenance_runner_schema_version")]
    pub schema_version: String,
    pub run_id: String,
    pub program_id: String,
    pub contract_digest: String,
    pub loop_class: MaintenanceLoopClass,
    pub repo_id: String,
    pub accepted_base_sha: String,
    pub observed_live_base_sha: String,
    pub items_submitted: u64,
    pub items_evaluated: u64,
    pub proposals_verified: u64,
    pub escalations_emitted: u64,
    pub concurrency_deferred: u64,
    pub circuit_breaker: CircuitBreakerState,
    pub outcomes: Vec<MaintenanceItemOutcome>,
    pub handoff_envelopes: Vec<HandoffEnvelopeV2>,
    pub resource_meter: ResourceMeterReceipt,
    pub receipt_digest: String,
    pub completed_at: DateTime<Utc>,
}

impl MaintenanceFleetRunReceipt {
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "run_id": &self.run_id,
            "program_id": &self.program_id,
            "contract_digest": &self.contract_digest,
            "loop_class": self.loop_class,
            "repo_id": &self.repo_id,
            "accepted_base_sha": &self.accepted_base_sha,
            "observed_live_base_sha": &self.observed_live_base_sha,
            "items_submitted": self.items_submitted,
            "items_evaluated": self.items_evaluated,
            "proposals_verified": self.proposals_verified,
            "escalations_emitted": self.escalations_emitted,
            "concurrency_deferred": self.concurrency_deferred,
            "circuit_breaker": &self.circuit_breaker,
            "outcomes": &self.outcomes,
            "handoff_envelope_digests": self.handoff_envelopes.iter().map(|h| &h.envelope_digest).collect::<Vec<_>>(),
            "resource_meter_digest": &self.resource_meter.receipt_digest,
            "completed_at": self.completed_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }
}

/// Policy-bounded autonomous maintenance fleet runner (`pincher.maintenance-runner.v1`, #43).
pub struct MaintenanceFleetRunner {
    model_id: String,
    provider_id: String,
}

impl MaintenanceFleetRunner {
    pub fn new(model_id: impl Into<String>, provider_id: impl Into<String>) -> Self {
        Self {
            model_id: model_id.into(),
            provider_id: provider_id.into(),
        }
    }

    /// Execute one policy-bounded maintenance fleet wave over `items`, respecting:
    /// - Canonical `path_allowlist` & `max_blast_radius_files`
    /// - `max_concurrent_worktrees` wave ceiling
    /// - `max_retry_attempts` monotonic ceiling
    /// - Exact-integer `ResourceBudgetCap`
    /// - Baseline freshness (`observed_live_base_sha == contract.accepted_base_sha`)
    /// - Pre-merge `inquisition.simulate` counterfactual regression checks
    /// - Consecutive-failure circuit breaker
    /// - Authoritative commit-anchored `decapod validate` proof requirement
    /// - Zero-transcript `HandoffEnvelopeV2` emission on every escalation.
    pub fn run_wave(
        &self,
        contract: &MaintenanceProgramContract,
        observed_live_base_sha: &str,
        items: &[MaintenanceCandidateItem],
        executor: &dyn MaintenanceItemExecutor,
    ) -> Result<MaintenanceFleetRunReceipt, MaintenanceContractError> {
        let canonical_allowlist = contract.validate()?;
        let run_id = format!("mnt_{}", ulid::Ulid::new().to_string().to_lowercase());
        let contract_digest = contract.contract_digest();

        let fleet_custody = CustodyBinding {
            session: SessionRef::new(format!("sess_{}", contract.program_id)).ok(),
            task: TaskRef::new(format!("prog_{}", contract.program_id)).ok(),
            work_unit: WorkUnitRef::new(format!("wu_{}", contract.program_id)).ok(),
            repository: RepositoryRef::new(&contract.repo_id).ok(),
            workspace: WorkspaceRef::new(format!("fleet:{}", contract.program_id)).ok(),
        };
        let mut meter = ResourceMeterAccumulator::new(
            &run_id,
            fleet_custody,
            &self.model_id,
            &self.provider_id,
        )
        .with_git_anchor(Some(contract.accepted_base_sha.clone()), None, None);

        let mut outcomes = Vec::new();
        let mut handoff_envelopes = Vec::new();
        let mut consecutive_failures = 0u32;
        let mut circuit_breaker = CircuitBreakerState::Closed {
            consecutive_failures: 0,
        };
        let mut proposals_verified = 0u64;
        let mut escalations_emitted = 0u64;
        let mut concurrency_deferred = 0u64;
        let mut items_evaluated = 0u64;

        let make_handoff = |item: &MaintenanceCandidateItem,
                            lineage: &MaintenanceCausalLineage,
                            terminal_state: &str,
                            reason: &str,
                            rejected: Vec<RejectedHypothesisRecord>|
         -> Option<HandoffEnvelopeV2> {
            let mut env = HandoffEnvelopeV2 {
                schema_version: HANDOFF_ENVELOPE_V2_SCHEMA_VERSION.to_string(),
                envelope_id: format!("hnd_{}", ulid::Ulid::new().to_string().to_lowercase()),
                run_id: run_id.clone(),
                intent_id: format!("maint:{}:{}", contract.program_id, item.item_id),
                correlation_id: format!("corr:{}:{}", contract.program_id, item.trigger_id),
                converged_intent: format!(
                    "[{}] {} ({})",
                    item.loop_class.as_str(),
                    redact_secrets(&item.summary),
                    redact_secrets(&item.finding_ref)
                ),
                terminal_state: terminal_state.to_string(),
                repo_id: contract.repo_id.clone(),
                branch: lineage.worktree_branch.clone(),
                commit_sha: lineage.candidate_sha.clone(),
                base_sha: Some(contract.accepted_base_sha.clone()),
                task_id: lineage.generated_todo_id.clone(),
                work_unit_id: lineage
                    .generated_todo_id
                    .as_ref()
                    .map(|t| format!("wu_{t}")),
                lease_generation: None,
                evidence_refs: lineage
                    .validation_receipt_digest
                    .iter()
                    .map(|d| format!("validation:{d}"))
                    .chain(
                        lineage
                            .simulation_id
                            .iter()
                            .map(|s| format!("simulation:{s}")),
                    )
                    .collect(),
                unresolved_assumptions: vec![redact_secrets(reason)],
                open_obligations: vec![format!(
                    "Review escalated maintenance item {} ({})",
                    item.item_id, item.finding_ref
                )],
                rejected_hypotheses: rejected,
                consumed_capsule_digests: Vec::new(),
                raw_transcript_included: false,
                grants_readiness: false,
                envelope_digest: String::new(),
                created_at: Utc::now(),
            };
            env = env.finalize().ok()?;
            Some(env)
        };

        // Baseline staleness check BEFORE running any worktree mutation.
        if observed_live_base_sha.trim().is_empty()
            || observed_live_base_sha != contract.accepted_base_sha
        {
            let reason = format!(
                "MAINTENANCE_STALE_BASELINE: live base `{observed_live_base_sha}` diverged from accepted_base_sha `{}`",
                contract.accepted_base_sha
            );
            circuit_breaker = CircuitBreakerState::Tripped {
                code: "MAINTENANCE_STALE_BASELINE".to_string(),
                reason: reason.clone(),
                consecutive_failures: 1,
                tripped_at: Utc::now(),
            };
            for item in items {
                let lineage = MaintenanceCausalLineage {
                    trigger_id: item.trigger_id.clone(),
                    finding_ref: item.finding_ref.clone(),
                    generated_todo_id: None,
                    worktree_branch: None,
                    candidate_sha: None,
                    simulation_id: None,
                    validation_receipt_digest: None,
                };
                let h = make_handoff(item, &lineage, "blocked", &reason, vec![]);
                let hid = h.as_ref().map(|e| e.envelope_id.clone());
                if let Some(env) = h {
                    handoff_envelopes.push(env);
                    escalations_emitted += 1;
                }
                outcomes.push(MaintenanceItemOutcome {
                    item_id: item.item_id.clone(),
                    loop_class: item.loop_class,
                    status: MaintenanceItemStatus::RejectedStaleBaseline,
                    attempts_used: 0,
                    lineage,
                    auto_merged: false,
                    detail: reason.clone(),
                    handoff_envelope_id: hid,
                });
            }
            let meter_receipt = meter.finalize_receipt(Some(&contract.budget_cap));
            let mut receipt = MaintenanceFleetRunReceipt {
                schema_version: MAINTENANCE_RUNNER_SCHEMA_VERSION.to_string(),
                run_id,
                program_id: contract.program_id.clone(),
                contract_digest,
                loop_class: contract.loop_class,
                repo_id: contract.repo_id.clone(),
                accepted_base_sha: contract.accepted_base_sha.clone(),
                observed_live_base_sha: observed_live_base_sha.to_string(),
                items_submitted: u64::try_from(items.len()).unwrap_or(u64::MAX),
                items_evaluated: 0,
                proposals_verified: 0,
                escalations_emitted,
                concurrency_deferred: 0,
                circuit_breaker,
                outcomes,
                handoff_envelopes,
                resource_meter: meter_receipt,
                receipt_digest: String::new(),
                completed_at: Utc::now(),
            };
            receipt.receipt_digest = receipt.compute_digest();
            return Ok(receipt);
        }

        let max_wave_items = usize::try_from(contract.max_concurrent_worktrees).unwrap_or(1);

        for (idx, item) in items.iter().enumerate() {
            let mut lineage = MaintenanceCausalLineage {
                trigger_id: item.trigger_id.clone(),
                finding_ref: item.finding_ref.clone(),
                generated_todo_id: None,
                worktree_branch: None,
                candidate_sha: None,
                simulation_id: None,
                validation_receipt_digest: None,
            };

            // Enforce concurrency ceiling per fleet wave.
            if idx >= max_wave_items {
                concurrency_deferred += 1;
                outcomes.push(MaintenanceItemOutcome {
                    item_id: item.item_id.clone(),
                    loop_class: item.loop_class,
                    status: MaintenanceItemStatus::EscalatedHandoff,
                    attempts_used: 0,
                    lineage,
                    auto_merged: false,
                    detail: format!(
                        "MAINTENANCE_CONCURRENCY_CEILING: deferred beyond max_concurrent_worktrees={}",
                        contract.max_concurrent_worktrees
                    ),
                    handoff_envelope_id: None,
                });
                continue;
            }

            // If circuit breaker is already tripped, halt remaining items immediately.
            if matches!(circuit_breaker, CircuitBreakerState::Tripped { .. }) {
                let reason = match &circuit_breaker {
                    CircuitBreakerState::Tripped { reason, .. } => reason.clone(),
                    CircuitBreakerState::Closed { .. } => unreachable!(),
                };
                let h = make_handoff(item, &lineage, "blocked", &reason, vec![]);
                let hid = h.as_ref().map(|e| e.envelope_id.clone());
                if let Some(env) = h {
                    handoff_envelopes.push(env);
                    escalations_emitted += 1;
                }
                outcomes.push(MaintenanceItemOutcome {
                    item_id: item.item_id.clone(),
                    loop_class: item.loop_class,
                    status: MaintenanceItemStatus::CircuitBreakerHalted,
                    attempts_used: 0,
                    lineage,
                    auto_merged: false,
                    detail: reason,
                    handoff_envelope_id: hid,
                });
                continue;
            }

            items_evaluated += 1;

            // Check loop class matches contract.
            if item.loop_class != contract.loop_class {
                let reason = format!(
                    "MAINTENANCE_LOOP_CLASS_MISMATCH: item loop `{}` does not match program `{}`",
                    item.loop_class.as_str(),
                    contract.loop_class.as_str()
                );
                let h = make_handoff(item, &lineage, "blocked", &reason, vec![]);
                let hid = h.as_ref().map(|e| e.envelope_id.clone());
                if let Some(env) = h {
                    handoff_envelopes.push(env);
                    escalations_emitted += 1;
                }
                outcomes.push(MaintenanceItemOutcome {
                    item_id: item.item_id.clone(),
                    loop_class: item.loop_class,
                    status: MaintenanceItemStatus::EscalatedHandoff,
                    attempts_used: 0,
                    lineage,
                    auto_merged: false,
                    detail: reason,
                    handoff_envelope_id: hid,
                });
                continue;
            }

            // Per-item baseline staleness check.
            if item.baseline_commit_sha != contract.accepted_base_sha {
                let reason = format!(
                    "MAINTENANCE_STALE_BASELINE: item baseline `{}` != accepted_base_sha `{}`",
                    item.baseline_commit_sha, contract.accepted_base_sha
                );
                let h = make_handoff(item, &lineage, "blocked", &reason, vec![]);
                let hid = h.as_ref().map(|e| e.envelope_id.clone());
                if let Some(env) = h {
                    handoff_envelopes.push(env);
                    escalations_emitted += 1;
                }
                outcomes.push(MaintenanceItemOutcome {
                    item_id: item.item_id.clone(),
                    loop_class: item.loop_class,
                    status: MaintenanceItemStatus::RejectedStaleBaseline,
                    attempts_used: 0,
                    lineage,
                    auto_merged: false,
                    detail: reason,
                    handoff_envelope_id: hid,
                });
                continue;
            }

            // Explicit ambiguity escalates cleanly with zero-transcript handoff.
            if item.ambiguous {
                let reason = item.ambiguity_reason.clone().unwrap_or_else(|| {
                    "MAINTENANCE_AMBIGUITY_ESCALATION: requires human decision".to_string()
                });
                let h = make_handoff(item, &lineage, "blocked", &reason, vec![]);
                let hid = h.as_ref().map(|e| e.envelope_id.clone());
                if let Some(env) = h {
                    handoff_envelopes.push(env);
                    escalations_emitted += 1;
                }
                outcomes.push(MaintenanceItemOutcome {
                    item_id: item.item_id.clone(),
                    loop_class: item.loop_class,
                    status: MaintenanceItemStatus::EscalatedHandoff,
                    attempts_used: 0,
                    lineage,
                    auto_merged: false,
                    detail: reason,
                    handoff_envelope_id: hid,
                });
                continue;
            }

            // Pre-execution path allowlist & blast-radius validation.
            if let Err(reason) = validate_target_paths(
                &item.target_paths,
                &canonical_allowlist,
                contract.max_blast_radius_files,
            ) {
                let h = make_handoff(item, &lineage, "blocked", &reason, vec![]);
                let hid = h.as_ref().map(|e| e.envelope_id.clone());
                if let Some(env) = h {
                    handoff_envelopes.push(env);
                    escalations_emitted += 1;
                }
                outcomes.push(MaintenanceItemOutcome {
                    item_id: item.item_id.clone(),
                    loop_class: item.loop_class,
                    status: MaintenanceItemStatus::RejectedScopeBlastRadius,
                    attempts_used: 0,
                    lineage,
                    auto_merged: false,
                    detail: reason,
                    handoff_envelope_id: hid,
                });
                continue;
            }

            // Check fleet budget before running attempts.
            if let Some(esc) = meter.evaluate_budget_cap(&contract.budget_cap) {
                let reason = format!("MAINTENANCE_BUDGET_EXCEEDED: {}", esc.summary);
                let h = make_handoff(item, &lineage, "blocked", &reason, vec![]);
                let hid = h.as_ref().map(|e| e.envelope_id.clone());
                if let Some(env) = h {
                    handoff_envelopes.push(env);
                    escalations_emitted += 1;
                }
                outcomes.push(MaintenanceItemOutcome {
                    item_id: item.item_id.clone(),
                    loop_class: item.loop_class,
                    status: MaintenanceItemStatus::RejectedBudgetExceeded,
                    attempts_used: 0,
                    lineage,
                    auto_merged: false,
                    detail: reason,
                    handoff_envelope_id: hid,
                });
                continue;
            }

            // Execute bounded retries for this item.
            let mut rejected_hypotheses = Vec::new();
            let mut final_outcome: Option<MaintenanceItemOutcome> = None;

            for attempt in 1..=contract.max_retry_attempts {
                let res = executor.execute_attempt(contract, item, attempt);
                meter.record_token_usage(
                    res.input_tokens,
                    res.output_tokens,
                    Some(0),
                    Some(0),
                    attempt > 1,
                );
                meter.record_wall_clock_ms(res.wall_clock_ms);
                meter.record_bytes_written(res.bytes_written);
                meter.record_tool_invocation();
                if attempt > 1 {
                    meter.record_retry();
                }

                lineage.generated_todo_id = Some(res.todo_id.clone());
                lineage.worktree_branch = Some(res.worktree_branch.clone());
                lineage.candidate_sha = Some(res.candidate_sha.clone());
                lineage.simulation_id = res.simulation.as_ref().map(|s| s.simulation_id.clone());
                lineage.validation_receipt_digest = res.validation_receipt_digest.clone();

                // Post-attempt exact budget check.
                if let Some(esc) = meter.evaluate_budget_cap(&contract.budget_cap) {
                    let reason = format!("MAINTENANCE_BUDGET_EXCEEDED: {}", esc.summary);
                    let h = make_handoff(
                        item,
                        &lineage,
                        "blocked",
                        &reason,
                        rejected_hypotheses.clone(),
                    );
                    let hid = h.as_ref().map(|e| e.envelope_id.clone());
                    if let Some(env) = h {
                        handoff_envelopes.push(env);
                        escalations_emitted += 1;
                    }
                    final_outcome = Some(MaintenanceItemOutcome {
                        item_id: item.item_id.clone(),
                        loop_class: item.loop_class,
                        status: MaintenanceItemStatus::RejectedBudgetExceeded,
                        attempts_used: attempt,
                        lineage: lineage.clone(),
                        auto_merged: false,
                        detail: reason,
                        handoff_envelope_id: hid,
                    });
                    break;
                }

                // Post-attempt blast radius & allowlist enforcement on actually touched paths!
                if let Err(reason) = validate_target_paths(
                    &res.touched_paths,
                    &canonical_allowlist,
                    contract.max_blast_radius_files,
                ) {
                    let h = make_handoff(
                        item,
                        &lineage,
                        "blocked",
                        &reason,
                        rejected_hypotheses.clone(),
                    );
                    let hid = h.as_ref().map(|e| e.envelope_id.clone());
                    if let Some(env) = h {
                        handoff_envelopes.push(env);
                        escalations_emitted += 1;
                    }
                    final_outcome = Some(MaintenanceItemOutcome {
                        item_id: item.item_id.clone(),
                        loop_class: item.loop_class,
                        status: MaintenanceItemStatus::RejectedScopeBlastRadius,
                        attempts_used: attempt,
                        lineage: lineage.clone(),
                        auto_merged: false,
                        detail: reason,
                        handoff_envelope_id: hid,
                    });
                    break;
                }

                // Pre-merge `inquisition.simulate` check (non-authoritative counterfactual gate).
                if let Some(ref sim) = res.simulation {
                    if let Err(sim_err) = sim.validate() {
                        let h = make_handoff(
                            item,
                            &lineage,
                            "blocked",
                            &sim_err,
                            rejected_hypotheses.clone(),
                        );
                        let hid = h.as_ref().map(|e| e.envelope_id.clone());
                        if let Some(env) = h {
                            handoff_envelopes.push(env);
                            escalations_emitted += 1;
                        }
                        final_outcome = Some(MaintenanceItemOutcome {
                            item_id: item.item_id.clone(),
                            loop_class: item.loop_class,
                            status: MaintenanceItemStatus::RejectedSimulationRegression,
                            attempts_used: attempt,
                            lineage: lineage.clone(),
                            auto_merged: false,
                            detail: sim_err,
                            handoff_envelope_id: hid,
                        });
                        break;
                    }
                    if let Some(reg) = sim.has_blocking_regression(contract.max_blast_radius_files)
                    {
                        let h = make_handoff(
                            item,
                            &lineage,
                            "blocked",
                            &reg,
                            rejected_hypotheses.clone(),
                        );
                        let hid = h.as_ref().map(|e| e.envelope_id.clone());
                        if let Some(env) = h {
                            handoff_envelopes.push(env);
                            escalations_emitted += 1;
                        }
                        final_outcome = Some(MaintenanceItemOutcome {
                            item_id: item.item_id.clone(),
                            loop_class: item.loop_class,
                            status: MaintenanceItemStatus::RejectedSimulationRegression,
                            attempts_used: attempt,
                            lineage: lineage.clone(),
                            auto_merged: false,
                            detail: reg,
                            handoff_envelope_id: hid,
                        });
                        break;
                    }
                }

                // Zero-fabrication proof binding: requires `decapod validate` passed AND
                // non-empty commit-anchored validation receipt digest AND all required lanes.
                let all_lanes_ok = contract.required_proof_lanes.iter().all(|req_lane| {
                    res.satisfied_proof_lanes
                        .iter()
                        .any(|got| got.eq_ignore_ascii_case(req_lane))
                });
                let receipt_present = res
                    .validation_receipt_digest
                    .as_deref()
                    .is_some_and(|d| !d.trim().is_empty());

                if res.decapod_validate_passed && receipt_present && all_lanes_ok {
                    consecutive_failures = 0;
                    circuit_breaker = CircuitBreakerState::Closed {
                        consecutive_failures: 0,
                    };
                    proposals_verified += 1;
                    final_outcome = Some(MaintenanceItemOutcome {
                        item_id: item.item_id.clone(),
                        loop_class: item.loop_class,
                        status: MaintenanceItemStatus::PromotionProposed,
                        attempts_used: attempt,
                        lineage: lineage.clone(),
                        auto_merged: false,
                        detail: format!(
                            "Verified candidate {} via authoritative decapod validate receipt {}; ready for PR review",
                            res.candidate_sha,
                            res.validation_receipt_digest.as_deref().unwrap_or("")
                        ),
                        handoff_envelope_id: None,
                    });
                    break;
                }

                let fail_note = res.failure_reason.unwrap_or_else(|| {
                    if !res.decapod_validate_passed {
                        "decapod validate did not pass".to_string()
                    } else if !receipt_present {
                        "missing commit-anchored decapod validate receipt digest".to_string()
                    } else {
                        "missing one or more required_proof_lanes".to_string()
                    }
                });
                rejected_hypotheses.push(RejectedHypothesisRecord {
                    hypothesis_id: format!("maint_{}_attempt_{attempt}", item.item_id),
                    summary: format!("attempt {attempt} on candidate {}", res.candidate_sha),
                    failure_reason: redact_secrets(&fail_note),
                    evidence_refs: res
                        .validation_receipt_digest
                        .iter()
                        .map(|d| format!("validation:{d}"))
                        .collect(),
                    recorded_at: Utc::now(),
                });

                if attempt == contract.max_retry_attempts {
                    let reason = format!(
                        "MAINTENANCE_VALIDATION_PROOF_REQUIRED: exhausted {attempt}/{} attempts without authoritative decapod validate proof ({fail_note})",
                        contract.max_retry_attempts
                    );
                    let h = make_handoff(
                        item,
                        &lineage,
                        "failed",
                        &reason,
                        rejected_hypotheses.clone(),
                    );
                    let hid = h.as_ref().map(|e| e.envelope_id.clone());
                    if let Some(env) = h {
                        handoff_envelopes.push(env);
                        escalations_emitted += 1;
                    }
                    final_outcome = Some(MaintenanceItemOutcome {
                        item_id: item.item_id.clone(),
                        loop_class: item.loop_class,
                        status: MaintenanceItemStatus::ValidationProofRequired,
                        attempts_used: attempt,
                        lineage: lineage.clone(),
                        auto_merged: false,
                        detail: reason,
                        handoff_envelope_id: hid,
                    });
                }
            }

            let out = final_outcome.expect("at least one attempt evaluated");
            if out.status != MaintenanceItemStatus::PromotionProposed {
                consecutive_failures = consecutive_failures.saturating_add(1);
                if consecutive_failures >= contract.consecutive_failure_breaker_threshold {
                    circuit_breaker = CircuitBreakerState::Tripped {
                        code: "MAINTENANCE_CIRCUIT_BREAKER_TRIPPED".to_string(),
                        reason: format!(
                            "circuit breaker tripped after {consecutive_failures} consecutive failed/unverified maintenance items (threshold={})",
                            contract.consecutive_failure_breaker_threshold
                        ),
                        consecutive_failures,
                        tripped_at: Utc::now(),
                    };
                } else {
                    circuit_breaker = CircuitBreakerState::Closed {
                        consecutive_failures,
                    };
                }
            }
            outcomes.push(out);
        }

        let meter_receipt = meter.finalize_receipt(Some(&contract.budget_cap));
        let mut receipt = MaintenanceFleetRunReceipt {
            schema_version: MAINTENANCE_RUNNER_SCHEMA_VERSION.to_string(),
            run_id,
            program_id: contract.program_id.clone(),
            contract_digest,
            loop_class: contract.loop_class,
            repo_id: contract.repo_id.clone(),
            accepted_base_sha: contract.accepted_base_sha.clone(),
            observed_live_base_sha: observed_live_base_sha.to_string(),
            items_submitted: u64::try_from(items.len()).unwrap_or(u64::MAX),
            items_evaluated,
            proposals_verified,
            escalations_emitted,
            concurrency_deferred,
            circuit_breaker,
            outcomes,
            handoff_envelopes,
            resource_meter: meter_receipt,
            receipt_digest: String::new(),
            completed_at: Utc::now(),
        };
        receipt.receipt_digest = receipt.compute_digest();
        Ok(receipt)
    }
}

fn canonicalize_relative_scope_paths(paths: &[String]) -> Result<Vec<String>, (String, String)> {
    let mut set = BTreeSet::new();
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            return Err((
                "INADMISSIBLE_PATH_SCOPE".to_string(),
                "path scope contains an empty or control-character entry".to_string(),
            ));
        }
        let p = Path::new(trimmed);
        if p.is_absolute() {
            return Err((
                "INADMISSIBLE_PATH_SCOPE".to_string(),
                format!("absolute path `{trimmed}` is forbidden in maintenance scope"),
            ));
        }
        let mut parts: Vec<String> = Vec::new();
        for comp in p.components() {
            match comp {
                Component::CurDir => {}
                Component::Normal(seg) => {
                    parts.push(seg.to_string_lossy().to_string());
                }
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err((
                        "INADMISSIBLE_PATH_SCOPE".to_string(),
                        format!("path traversal `{trimmed}` is forbidden in maintenance scope"),
                    ));
                }
            }
        }
        if parts.is_empty() {
            return Err((
                "INADMISSIBLE_PATH_SCOPE".to_string(),
                format!("path `{trimmed}` resolves to empty relative scope"),
            ));
        }
        if matches!(parts[0].as_str(), ".git" | ".decapod") {
            return Err((
                "INADMISSIBLE_PATH_SCOPE".to_string(),
                format!("protected path `{trimmed}` is forbidden in maintenance scope"),
            ));
        }
        set.insert(parts.join("/"));
    }
    Ok(set.into_iter().collect())
}

fn validate_target_paths(
    paths: &[String],
    canonical_allowlist: &[String],
    max_blast_radius_files: u32,
) -> Result<(), String> {
    if paths.is_empty() {
        return Err("MAINTENANCE_SCOPE_EMPTY: target_paths must not be empty".to_string());
    }
    let normalized = canonicalize_relative_scope_paths(paths)
        .map_err(|(code, reason)| format!("{code}: {reason}"))?;
    if normalized.len() > usize::try_from(max_blast_radius_files).unwrap_or(usize::MAX) {
        return Err(format!(
            "MAINTENANCE_BLAST_RADIUS_EXCEEDED: {} files exceeds max_blast_radius_files={max_blast_radius_files}",
            normalized.len()
        ));
    }
    for path in &normalized {
        if !path_within_scope(path, canonical_allowlist) {
            return Err(format!(
                "MAINTENANCE_PATH_ALLOWLIST_DENIED: `{path}` is outside declared path_allowlist"
            ));
        }
    }
    Ok(())
}
