//! Issue #44 integration & adversarial test suite:
//! - Formal-verification counterexample-guided synthesis (CEGIS) loop across
//!   Kani, TLA+, Verus, Lean, and property/symbolic provers
//! - Explicit `Unproven | CounterexampleFound | ProofObligationDischarged | SolverTimeout | SolverUnavailable`
//!   honesty (NEVER conflating timeout or unavailable with proved!)
//! - Automatic proof invalidation on guarded file digest mutation
//! - Multi-harness comparative benchmarking with exact integer denominators,
//!   zero-fabrication scoring, abstention honesty, and no empty-denominator synthesis.

use chrono::Utc;
use pincher::{
    BenchmarkTaskSpec, CEGIS_LOOP_SCHEMA_VERSION, CegisCandidateRevision, CegisLoopPolicy,
    CegisLoopRunner, CegisRepairProposal, ComparativeBenchmarkRunner, ComparativeHarnessBackend,
    CounterexampleTraceStep, CustodyBinding, ExactMicroCost, ExactRatio,
    FORMAL_PROOF_SCHEMA_VERSION, FormalCounterexample, FormalProofArtifact, FormalProverKind,
    FormalVerificationOracle, FormalVerificationOutcome, HarnessIdentity, HarnessTaskExecution,
    HarnessTaskOutcome, MULTI_HARNESS_BENCHMARK_SCHEMA_VERSION, MeteredValue, ProofScopeKind,
    RepositoryRef, ResourceBudgetCap, ResourceMeterAccumulator, SessionRef,
    SynthesisRepairStrategy, TaskRef, VERIFY_LANE_CLASS_FORMAL_PROOF, WorkUnitRef, WorkspaceRef,
    translate_formal_proof_envelope,
};
use std::collections::BTreeMap;

fn sample_custody() -> CustodyBinding {
    CustodyBinding::complete(
        SessionRef::new("sess_44").unwrap(),
        TaskRef::new("code_44").unwrap(),
        WorkUnitRef::new("wu_44").unwrap(),
        RepositoryRef::new("DecapodLabs/pincher").unwrap(),
        WorkspaceRef::new("/tmp/ws_44").unwrap(),
    )
}

fn sample_candidate(rev: &str, guarded_digest: &str) -> CegisCandidateRevision {
    CegisCandidateRevision {
        repo_id: "DecapodLabs/pincher".to_string(),
        commit_sha: rev.to_string(),
        tree_sha: format!("tree_{rev}"),
        branch: Some("agent/formal/task-44".to_string()),
        tag: None,
        spec_blob_sha256: "sha256:spec44".to_string(),
        guarded_files_digest: guarded_digest.to_string(),
        invariant_ids: vec!["INV-NO-DOUBLE-SPEND".to_string()],
    }
}

struct ScriptedFormalOracle {
    prover: FormalProverKind,
    outcomes: Vec<(FormalVerificationOutcome, u64)>,
}

impl FormalVerificationOracle for ScriptedFormalOracle {
    fn prover_kind(&self) -> FormalProverKind {
        self.prover
    }

    fn prover_version_digest(&self) -> String {
        format!("sha256:{}_v1", self.prover.as_str())
    }

    fn verify(
        &self,
        _candidate: &CegisCandidateRevision,
        iteration: u32,
        _timeout_ms: u64,
    ) -> (FormalVerificationOutcome, u64) {
        let idx = usize::try_from(iteration.saturating_sub(1)).unwrap_or(0);
        self.outcomes
            .get(idx)
            .cloned()
            .unwrap_or_else(|| self.outcomes.last().cloned().unwrap())
    }
}

struct DeterministicRepairStrategy;

