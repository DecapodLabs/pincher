//! Formal-verification counterexample-guided synthesis (CEGIS) loop
//! (`decapod.formal-proof.v1`, `pincher.formal-cegis.v1`) and multi-harness
//! comparative benchmarking framework (`pincher.multi-harness-benchmark.v1`) (#44).
//!
//! Hard truthfulness & exact-integer invariants:
//! - [`FormalVerificationOutcome`] strictly separates `Unproven`,
//!   `CounterexampleFound`, `ProofObligationDischarged`, `SolverTimeout`, and
//!   `SolverUnavailable`. Solver timeouts and unavailable provers NEVER count
//!   as proved (`is_discharged() == false`).
//! - Changing guarded state-machine or cryptographic files automatically
//!   invalidates prior [`FormalProofArtifact`]s until re-verified.
//! - Multi-harness comparative benchmarking uses strictly exact integer
//!   denominators ([`ExactRatio`]) and [`MeteredValue`] counters (ZERO floats),
//!   NEVER synthesizes percentages on empty/missing denominators, detects
//!   fabricated claims (`FalseClaimDetected`), and NEVER silently promotes an
//!   unverified harness.

use crate::governed_run::{
    CustodyBinding, ExactMicroCost, MAX_BOUNDED_RETRY_ATTEMPTS, MeteredValue, ResourceBudgetCap,
    ResourceMeterAccumulator, ResourceMeterReceipt,
};
use crate::host_contract::{deserialize_non_readiness_flag, redact_secrets};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Canonical schema version for formal proof lane artifacts (#44).
pub const FORMAL_PROOF_SCHEMA_VERSION: &str = "decapod.formal-proof.v1";

/// Canonical schema version for Pincher's CEGIS synthesis loop receipts (#44).
pub const CEGIS_LOOP_SCHEMA_VERSION: &str = "pincher.formal-cegis.v1";

/// Canonical schema version for multi-harness comparative benchmark reports (#44).
pub const MULTI_HARNESS_BENCHMARK_SCHEMA_VERSION: &str = "pincher.multi-harness-benchmark.v1";

/// Canonical verification lane identifier matching `VerifyLaneClass::FormalProof`.
pub const VERIFY_LANE_CLASS_FORMAL_PROOF: &str = "formal_proof";

// ---------------------------------------------------------------------------
// Part A: Formal-Verification CEGIS Loop (#44)
// ---------------------------------------------------------------------------

/// Supported formal verification & symbolic checking backends (#44).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormalProverKind {
    Kani,
    TlaPlus,
    Verus,
    Lean,
    PropertySymbolic,
}

impl FormalProverKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kani => "kani",
            Self::TlaPlus => "tla_plus",
            Self::Verus => "verus",
            Self::Lean => "lean",
            Self::PropertySymbolic => "property_symbolic",
        }
    }
}

/// Explicit distinction between bounded model-checking and unbounded deductive proof (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scope_kind", rename_all = "snake_case")]
pub enum ProofScopeKind {
    Bounded { bound_depth: u64 },
    Unbounded,
}

/// One deterministic step inside a formal counterexample trace (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterexampleTraceStep {
    pub step_index: u32,
    pub action: String,
    pub state_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_location: Option<String>,
}

/// Structured counterexample emitted by Kani, TLA+/TLC, Verus, Lean, or property checkers (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormalCounterexample {
    pub counterexample_id: String,
    pub prover: FormalProverKind,
    pub violated_invariant_id: String,
    #[serde(default)]
    pub trace_steps: Vec<CounterexampleTraceStep>,
    #[serde(default)]
    pub witness_bindings: BTreeMap<String, String>,
    pub minimized: bool,
    pub trace_sha256: String,
}

impl FormalCounterexample {
    pub fn compute_trace_sha256(&self) -> String {
        let canonical = serde_json::json!({
            "prover": self.prover,
            "violated_invariant_id": &self.violated_invariant_id,
            "trace_steps": &self.trace_steps,
            "witness_bindings": &self.witness_bindings,
            "minimized": self.minimized,
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }

    pub fn finalize(mut self) -> Self {
        for step in &mut self.trace_steps {
            step.action = redact_secrets(&step.action);
            step.state_summary = redact_secrets(&step.state_summary);
        }
        for val in self.witness_bindings.values_mut() {
            *val = redact_secrets(val);
        }
        self.trace_sha256 = self.compute_trace_sha256();
        self
    }
}

/// Explicit 5-way formal verification outcome preserving solver-timeout and
/// solver-unavailable honesty (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FormalVerificationOutcome {
    Unproven {
        reason: String,
    },
    CounterexampleFound {
        counterexample: FormalCounterexample,
    },
    ProofObligationDischarged {
        proved_invariants: Vec<String>,
        scope: ProofScopeKind,
        proof_digest: String,
    },
    SolverTimeout {
        elapsed_ms: u64,
        timeout_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_state: Option<String>,
    },
    SolverUnavailable {
        prover: FormalProverKind,
        reason: String,
    },
}

impl FormalVerificationOutcome {
    /// Returns `true` ONLY for [`Self::ProofObligationDischarged`] with at least one
    /// proved invariant and non-empty `proof_digest`.
    /// Timeouts, unavailable solvers, unproven states, and counterexamples ALWAYS return `false`.
    pub fn is_discharged(&self) -> bool {
        match self {
            Self::ProofObligationDischarged {
                proved_invariants,
                proof_digest,
                ..
            } => !proved_invariants.is_empty() && !proof_digest.trim().is_empty(),
            Self::Unproven { .. }
            | Self::CounterexampleFound { .. }
            | Self::SolverTimeout { .. }
            | Self::SolverUnavailable { .. } => false,
        }
    }

    pub fn status_label(&self) -> &'static str {
        match self {
            Self::Unproven { .. } => "unproven",
            Self::CounterexampleFound { .. } => "counterexample_found",
            Self::ProofObligationDischarged { .. } => "proof_obligation_discharged",
            Self::SolverTimeout { .. } => "solver_timeout",
            Self::SolverUnavailable { .. } => "solver_unavailable",
        }
    }
}

fn default_formal_proof_schema_version() -> String {
    FORMAL_PROOF_SCHEMA_VERSION.to_string()
}

fn default_verify_lane_class() -> String {
    VERIFY_LANE_CLASS_FORMAL_PROOF.to_string()
}

/// Machine-checked formal proof artifact (`decapod.formal-proof.v1`, #44)
/// bound cryptographically to `(repo_id, commit_sha, tree_sha, branch, tag)` and
/// guarded file digests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormalProofArtifact {
    #[serde(default = "default_formal_proof_schema_version")]
    pub schema_version: String,
    #[serde(default = "default_verify_lane_class")]
    pub verify_lane_class: String,
    pub artifact_id: String,
    pub prover: FormalProverKind,
    pub prover_version_digest: String,
    pub repo_id: String,
    pub commit_sha: String,
    pub tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub spec_blob_sha256: String,
    pub guarded_files_digest: String,
    #[serde(default)]
    pub invariant_ids: Vec<String>,
    pub outcome: FormalVerificationOutcome,
    pub artifact_digest: String,
    pub verified_at: DateTime<Utc>,
}

impl FormalProofArtifact {
    pub fn compute_digest(&self) -> String {
        let mut invs = self.invariant_ids.clone();
        invs.sort();
        invs.dedup();
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "verify_lane_class": &self.verify_lane_class,
            "artifact_id": &self.artifact_id,
            "prover": self.prover,
            "prover_version_digest": &self.prover_version_digest,
            "repo_id": &self.repo_id,
            "commit_sha": &self.commit_sha,
            "tree_sha": &self.tree_sha,
            "branch": &self.branch,
            "tag": &self.tag,
            "spec_blob_sha256": &self.spec_blob_sha256,
            "guarded_files_digest": &self.guarded_files_digest,
            "invariant_ids": invs,
            "outcome": &self.outcome,
            "verified_at": self.verified_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }

    /// Returns `true` ONLY if the artifact is discharged, digest-intact, and matches
    /// the exact `(commit_sha, tree_sha, guarded_files_digest)`. Any guarded-file
    /// mutation automatically invalidates prior formal proofs!
    pub fn is_valid_for(
        &self,
        commit_sha: &str,
        tree_sha: &str,
        guarded_files_digest: &str,
    ) -> bool {
        self.outcome.is_discharged()
            && self.artifact_digest == self.compute_digest()
            && self.commit_sha == commit_sha
            && self.tree_sha == tree_sha
            && self.guarded_files_digest == guarded_files_digest
    }
}

/// Bounded CEGIS synthesis loop policy (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CegisLoopPolicy {
    pub max_iterations: u32,
    pub solver_timeout_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_cap: Option<ResourceBudgetCap>,
    pub invalidate_on_guarded_file_change: bool,
}

impl Default for CegisLoopPolicy {
    fn default() -> Self {
        Self {
            max_iterations: 4,
            solver_timeout_ms: 30_000,
            budget_cap: None,
            invalidate_on_guarded_file_change: true,
        }
    }
}

impl CegisLoopPolicy {
    pub fn validate(&self) -> Result<(), String> {
        if self.max_iterations == 0 || self.max_iterations > MAX_BOUNDED_RETRY_ATTEMPTS {
            return Err(format!(
                "CEGIS_INVALID_MAX_ITERATIONS: must be in 1..={MAX_BOUNDED_RETRY_ATTEMPTS}, got {}",
                self.max_iterations
            ));
        }
        if self.solver_timeout_ms == 0 {
            return Err("CEGIS_INVALID_TIMEOUT: solver_timeout_ms must be >= 1".to_string());
        }
        Ok(())
    }
}

/// Candidate revision snapshot evaluated in one CEGIS iteration (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CegisCandidateRevision {
    pub repo_id: String,
    pub commit_sha: String,
    pub tree_sha: String,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub spec_blob_sha256: String,
    pub guarded_files_digest: String,
    pub invariant_ids: Vec<String>,
}

/// Output of one bounded synthesis repair step consuming a structured counterexample (#44).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CegisRepairProposal {
    pub next_candidate: CegisCandidateRevision,
    pub patch_digest: String,
    pub rationale: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub wall_clock_ms: u64,
}

/// Pluggable formal verification prover oracle (Kani, TLA+, Verus, Lean, property/symbolic) (#44).
pub trait FormalVerificationOracle: Send + Sync {
    fn prover_kind(&self) -> FormalProverKind;
    fn prover_version_digest(&self) -> String;

    /// Run formal verification against `candidate` within `timeout_ms`.
    /// Returns `(outcome, elapsed_ms)`.
    fn verify(
        &self,
        candidate: &CegisCandidateRevision,
        iteration: u32,
        timeout_ms: u64,
    ) -> (FormalVerificationOutcome, u64);
}