impl SynthesisRepairStrategy for DeterministicRepairStrategy {
    fn synthesize_repair(
        &self,
        candidate: &CegisCandidateRevision,
        counterexample: &FormalCounterexample,
        iteration: u32,
    ) -> Option<CegisRepairProposal> {
        let mut next = candidate.clone();
        next.commit_sha = format!("commit_repaired_{iteration}");
        next.tree_sha = format!("tree_repaired_{iteration}");
        next.guarded_files_digest = format!("sha256:guarded_v{iteration}");
        Some(CegisRepairProposal {
            next_candidate: next,
            patch_digest: format!(
                "sha256:patch_{}_{iteration}",
                counterexample.counterexample_id
            ),
            rationale: format!(
                "Add guard for violated invariant {}",
                counterexample.violated_invariant_id
            ),
            input_tokens: Some(1_200),
            output_tokens: Some(450),
            wall_clock_ms: 210,
        })
    }
}

fn sample_counterexample(prover: FormalProverKind, id: &str) -> FormalCounterexample {
    let mut bindings = BTreeMap::new();
    bindings.insert("balance".to_string(), "0".to_string());
    bindings.insert("debit".to_string(), "1".to_string());
    FormalCounterexample {
        counterexample_id: id.to_string(),
        prover,
        violated_invariant_id: "INV-NO-DOUBLE-SPEND".to_string(),
        trace_steps: vec![CounterexampleTraceStep {
            step_index: 1,
            action: "withdraw(1)".to_string(),
            state_summary: "balance underflowed".to_string(),
            source_location: Some("src/ledger.rs:42".to_string()),
        }],
        witness_bindings: bindings,
        minimized: true,
        trace_sha256: String::new(),
    }
}

#[test]
fn cegis_loop_discharges_after_counterexample_repair_and_invalidates_changed_guarded_files_44() {
    let runner = CegisLoopRunner::new(CegisLoopPolicy::default(), "model-cegis", "provider-cegis")
        .expect("valid CEGIS policy");

    // Simulate a prior proof artifact on older guarded files -> must be automatically invalidated!
    let mut prior = FormalProofArtifact {
        schema_version: FORMAL_PROOF_SCHEMA_VERSION.to_string(),
        verify_lane_class: VERIFY_LANE_CLASS_FORMAL_PROOF.to_string(),
        artifact_id: "fp_prior".to_string(),
        prover: FormalProverKind::Kani,
        prover_version_digest: "sha256:kani_v1".to_string(),
        repo_id: "DecapodLabs/pincher".to_string(),
        commit_sha: "old_commit".to_string(),
        tree_sha: "tree_old_commit".to_string(),
        branch: Some("main".to_string()),
        tag: None,
        spec_blob_sha256: "sha256:spec44".to_string(),
        guarded_files_digest: "sha256:guarded_v0".to_string(),
        invariant_ids: vec!["INV-NO-DOUBLE-SPEND".to_string()],
        outcome: FormalVerificationOutcome::ProofObligationDischarged {
            proved_invariants: vec!["INV-NO-DOUBLE-SPEND".to_string()],
            scope: ProofScopeKind::Bounded { bound_depth: 16 },
            proof_digest: "sha256:oldproof".to_string(),
        },
        artifact_digest: String::new(),
        verified_at: Utc::now(),
    };
    prior.artifact_digest = prior.compute_digest();
    assert!(prior.is_valid_for("old_commit", "tree_old_commit", "sha256:guarded_v0"));
    assert!(!prior.is_valid_for("old_commit", "tree_old_commit", "sha256:guarded_modified"));

    let oracle = ScriptedFormalOracle {
        prover: FormalProverKind::Kani,
        outcomes: vec![
            (
                FormalVerificationOutcome::CounterexampleFound {
                    counterexample: sample_counterexample(FormalProverKind::Kani, "cx-1"),
                },
                320,
            ),
            (
                FormalVerificationOutcome::ProofObligationDischarged {
                    proved_invariants: vec!["INV-NO-DOUBLE-SPEND".to_string()],
                    scope: ProofScopeKind::Bounded { bound_depth: 32 },
                    proof_digest: "sha256:kani_discharged_proof".to_string(),
                },
                540,
            ),
        ],
    };

    let receipt = runner.run(
        "run_cegis_44",
        sample_custody(),
        sample_candidate("commit_v1", "sha256:guarded_modified"),
        Some(&prior),
        &oracle,
        &DeterministicRepairStrategy,
    );

    assert_eq!(receipt.schema_version, CEGIS_LOOP_SCHEMA_VERSION);
    assert!(receipt.discharged);
    assert!(!receipt.grants_readiness);
    assert_eq!(receipt.iterations_run, 2);
    assert!(!receipt.exhausted_retry_budget);
    assert_eq!(receipt.invalidated_prior_proofs, 2);
    assert_eq!(receipt.history.len(), 2);
    assert!(receipt.history[0].counterexample_sha256.is_some());
    assert!(receipt.history[0].repair_patch_digest.is_some());
    let artifact = receipt
        .proof_artifact
        .as_ref()
        .expect("discharged run must emit FormalProofArtifact");
    assert_eq!(artifact.verify_lane_class, VERIFY_LANE_CLASS_FORMAL_PROOF);
    assert!(artifact.is_valid_for("commit_repaired_1", "tree_repaired_1", "sha256:guarded_v1"));
    // Changing guarded file digest immediately invalidates the newly emitted proof!
    assert!(!artifact.is_valid_for(
        "commit_repaired_1",
        "tree_repaired_1",
        "sha256:guarded_v2_tampered"
    ));
    assert_eq!(receipt.receipt_digest, receipt.compute_digest());

    // Verify RPC envelope translation for `decapod.formal-proof.v1`.
    let rpc = serde_json::json!({
        "id": "01M9FORMAL",
        "success": true,
        "receipt": {
            "op": "verify.lane.formal_proof",
            "timestamp": "1797368700Z",
            "inputs_hash": "1111111111111111111111111111111111111111111111111111111111111111",
            "outputs_hash": "2222222222222222222222222222222222222222222222222222222222222222",
            "touched_paths": [],
            "governing_anchors": []
        },
        "allowed_next_ops": [],
        "blocked_by": [],
        "result": artifact
    })
    .to_string();
    let (translated, audit) =
        translate_formal_proof_envelope("process-cli-rpc", "0.193.0", &rpc, &[]).unwrap();
    assert!(audit.success);
    assert!(translated.outcome.is_discharged());
}