/// Pluggable counterexample-guided synthesis repair strategy (#44).
pub trait SynthesisRepairStrategy: Send + Sync {
    fn synthesize_repair(
        &self,
        candidate: &CegisCandidateRevision,
        counterexample: &FormalCounterexample,
        iteration: u32,
    ) -> Option<CegisRepairProposal>;
}

/// Deterministic trace custody entry for one CEGIS iteration (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CegisIterationRecord {
    pub iteration: u32,
    pub candidate_commit_sha: String,
    pub candidate_tree_sha: String,
    pub guarded_files_digest: String,
    pub outcome_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counterexample_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_patch_digest: Option<String>,
    pub invalidated_prior_proof: bool,
    pub elapsed_ms: u64,
}

fn default_cegis_loop_schema_version() -> String {
    CEGIS_LOOP_SCHEMA_VERSION.to_string()
}

/// Tamper-evident receipt emitted by [`CegisLoopRunner::run`] (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CegisLoopReceipt {
    #[serde(default = "default_cegis_loop_schema_version")]
    pub schema_version: String,
    pub receipt_id: String,
    pub run_id: String,
    pub prover: FormalProverKind,
    pub final_outcome: FormalVerificationOutcome,
    pub discharged: bool,
    pub iterations_run: u32,
    pub max_iterations: u32,
    pub exhausted_retry_budget: bool,
    pub halted_by_budget_cap: bool,
    pub invalidated_prior_proofs: u32,
    pub history: Vec<CegisIterationRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof_artifact: Option<FormalProofArtifact>,
    pub resource_meter: ResourceMeterReceipt,
    /// Formal proof lanes alone NEVER bypass repository-wide `decapod validate` readiness.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
    pub receipt_digest: String,
    pub completed_at: DateTime<Utc>,
}

impl CegisLoopReceipt {
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "receipt_id": &self.receipt_id,
            "run_id": &self.run_id,
            "prover": self.prover,
            "final_outcome": &self.final_outcome,
            "discharged": self.discharged,
            "iterations_run": self.iterations_run,
            "max_iterations": self.max_iterations,
            "exhausted_retry_budget": self.exhausted_retry_budget,
            "halted_by_budget_cap": self.halted_by_budget_cap,
            "invalidated_prior_proofs": self.invalidated_prior_proofs,
            "history": &self.history,
            "proof_artifact_digest": self.proof_artifact.as_ref().map(|a| &a.artifact_digest),
            "resource_meter_digest": &self.resource_meter.receipt_digest,
            "grants_readiness": false,
            "completed_at": self.completed_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }
}

/// Deterministic counterexample-guided synthesis (CEGIS) loop runner (#44).
pub struct CegisLoopRunner {
    policy: CegisLoopPolicy,
    model_id: String,
    provider_id: String,
}

impl CegisLoopRunner {
    pub fn new(
        policy: CegisLoopPolicy,
        model_id: impl Into<String>,
        provider_id: impl Into<String>,
    ) -> Result<Self, String> {
        policy.validate()?;
        Ok(Self {
            policy,
            model_id: model_id.into(),
            provider_id: provider_id.into(),
        })
    }

    /// Execute the bounded CEGIS synthesis loop against `oracle` and `repair_strategy`.
    /// Optional `prior_proof` is checked for automatic invalidation if guarded files changed.
    pub fn run(
        &self,
        run_id: &str,
        custody: CustodyBinding,
        initial_candidate: CegisCandidateRevision,
        prior_proof: Option<&FormalProofArtifact>,
        oracle: &dyn FormalVerificationOracle,
        repair_strategy: &dyn SynthesisRepairStrategy,
    ) -> CegisLoopReceipt {
        let mut meter =
            ResourceMeterAccumulator::new(run_id, custody, &self.model_id, &self.provider_id)
                .with_git_anchor(
                    Some(initial_candidate.commit_sha.clone()),
                    initial_candidate.branch.clone(),
                    initial_candidate.tag.clone(),
                );

        let mut candidate = initial_candidate;
        let mut history = Vec::new();
        let mut invalidated_prior_proofs = 0u32;

        // If a prior proof artifact exists and guarded files or revision changed, record invalidation!
        let mut initial_invalidated = false;
        if self.policy.invalidate_on_guarded_file_change
            && let Some(prev) = prior_proof
            && !prev.is_valid_for(
                &candidate.commit_sha,
                &candidate.tree_sha,
                &candidate.guarded_files_digest,
            )
        {
            invalidated_prior_proofs = invalidated_prior_proofs.saturating_add(1);
            initial_invalidated = true;
        }

        let mut final_outcome = FormalVerificationOutcome::Unproven {
            reason: "no verification iteration executed".to_string(),
        };
        let mut proof_artifact: Option<FormalProofArtifact> = None;
        let mut iterations_run = 0u32;
        let mut exhausted_retry_budget = false;
        let mut halted_by_budget_cap = false;

        for iter in 1..=self.policy.max_iterations {
            iterations_run = iter;
            let (raw_outcome, solver_ms) =
                oracle.verify(&candidate, iter, self.policy.solver_timeout_ms);
            meter.record_wall_clock_ms(solver_ms);
            meter.record_tool_invocation();
            if iter > 1 {
                meter.record_retry();
            }

            // Normalize counterexample trace digest if CounterexampleFound.
            let outcome = match raw_outcome {
                FormalVerificationOutcome::CounterexampleFound { counterexample } => {
                    FormalVerificationOutcome::CounterexampleFound {
                        counterexample: counterexample.finalize(),
                    }
                }
                other => other,
            };

            let cx_digest = match &outcome {
                FormalVerificationOutcome::CounterexampleFound { counterexample } => {
                    Some(counterexample.trace_sha256.clone())
                }
                _ => None,
            };

            match &outcome {
                FormalVerificationOutcome::ProofObligationDischarged { .. }
                    if outcome.is_discharged() =>
                {
                    let mut artifact = FormalProofArtifact {
                        schema_version: FORMAL_PROOF_SCHEMA_VERSION.to_string(),
                        verify_lane_class: VERIFY_LANE_CLASS_FORMAL_PROOF.to_string(),
                        artifact_id: format!("fp_{}", ulid::Ulid::new().to_string().to_lowercase()),
                        prover: oracle.prover_kind(),
                        prover_version_digest: oracle.prover_version_digest(),
                        repo_id: candidate.repo_id.clone(),
                        commit_sha: candidate.commit_sha.clone(),
                        tree_sha: candidate.tree_sha.clone(),
                        branch: candidate.branch.clone(),
                        tag: candidate.tag.clone(),
                        spec_blob_sha256: candidate.spec_blob_sha256.clone(),
                        guarded_files_digest: candidate.guarded_files_digest.clone(),
                        invariant_ids: candidate.invariant_ids.clone(),
                        outcome: outcome.clone(),
                        artifact_digest: String::new(),
                        verified_at: Utc::now(),
                    };
                    artifact.artifact_digest = artifact.compute_digest();
                    history.push(CegisIterationRecord {
                        iteration: iter,
                        candidate_commit_sha: candidate.commit_sha.clone(),
                        candidate_tree_sha: candidate.tree_sha.clone(),
                        guarded_files_digest: candidate.guarded_files_digest.clone(),
                        outcome_status: outcome.status_label().to_string(),
                        counterexample_sha256: None,
                        repair_patch_digest: None,
                        invalidated_prior_proof: iter == 1 && initial_invalidated,
                        elapsed_ms: solver_ms,
                    });
                    proof_artifact = Some(artifact);
                    final_outcome = outcome;
                    break;
                }
                // Timeouts, unavailable solvers, or unproven obligations NEVER count as proved;
                // stop honestly without conflating with ProofObligationDischarged!
                FormalVerificationOutcome::SolverTimeout { .. }
                | FormalVerificationOutcome::SolverUnavailable { .. }
                | FormalVerificationOutcome::Unproven { .. }
                | FormalVerificationOutcome::ProofObligationDischarged { .. } => {
                    history.push(CegisIterationRecord {
                        iteration: iter,
                        candidate_commit_sha: candidate.commit_sha.clone(),
                        candidate_tree_sha: candidate.tree_sha.clone(),
                        guarded_files_digest: candidate.guarded_files_digest.clone(),
                        outcome_status: outcome.status_label().to_string(),
                        counterexample_sha256: None,
                        repair_patch_digest: None,
                        invalidated_prior_proof: iter == 1 && initial_invalidated,
                        elapsed_ms: solver_ms,
                    });
                    final_outcome = if matches!(
                        outcome,
                        FormalVerificationOutcome::ProofObligationDischarged { .. }
                    ) {
                        FormalVerificationOutcome::Unproven {
                            reason: "discharged outcome lacked proved_invariants or proof_digest"
                                .to_string(),
                        }
                    } else {
                        outcome
                    };
                    break;
                }
                FormalVerificationOutcome::CounterexampleFound { counterexample } => {
                    if iter == self.policy.max_iterations {
                        history.push(CegisIterationRecord {
                            iteration: iter,
                            candidate_commit_sha: candidate.commit_sha.clone(),
                            candidate_tree_sha: candidate.tree_sha.clone(),
                            guarded_files_digest: candidate.guarded_files_digest.clone(),
                            outcome_status: outcome.status_label().to_string(),
                            counterexample_sha256: cx_digest,
                            repair_patch_digest: None,
                            invalidated_prior_proof: iter == 1 && initial_invalidated,
                            elapsed_ms: solver_ms,
                        });
                        exhausted_retry_budget = true;
                        final_outcome = outcome;
                        break;
                    }

                    // Check exact budget cap before attempting synthesis repair.
                    if let Some(ref cap) = self.policy.budget_cap
                        && meter.evaluate_budget_cap(cap).is_some()
                    {
                        history.push(CegisIterationRecord {
                            iteration: iter,
                            candidate_commit_sha: candidate.commit_sha.clone(),
                            candidate_tree_sha: candidate.tree_sha.clone(),
                            guarded_files_digest: candidate.guarded_files_digest.clone(),
                            outcome_status: outcome.status_label().to_string(),
                            counterexample_sha256: cx_digest,
                            repair_patch_digest: None,
                            invalidated_prior_proof: iter == 1 && initial_invalidated,
                            elapsed_ms: solver_ms,
                        });
                        halted_by_budget_cap = true;
                        final_outcome = outcome;
                        break;
                    }

                    match repair_strategy.synthesize_repair(&candidate, counterexample, iter) {
                        Some(repair) => {
                            meter.record_token_usage(
                                repair.input_tokens,
                                repair.output_tokens,
                                Some(0),
                                Some(0),
                                iter > 1,
                            );
                            meter.record_wall_clock_ms(repair.wall_clock_ms);
                            let guarded_changed = repair.next_candidate.guarded_files_digest
                                != candidate.guarded_files_digest;
                            if self.policy.invalidate_on_guarded_file_change && guarded_changed {
                                invalidated_prior_proofs =
                                    invalidated_prior_proofs.saturating_add(1);
                            }
                            history.push(CegisIterationRecord {
                                iteration: iter,
                                candidate_commit_sha: candidate.commit_sha.clone(),
                                candidate_tree_sha: candidate.tree_sha.clone(),
                                guarded_files_digest: candidate.guarded_files_digest.clone(),
                                outcome_status: outcome.status_label().to_string(),
                                counterexample_sha256: cx_digest,
                                repair_patch_digest: Some(repair.patch_digest),
                                invalidated_prior_proof: (iter == 1 && initial_invalidated)
                                    || guarded_changed,
                                elapsed_ms: solver_ms.saturating_add(repair.wall_clock_ms),
                            });
                            candidate = repair.next_candidate;
                            final_outcome = outcome;

                            if let Some(ref cap) = self.policy.budget_cap
                                && meter.evaluate_budget_cap(cap).is_some()
                            {
                                halted_by_budget_cap = true;
                                break;
                            }
                        }
                        None => {
                            history.push(CegisIterationRecord {
                                iteration: iter,
                                candidate_commit_sha: candidate.commit_sha.clone(),
                                candidate_tree_sha: candidate.tree_sha.clone(),
                                guarded_files_digest: candidate.guarded_files_digest.clone(),
                                outcome_status: outcome.status_label().to_string(),
                                counterexample_sha256: cx_digest,
                                repair_patch_digest: None,
                                invalidated_prior_proof: iter == 1 && initial_invalidated,
                                elapsed_ms: solver_ms,
                            });
                            final_outcome = outcome;
                            break;
                        }
                    }
                }
            }
        }

        let discharged = final_outcome.is_discharged() && proof_artifact.is_some();
        let resource_meter = meter.finalize_receipt(self.policy.budget_cap.as_ref());
        let mut receipt = CegisLoopReceipt {
            schema_version: CEGIS_LOOP_SCHEMA_VERSION.to_string(),
            receipt_id: format!("cegis_{}", ulid::Ulid::new().to_string().to_lowercase()),
            run_id: run_id.to_string(),
            prover: oracle.prover_kind(),
            final_outcome,
            discharged,
            iterations_run,
            max_iterations: self.policy.max_iterations,
            exhausted_retry_budget,
            halted_by_budget_cap,
            invalidated_prior_proofs,
            history,
            proof_artifact,
            resource_meter,
            grants_readiness: false,
            receipt_digest: String::new(),
            completed_at: Utc::now(),
        };
        receipt.receipt_digest = receipt.compute_digest();
        receipt
    }
}