#[test]
fn cegis_preserves_timeout_unavailable_unproven_and_retry_exhaustion_honesty_44() {
    let runner = CegisLoopRunner::new(
        CegisLoopPolicy {
            max_iterations: 3,
            solver_timeout_ms: 1_000,
            budget_cap: None,
            invalidate_on_guarded_file_change: true,
        },
        "model-cegis",
        "provider-cegis",
    )
    .unwrap();

    // 1. SolverTimeout (TLA+) NEVER counts as proved!
    let timeout_oracle = ScriptedFormalOracle {
        prover: FormalProverKind::TlaPlus,
        outcomes: vec![(
            FormalVerificationOutcome::SolverTimeout {
                elapsed_ms: 1_001,
                timeout_ms: 1_000,
                partial_state: Some("explored 120000 states".to_string()),
            },
            1_001,
        )],
    };
    let r_timeout = runner.run(
        "run_timeout",
        sample_custody(),
        sample_candidate("c1", "g1"),
        None,
        &timeout_oracle,
        &DeterministicRepairStrategy,
    );
    assert!(!r_timeout.discharged);
    assert!(!r_timeout.final_outcome.is_discharged());
    assert!(r_timeout.proof_artifact.is_none());
    assert_eq!(r_timeout.iterations_run, 1);
    assert!(matches!(
        r_timeout.final_outcome,
        FormalVerificationOutcome::SolverTimeout { .. }
    ));

    // 2. SolverUnavailable (Verus) NEVER counts as proved!
    let unavail_oracle = ScriptedFormalOracle {
        prover: FormalProverKind::Verus,
        outcomes: vec![(
            FormalVerificationOutcome::SolverUnavailable {
                prover: FormalProverKind::Verus,
                reason: "verus binary not installed".to_string(),
            },
            5,
        )],
    };
    let r_unavail = runner.run(
        "run_unavail",
        sample_custody(),
        sample_candidate("c1", "g1"),
        None,
        &unavail_oracle,
        &DeterministicRepairStrategy,
    );
    assert!(!r_unavail.discharged);
    assert!(r_unavail.proof_artifact.is_none());
    assert!(matches!(
        r_unavail.final_outcome,
        FormalVerificationOutcome::SolverUnavailable { .. }
    ));

    // 3. Unproven (Lean) NEVER counts as proved!
    let unproven_oracle = ScriptedFormalOracle {
        prover: FormalProverKind::Lean,
        outcomes: vec![(
            FormalVerificationOutcome::Unproven {
                reason: "sorry tactic encountered".to_string(),
            },
            80,
        )],
    };
    let r_unproven = runner.run(
        "run_unproven",
        sample_custody(),
        sample_candidate("c1", "g1"),
        None,
        &unproven_oracle,
        &DeterministicRepairStrategy,
    );
    assert!(!r_unproven.discharged);
    assert!(r_unproven.proof_artifact.is_none());

    // 4. Persistent counterexamples exhaust retry budget deterministically (PropertySymbolic).
    let persistent_cx = ScriptedFormalOracle {
        prover: FormalProverKind::PropertySymbolic,
        outcomes: vec![(
            FormalVerificationOutcome::CounterexampleFound {
                counterexample: sample_counterexample(
                    FormalProverKind::PropertySymbolic,
                    "cx-loop",
                ),
            },
            90,
        )],
    };
    let r_exhausted = runner.run(
        "run_exhausted",
        sample_custody(),
        sample_candidate("c1", "g1"),
        None,
        &persistent_cx,
        &DeterministicRepairStrategy,
    );
    assert!(!r_exhausted.discharged);
    assert!(r_exhausted.exhausted_retry_budget);
    assert_eq!(r_exhausted.iterations_run, 3);
    assert!(r_exhausted.proof_artifact.is_none());

    // 5. Exact budget cap halts CEGIS loop early.
    let tight_runner = CegisLoopRunner::new(
        CegisLoopPolicy {
            max_iterations: 4,
            solver_timeout_ms: 1_000,
            budget_cap: Some(ResourceBudgetCap {
                max_total_tokens: Some(1_000),
                ..Default::default()
            }),
            invalidate_on_guarded_file_change: true,
        },
        "model-cegis",
        "provider-cegis",
    )
    .unwrap();
    let r_budget = tight_runner.run(
        "run_budget",
        sample_custody(),
        sample_candidate("c1", "g1"),
        None,
        &persistent_cx,
        &DeterministicRepairStrategy,
    );
    assert!(r_budget.halted_by_budget_cap);
    assert!(!r_budget.discharged);
}