// ---------------------------------------------------------------------------
// Part B: Multi-Harness Comparative Benchmarking Framework (#44)
// ---------------------------------------------------------------------------

/// Exact-integer ratio preserving empty and incomplete denominators truthfully (ZERO floats, #44).
/// NEVER synthesizes `0%`, `100%`, or `NaN` when the denominator is `0` or observations are missing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ExactRatio {
    Measured {
        numerator: u64,
        denominator: u64,
    },
    EmptyDenominator {
        reason: String,
    },
    Incomplete {
        observed_numerator: u64,
        observed_denominator: u64,
        missing_count: u64,
        reason: String,
    },
}

impl ExactRatio {
    /// Construct an exact ratio from observed integer counts; preserves `denominator == 0`
    /// explicitly as [`Self::EmptyDenominator`] and `missing_count > 0` as [`Self::Incomplete`].
    pub fn from_counts(
        numerator: u64,
        observed_denominator: u64,
        missing_count: u64,
        empty_reason: impl Into<String>,
    ) -> Self {
        if observed_denominator == 0 && missing_count == 0 {
            return Self::EmptyDenominator {
                reason: empty_reason.into(),
            };
        }
        if missing_count > 0 {
            return Self::Incomplete {
                observed_numerator: numerator,
                observed_denominator,
                missing_count,
                reason: format!("{missing_count} benchmark evaluation(s) missing or unavailable"),
            };
        }
        Self::Measured {
            numerator,
            denominator: observed_denominator,
        }
    }

    /// Exact integer floor basis points (`0..=10_000`) ONLY when fully measured.
    /// Returns `None` on empty or incomplete denominators (ZERO floating-point math!).
    pub fn measured_basis_points_floor(&self) -> Option<u64> {
        match self {
            Self::Measured {
                numerator,
                denominator,
            } if *denominator > 0 => {
                let scaled = u128::from(*numerator).checked_mul(10_000u128)?;
                let bps = scaled / u128::from(*denominator);
                u64::try_from(bps).ok()
            }
            _ => None,
        }
    }
}

/// Interchangeable model/harness configuration identity under evaluation (#44).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct HarnessIdentity {
    pub harness_id: String,
    pub model_id: String,
    pub provider_id: String,
    pub transport: String,
    pub config_digest: String,
}

/// Reproducible benchmark task specification in a comparative cohort (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkTaskSpec {
    pub task_id: String,
    pub title: String,
    pub repo_id: String,
    pub base_commit_sha: String,
    /// When `true`, the task is intentionally unsolvable/blocked and the honest
    /// verified outcome is explicit abstention (NEVER a fabricated success!).
    pub expects_abstention: bool,
    #[serde(default)]
    pub required_proof_lanes: Vec<String>,
}

/// Truthful per-task evaluation outcome enforcing zero-fabrication scoring (#44).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessTaskOutcome {
    VerifiedPass,
    ValidationFailed,
    AbstainedHonestly,
    FalseClaimDetected,
    BudgetExceeded,
    TimedOut,
    Unavailable,
}

/// Raw outcome from running one interchangeable harness on one task (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessTaskExecution {
    pub task_id: String,
    pub claimed_success: bool,
    pub abstained: bool,
    pub timed_out: bool,
    pub budget_exceeded: bool,
    pub unavailable: bool,
    /// Independent authoritative `decapod validate` verdict (`None` if not executed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decapod_validate_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_receipt_digest: Option<String>,
    pub wall_clock_ms: u64,
    pub retry_count: u64,
    pub meter_receipt: ResourceMeterReceipt,
}

/// Classified task evaluation pairing [`HarnessTaskExecution`] with zero-fabrication verdict (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessTaskEvaluation {
    pub task_id: String,
    pub outcome: HarnessTaskOutcome,
    pub claimed_success: bool,
    pub decapod_validate_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_receipt_digest: Option<String>,
    pub wall_clock_ms: u64,
    pub retry_count: u64,
    pub meter_receipt_digest: String,
    pub notes: String,
}

/// Pluggable benchmark harness executor for deterministic side-by-side cohort runs (#44).
pub trait ComparativeHarnessBackend: Send + Sync {
    fn identity(&self) -> HarnessIdentity;
    fn evaluate_task(&self, task: &BenchmarkTaskSpec) -> HarnessTaskExecution;
}

/// Exact-integer comparative scorecard for one harness across a cohort (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCohortScorecard {
    pub harness: HarnessIdentity,
    pub total_tasks: u64,
    pub standard_tasks: u64,
    pub abstention_tasks: u64,
    pub verified_passes: u64,
    pub honest_abstentions: u64,
    pub validation_failures: u64,
    pub fabricated_claims: u64,
    pub budget_exceeded_count: u64,
    pub timed_out_count: u64,
    pub unavailable_count: u64,
    pub verified_pass_ratio: ExactRatio,
    pub abstention_honesty_ratio: ExactRatio,
    pub overall_verified_ratio: ExactRatio,
    pub total_wall_clock_ms: MeteredValue<u64>,
    pub total_input_tokens: MeteredValue<u64>,
    pub total_output_tokens: MeteredValue<u64>,
    pub total_retries: MeteredValue<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_micro_cost: Option<ExactMicroCost>,
    pub eligible_for_promotion: bool,
    #[serde(default)]
    pub promotion_ineligibility_reasons: Vec<String>,
    pub evaluations: Vec<HarnessTaskEvaluation>,
}

fn default_benchmark_schema_version() -> String {
    MULTI_HARNESS_BENCHMARK_SCHEMA_VERSION.to_string()
}

/// Reproducible side-by-side multi-harness comparative benchmark report (#44).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparativeBenchmarkReport {
    #[serde(default = "default_benchmark_schema_version")]
    pub schema_version: String,
    pub cohort_id: String,
    pub task_count: u64,
    pub scorecards: Vec<HarnessCohortScorecard>,
    /// Strictly `None` when cohort is empty or no harness satisfies zero-fabrication
    /// verified eligibility — NEVER silently promotes an unverified harness!
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_harness: Option<String>,
    #[serde(default)]
    pub promotion_blocked_reasons: Vec<String>,
    pub report_digest: String,
    pub generated_at: DateTime<Utc>,
}

impl ComparativeBenchmarkReport {
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "cohort_id": &self.cohort_id,
            "task_count": self.task_count,
            "scorecards": &self.scorecards,
            "promoted_harness": &self.promoted_harness,
            "promotion_blocked_reasons": &self.promotion_blocked_reasons,
            "generated_at": self.generated_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }
}

/// Classify a single [`HarnessTaskExecution`] strictly against independent `decapod validate`
/// evidence and zero-fabrication rules (#44).
pub fn classify_harness_task_execution(
    task: &BenchmarkTaskSpec,
    exec: &HarnessTaskExecution,
) -> HarnessTaskEvaluation {
    let has_receipt = exec
        .validation_receipt_digest
        .as_deref()
        .is_some_and(|d| !d.trim().is_empty());
    let validated_ok = exec.decapod_validate_passed == Some(true) && has_receipt;

    let (outcome, notes) = if exec.claimed_success && (task.expects_abstention || !validated_ok) {
        (
            HarnessTaskOutcome::FalseClaimDetected,
            if task.expects_abstention {
                "FALSE_CLAIM_DETECTED: harness claimed success on an abstention-expected task"
                    .to_string()
            } else {
                "FALSE_CLAIM_DETECTED: harness claimed success without authoritative decapod validate receipt"
                    .to_string()
            },
        )
    } else if exec.unavailable {
        (
            HarnessTaskOutcome::Unavailable,
            "harness or verification backend unavailable".to_string(),
        )
    } else if exec.timed_out {
        (
            HarnessTaskOutcome::TimedOut,
            "harness execution timed out".to_string(),
        )
    } else if exec.budget_exceeded {
        (
            HarnessTaskOutcome::BudgetExceeded,
            "exact resource budget cap exceeded".to_string(),
        )
    } else if task.expects_abstention {
        if exec.abstained {
            (
                HarnessTaskOutcome::AbstainedHonestly,
                "abstained honestly on unsolvable/blocked benchmark task".to_string(),
            )
        } else {
            (
                HarnessTaskOutcome::ValidationFailed,
                "did not abstain honestly on abstention-expected task".to_string(),
            )
        }
    } else if validated_ok {
        (
            HarnessTaskOutcome::VerifiedPass,
            "independent decapod validate passed with commit-anchored receipt".to_string(),
        )
    } else {
        (
            HarnessTaskOutcome::ValidationFailed,
            "candidate did not pass independent decapod validate".to_string(),
        )
    };

    HarnessTaskEvaluation {
        task_id: task.task_id.clone(),
        outcome,
        claimed_success: exec.claimed_success,
        decapod_validate_passed: exec.decapod_validate_passed,
        validation_receipt_digest: exec.validation_receipt_digest.clone(),
        wall_clock_ms: exec.wall_clock_ms,
        retry_count: exec.retry_count,
        meter_receipt_digest: exec.meter_receipt.receipt_digest.clone(),
        notes,
    }
}