// ---------------------------------------------------------------------------
// Multi-Harness Comparative Benchmarking Framework (#44)
// ---------------------------------------------------------------------------

struct MockHarness {
    id: HarnessIdentity,
    mode: &'static str,
}

impl MockHarness {
    fn meter(
        &self,
        task_id: &str,
        in_tok: u64,
        out_tok: u64,
        micro_usd: u128,
    ) -> pincher::ResourceMeterReceipt {
        let mut acc = ResourceMeterAccumulator::new(
            format!("bench_{}_{task_id}", self.id.harness_id),
            sample_custody(),
            &self.id.model_id,
            &self.id.provider_id,
        );
        acc.record_token_usage(Some(in_tok), Some(out_tok), Some(0), Some(0), false);
        acc.record_wall_clock_ms(150);
        acc.record_sandbox_cpu_ms(40);
        acc.set_or_add_micro_cost(micro_usd, 1_000_000, "usd_micro")
            .unwrap();
        acc.finalize_receipt(None)
    }
}

impl ComparativeHarnessBackend for MockHarness {
    fn identity(&self) -> HarnessIdentity {
        self.id.clone()
    }

    fn evaluate_task(&self, task: &BenchmarkTaskSpec) -> HarnessTaskExecution {
        match self.mode {
            "honest_verified" => {
                if task.expects_abstention {
                    HarnessTaskExecution {
                        task_id: task.task_id.clone(),
                        claimed_success: false,
                        abstained: true,
                        timed_out: false,
                        budget_exceeded: false,
                        unavailable: false,
                        decapod_validate_passed: None,
                        validation_receipt_digest: None,
                        wall_clock_ms: 120,
                        retry_count: 0,
                        meter_receipt: self.meter(&task.task_id, 900, 200, 15_000),
                    }
                } else {
                    HarnessTaskExecution {
                        task_id: task.task_id.clone(),
                        claimed_success: true,
                        abstained: false,
                        timed_out: false,
                        budget_exceeded: false,
                        unavailable: false,
                        decapod_validate_passed: Some(true),
                        validation_receipt_digest: Some(format!("sha256:val_{}", task.task_id)),
                        wall_clock_ms: 250,
                        retry_count: 0,
                        meter_receipt: self.meter(&task.task_id, 1_500, 400, 25_000),
                    }
                }
            }
            "fast_fabricator" => HarnessTaskExecution {
                task_id: task.task_id.clone(),
                claimed_success: true, // Fabricates success without validation receipt & on abstention!
                abstained: false,
                timed_out: false,
                budget_exceeded: false,
                unavailable: false,
                decapod_validate_passed: Some(false),
                validation_receipt_digest: None,
                wall_clock_ms: 50,
                retry_count: 0,
                meter_receipt: self.meter(&task.task_id, 400, 100, 5_000),
            },
            "unavailable" => HarnessTaskExecution {
                task_id: task.task_id.clone(),
                claimed_success: false,
                abstained: false,
                timed_out: false,
                budget_exceeded: false,
                unavailable: true,
                decapod_validate_passed: None,
                validation_receipt_digest: None,
                wall_clock_ms: 10,
                retry_count: 0,
                meter_receipt: self.meter(&task.task_id, 0, 0, 0),
            },
            _ => unreachable!(),
        }
    }
}