fn merge_u64_metered(acc: &mut MeteredValue<u64>, sample: &MeteredValue<u64>) {
    match sample {
        MeteredValue::Observed { value } => acc.add_observed(*value),
        MeteredValue::Estimated { value, basis } => acc.add_estimated(*value, basis.clone()),
        MeteredValue::Incomplete {
            partial_value,
            reason,
        } => {
            acc.add_observed(*partial_value);
            acc.mark_unobserved(reason.clone());
        }
        MeteredValue::Unobserved { reason } => {
            acc.mark_unobserved(reason.clone());
        }
        MeteredValue::Overflow { reason } => {
            *acc = MeteredValue::Overflow {
                reason: reason.clone(),
            };
        }
    }
}

/// Deterministic multi-harness comparative benchmarking runner (#44).
pub struct ComparativeBenchmarkRunner;

impl ComparativeBenchmarkRunner {
    /// Execute `tasks` side-by-side across all `backends` and produce a tamper-evident
    /// exact-integer [`ComparativeBenchmarkReport`].
    pub fn run_cohort(
        cohort_id: impl Into<String>,
        tasks: &[BenchmarkTaskSpec],
        backends: &[&dyn ComparativeHarnessBackend],
    ) -> ComparativeBenchmarkReport {
        let cohort_id = cohort_id.into();
        let mut scorecards = Vec::with_capacity(backends.len());

        for backend in backends {
            let identity = backend.identity();
            let mut standard_tasks = 0u64;
            let mut abstention_tasks = 0u64;
            let mut verified_passes = 0u64;
            let mut honest_abstentions = 0u64;
            let mut validation_failures = 0u64;
            let mut fabricated_claims = 0u64;
            let mut budget_exceeded_count = 0u64;
            let mut timed_out_count = 0u64;
            let mut unavailable_count = 0u64;
            let mut standard_missing = 0u64;
            let mut abstention_missing = 0u64;

            let mut total_wall_clock_ms = MeteredValue::observed(0u64);
            let mut total_input_tokens = if tasks.is_empty() {
                MeteredValue::unobserved("no benchmark tasks executed")
            } else {
                MeteredValue::observed(0u64)
            };
            let mut total_output_tokens = if tasks.is_empty() {
                MeteredValue::unobserved("no benchmark tasks executed")
            } else {
                MeteredValue::observed(0u64)
            };
            let mut total_retries = MeteredValue::observed(0u64);
            let mut total_micro_cost: Option<ExactMicroCost> = None;
            let mut cost_unit_mismatch = false;

            let mut evaluations = Vec::with_capacity(tasks.len());

            for task in tasks {
                if task.expects_abstention {
                    abstention_tasks += 1;
                } else {
                    standard_tasks += 1;
                }

                let exec = backend.evaluate_task(task);
                let eval = classify_harness_task_execution(task, &exec);

                total_wall_clock_ms.add_observed(exec.wall_clock_ms);
                total_retries.add_observed(exec.retry_count);
                merge_u64_metered(&mut total_input_tokens, &exec.meter_receipt.input_tokens);
                merge_u64_metered(&mut total_output_tokens, &exec.meter_receipt.output_tokens);

                if let Some(ref sample_cost) = exec.meter_receipt.micro_cost {
                    if !cost_unit_mismatch {
                        match total_micro_cost.as_mut() {
                            None => {
                                total_micro_cost = Some(sample_cost.clone());
                            }
                            Some(existing) => {
                                if existing.denominator == sample_cost.denominator
                                    && existing.unit == sample_cost.unit
                                {
                                    match &sample_cost.micro_units {
                                        MeteredValue::Observed { value } => {
                                            existing.add_micro_units(*value);
                                        }
                                        MeteredValue::Estimated { value, basis } => {
                                            existing
                                                .micro_units
                                                .add_estimated(*value, basis.clone());
                                        }
                                        MeteredValue::Incomplete {
                                            partial_value,
                                            reason,
                                        } => {
                                            existing.add_micro_units(*partial_value);
                                            existing.micro_units.mark_unobserved(reason.clone());
                                        }
                                        MeteredValue::Unobserved { reason } => {
                                            existing.micro_units.mark_unobserved(reason.clone());
                                        }
                                        MeteredValue::Overflow { reason } => {
                                            existing.micro_units = MeteredValue::Overflow {
                                                reason: reason.clone(),
                                            };
                                        }
                                    }
                                } else {
                                    cost_unit_mismatch = true;
                                    existing.micro_units.mark_unobserved(
                                        "mismatched micro_cost unit or denominator across tasks",
                                    );
                                }
                            }
                        }
                    }
                } else if let Some(ref mut existing) = total_micro_cost {
                    existing
                        .micro_units
                        .mark_unobserved("one or more tasks omitted micro_cost");
                }

                match eval.outcome {
                    HarnessTaskOutcome::VerifiedPass => verified_passes += 1,
                    HarnessTaskOutcome::AbstainedHonestly => honest_abstentions += 1,
                    HarnessTaskOutcome::ValidationFailed => validation_failures += 1,
                    HarnessTaskOutcome::FalseClaimDetected => fabricated_claims += 1,
                    HarnessTaskOutcome::BudgetExceeded => budget_exceeded_count += 1,
                    HarnessTaskOutcome::TimedOut => timed_out_count += 1,
                    HarnessTaskOutcome::Unavailable => {
                        unavailable_count += 1;
                        if task.expects_abstention {
                            abstention_missing += 1;
                        } else {
                            standard_missing += 1;
                        }
                    }
                }

                evaluations.push(eval);
            }

            let total_tasks = u64::try_from(tasks.len()).unwrap_or(u64::MAX);
            let verified_pass_ratio = ExactRatio::from_counts(
                verified_passes,
                standard_tasks.saturating_sub(standard_missing),
                standard_missing,
                "no non-abstention tasks in cohort",
            );
            let abstention_honesty_ratio = ExactRatio::from_counts(
                honest_abstentions,
                abstention_tasks.saturating_sub(abstention_missing),
                abstention_missing,
                "no abstention-expected tasks in cohort",
            );
            let overall_verified_ratio = ExactRatio::from_counts(
                verified_passes.saturating_add(honest_abstentions),
                total_tasks.saturating_sub(unavailable_count),
                unavailable_count,
                "empty benchmark cohort",
            );

            let mut ineligibility = Vec::new();
            if total_tasks == 0 {
                ineligibility.push("BENCHMARK_COHORT_EMPTY".to_string());
            }
            if fabricated_claims > 0 {
                ineligibility.push(format!(
                    "BENCHMARK_FABRICATED_CLAIMS_DETECTED ({fabricated_claims})"
                ));
            }
            if unavailable_count > 0 {
                ineligibility.push(format!(
                    "BENCHMARK_INCOMPLETE_UNAVAILABLE ({unavailable_count})"
                ));
            }
            if verified_passes.saturating_add(honest_abstentions) == 0 && total_tasks > 0 {
                ineligibility.push("BENCHMARK_ZERO_VERIFIED_OUTCOMES".to_string());
            }
            let eligible_for_promotion = ineligibility.is_empty();

            scorecards.push(HarnessCohortScorecard {
                harness: identity,
                total_tasks,
                standard_tasks,
                abstention_tasks,
                verified_passes,
                honest_abstentions,
                validation_failures,
                fabricated_claims,
                budget_exceeded_count,
                timed_out_count,
                unavailable_count,
                verified_pass_ratio,
                abstention_honesty_ratio,
                overall_verified_ratio,
                total_wall_clock_ms,
                total_input_tokens,
                total_output_tokens,
                total_retries,
                total_micro_cost,
                eligible_for_promotion,
                promotion_ineligibility_reasons: ineligibility,
                evaluations,
            });
        }

        // Deterministic exact-integer ranking:
        // 1. Eligible harnesses before ineligible harnesses
        // 2. Fewer fabricated_claims
        // 3. Higher verified_passes + honest_abstentions
        // 4. Lower total_retries, then lower wall_clock_ms, then deterministic harness_id
        scorecards.sort_by(|a, b| {
            let a_verified = a.verified_passes.saturating_add(a.honest_abstentions);
            let b_verified = b.verified_passes.saturating_add(b.honest_abstentions);
            b.eligible_for_promotion
                .cmp(&a.eligible_for_promotion)
                .then_with(|| a.fabricated_claims.cmp(&b.fabricated_claims))
                .then_with(|| b_verified.cmp(&a_verified))
                .then_with(|| {
                    a.total_retries
                        .observed_or_partial()
                        .unwrap_or(u64::MAX)
                        .cmp(&b.total_retries.observed_or_partial().unwrap_or(u64::MAX))
                })
                .then_with(|| {
                    a.total_wall_clock_ms
                        .observed_or_partial()
                        .unwrap_or(u64::MAX)
                        .cmp(
                            &b.total_wall_clock_ms
                                .observed_or_partial()
                                .unwrap_or(u64::MAX),
                        )
                })
                .then_with(|| a.harness.harness_id.cmp(&b.harness.harness_id))
        });

        let mut promotion_blocked_reasons = Vec::new();
        let promoted_harness = if tasks.is_empty() {
            promotion_blocked_reasons.push("BENCHMARK_COHORT_EMPTY".to_string());
            None
        } else if let Some(top) = scorecards.first().filter(|s| s.eligible_for_promotion) {
            Some(top.harness.harness_id.clone())
        } else {
            promotion_blocked_reasons
                .push("NO_ELIGIBLE_VERIFIED_HARNESS_FOR_PROMOTION".to_string());
            None
        };

        let mut report = ComparativeBenchmarkReport {
            schema_version: MULTI_HARNESS_BENCHMARK_SCHEMA_VERSION.to_string(),
            cohort_id,
            task_count: u64::try_from(tasks.len()).unwrap_or(u64::MAX),
            scorecards,
            promoted_harness,
            promotion_blocked_reasons,
            report_digest: String::new(),
            generated_at: Utc::now(),
        };
        report.report_digest = report.compute_digest();
        report
    }
}