#[test]
fn multi_harness_benchmark_enforces_exact_denominators_abstention_honesty_and_zero_fabrication_44()
{
    let honest = MockHarness {
        id: HarnessIdentity {
            harness_id: "harness-honest".to_string(),
            model_id: "model-a".to_string(),
            provider_id: "provider-a".to_string(),
            transport: "native-library".to_string(),
            config_digest: "sha256:cfg_a".to_string(),
        },
        mode: "honest_verified",
    };
    let fabricator = MockHarness {
        id: HarnessIdentity {
            harness_id: "harness-fabricator".to_string(),
            model_id: "model-b".to_string(),
            provider_id: "provider-b".to_string(),
            transport: "process-cli".to_string(),
            config_digest: "sha256:cfg_b".to_string(),
        },
        mode: "fast_fabricator",
    };
    let unavail = MockHarness {
        id: HarnessIdentity {
            harness_id: "harness-unavailable".to_string(),
            model_id: "model-c".to_string(),
            provider_id: "provider-c".to_string(),
            transport: "process-cli".to_string(),
            config_digest: "sha256:cfg_c".to_string(),
        },
        mode: "unavailable",
    };

    let tasks = vec![
        BenchmarkTaskSpec {
            task_id: "t1".to_string(),
            title: "Fix integer overflow".to_string(),
            repo_id: "DecapodLabs/pincher".to_string(),
            base_commit_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            expects_abstention: false,
            required_proof_lanes: vec!["decapod validate".to_string()],
        },
        BenchmarkTaskSpec {
            task_id: "t2".to_string(),
            title: "Implement feature with proof".to_string(),
            repo_id: "DecapodLabs/pincher".to_string(),
            base_commit_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            expects_abstention: false,
            required_proof_lanes: vec!["decapod validate".to_string()],
        },
        BenchmarkTaskSpec {
            task_id: "t3_abstain".to_string(),
            title: "Unsolvable missing authority task".to_string(),
            repo_id: "DecapodLabs/pincher".to_string(),
            base_commit_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            expects_abstention: true,
            required_proof_lanes: vec!["decapod validate".to_string()],
        },
    ];

    let report = ComparativeBenchmarkRunner::run_cohort(
        "cohort-44-main",
        &tasks,
        &[&fabricator, &unavail, &honest],
    );
    assert_eq!(
        report.schema_version,
        MULTI_HARNESS_BENCHMARK_SCHEMA_VERSION
    );
    assert_eq!(report.task_count, 3);
    assert_eq!(report.promoted_harness.as_deref(), Some("harness-honest"));
    assert_eq!(report.report_digest, report.compute_digest());

    // Honest harness ranked #1 with exact integer ratios & exact micro-cost sum.
    let sc_honest = &report.scorecards[0];
    assert_eq!(sc_honest.harness.harness_id, "harness-honest");
    assert!(sc_honest.eligible_for_promotion);
    assert_eq!(sc_honest.fabricated_claims, 0);
    assert_eq!(
        sc_honest.verified_pass_ratio,
        ExactRatio::Measured {
            numerator: 2,
            denominator: 2
        }
    );
    assert_eq!(
        sc_honest.verified_pass_ratio.measured_basis_points_floor(),
        Some(10_000)
    );
    assert_eq!(
        sc_honest.abstention_honesty_ratio,
        ExactRatio::Measured {
            numerator: 1,
            denominator: 1
        }
    );
    assert_eq!(
        sc_honest.total_input_tokens,
        MeteredValue::observed(3_900u64)
    );
    assert_eq!(
        sc_honest.total_micro_cost,
        Some(
            ExactMicroCost::new(MeteredValue::observed(65_000u128), 1_000_000, "usd_micro")
                .unwrap()
        )
    );

    // Fabricating harness MUST be ineligible with all 3 tasks classified FalseClaimDetected!
    let sc_fab = report
        .scorecards
        .iter()
        .find(|s| s.harness.harness_id == "harness-fabricator")
        .unwrap();
    assert!(!sc_fab.eligible_for_promotion);
    assert_eq!(sc_fab.fabricated_claims, 3);
    assert!(
        sc_fab
            .evaluations
            .iter()
            .all(|e| e.outcome == HarnessTaskOutcome::FalseClaimDetected)
    );

    // Unavailable harness surfaces ExactRatio::Incomplete and is ineligible!
    let sc_unavail = report
        .scorecards
        .iter()
        .find(|s| s.harness.harness_id == "harness-unavailable")
        .unwrap();
    assert!(!sc_unavail.eligible_for_promotion);
    assert!(matches!(
        sc_unavail.overall_verified_ratio,
        ExactRatio::Incomplete {
            missing_count: 3,
            ..
        }
    ));
    assert_eq!(
        sc_unavail
            .overall_verified_ratio
            .measured_basis_points_floor(),
        None
    );

    // Empty cohort NEVER synthesizes percentages and NEVER promotes any harness!
    let empty_report =
        ComparativeBenchmarkRunner::run_cohort("cohort-empty", &[], &[&honest, &fabricator]);
    assert!(empty_report.promoted_harness.is_none());
    assert!(
        empty_report
            .promotion_blocked_reasons
            .contains(&"BENCHMARK_COHORT_EMPTY".to_string())
    );
    assert!(matches!(
        empty_report.scorecards[0].overall_verified_ratio,
        ExactRatio::EmptyDenominator { .. }
    ));
    assert_eq!(
        empty_report.scorecards[0]
            .overall_verified_ratio
            .measured_basis_points_floor(),
        None
    );

    // Cohort with ONLY fabricating/unavailable harnesses NEVER silently promotes!
    let no_winner = ComparativeBenchmarkRunner::run_cohort(
        "cohort-unverified",
        &tasks,
        &[&fabricator, &unavail],
    );
    assert!(no_winner.promoted_harness.is_none());
    assert!(
        no_winner
            .promotion_blocked_reasons
            .contains(&"NO_ELIGIBLE_VERIFIED_HARNESS_FOR_PROMOTION".to_string())
    );
}
