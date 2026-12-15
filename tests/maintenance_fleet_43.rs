//! Issue #43 integration & adversarial test suite:
//! Policy-bounded autonomous maintenance fleet runner (`pincher.maintenance-runner.v1`,
//! consuming `decapod.maintenance-program.v1` and pre-merge `inquisition.simulate`):
//! - All 4 maintenance loop classes (`CveRemediation`, `FlakyTestQuarantineAndFix`,
//!   `IacDriftReconciliation`, `PqCryptoMigration`)
//! - Exact-integer `ResourceBudgetCap`, retry/concurrency/blast-radius allowlists
//! - Stale-baseline & consecutive-failure circuit breakers
//! - Pre-merge `inquisition.simulate` regression gates
//! - Authoritative `decapod validate` proof binding & zero-transcript `HandoffEnvelopeV2` escalations.

use pincher::{
    CircuitBreakerState, HandoffEnvelopeV2, MAINTENANCE_PROGRAM_SCHEMA_VERSION,
    MAINTENANCE_RUNNER_SCHEMA_VERSION, MaintenanceAttemptResult, MaintenanceCandidateItem,
    MaintenanceFleetRunner, MaintenanceItemExecutor, MaintenanceItemStatus, MaintenanceLoopClass,
    MaintenanceProgramContract, PreMergeSimulationReport, ResourceBudgetCap,
    SIMULATION_REPORT_SCHEMA_VERSION, translate_inquisition_simulate_envelope,
};

fn base_contract(
    loop_class: MaintenanceLoopClass,
    allowlist: Vec<&str>,
) -> MaintenanceProgramContract {
    MaintenanceProgramContract {
        schema_version: MAINTENANCE_PROGRAM_SCHEMA_VERSION.to_string(),
        program_id: format!("prog_{}", loop_class.as_str()),
        loop_class,
        trigger_predicate: loop_class.expected_trigger(),
        repo_id: "DecapodLabs/pincher".to_string(),
        accepted_base_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        path_allowlist: allowlist.into_iter().map(str::to_string).collect(),
        max_blast_radius_files: 3,
        max_concurrent_worktrees: 4,
        max_retry_attempts: 2,
        consecutive_failure_breaker_threshold: 2,
        budget_cap: ResourceBudgetCap {
            max_total_tokens: Some(50_000),
            max_wall_clock_ms: Some(30_000),
            ..Default::default()
        },
        required_proof_lanes: vec!["decapod validate".to_string(), "cargo-test".to_string()],
        escalation_conditions: vec!["ambiguous_remediation".to_string()],
    }
}

fn clean_simulation(base_sha: &str, head_sha: &str) -> PreMergeSimulationReport {
    PreMergeSimulationReport {
        schema_version: SIMULATION_REPORT_SCHEMA_VERSION.to_string(),
        simulation_id: format!("sim_{head_sha}"),
        base_sha: base_sha.to_string(),
        head_sha: head_sha.to_string(),
        predicted_blast_radius_files: 1,
        breaking_schema_changes: vec![],
        secret_or_iam_drift_detected: false,
        affected_compliance_controls: vec![],
        blind_spots: vec![],
        counterfactual_estimate: true,
        grants_readiness: false,
        authoritative: false,
    }
}

struct PassingMaintenanceExecutor;

impl MaintenanceItemExecutor for PassingMaintenanceExecutor {
    fn execute_attempt(
        &self,
        contract: &MaintenanceProgramContract,
        item: &MaintenanceCandidateItem,
        attempt: u32,
    ) -> MaintenanceAttemptResult {
        let candidate_sha = format!("cand_{}_{attempt}", item.item_id);
        MaintenanceAttemptResult {
            todo_id: format!("todo_{}", item.item_id),
            worktree_branch: format!("agent/maint/{}", item.item_id),
            candidate_sha: candidate_sha.clone(),
            touched_paths: item.target_paths.clone(),
            simulation: Some(clean_simulation(
                &contract.accepted_base_sha,
                &candidate_sha,
            )),
            decapod_validate_passed: true,
            validation_receipt_digest: Some(format!("sha256:val_{}", item.item_id)),
            satisfied_proof_lanes: vec!["decapod validate".to_string(), "cargo-test".to_string()],
            failure_reason: None,
            input_tokens: Some(800),
            output_tokens: Some(250),
            wall_clock_ms: 420,
            bytes_written: 1_024,
        }
    }
}

#[test]
fn all_four_maintenance_loop_classes_verify_with_proof_lineage_and_never_auto_merge_43() {
    let runner = MaintenanceFleetRunner::new("model-maint", "provider-maint");
    let cases = [
        (
            MaintenanceLoopClass::CveRemediation,
            vec!["Cargo.toml", "Cargo.lock"],
            "CVE-2026-9901",
            "Patch reachable hyper CVE in dependency manifest",
        ),
        (
            MaintenanceLoopClass::FlakyTestQuarantineAndFix,
            vec!["tests/runtime_mvp.rs"],
            "flake:runtime_mvp::timeout_race",
            "Eliminate non-deterministic timer race in runtime_mvp",
        ),
        (
            MaintenanceLoopClass::IacDriftReconciliation,
            vec!["infra/main.tf"],
            "drift:aws_s3_bucket.audit_logs",
            "Reconcile drifted S3 versioning block in Terraform module",
        ),
        (
            MaintenanceLoopClass::PqCryptoMigration,
            vec!["src/crypto/handshake.rs"],
            "cbom:rsa-2048-legacy",
            "Migrate classical RSA handshake to ML-KEM hybrid policy",
        ),
    ];

    for (loop_class, paths, finding_ref, summary) in cases {
        let contract = base_contract(loop_class, paths.clone());
        let item = MaintenanceCandidateItem {
            item_id: format!("item_{}", loop_class.as_str()),
            trigger_id: format!("trig_{}", loop_class.as_str()),
            loop_class,
            summary: summary.to_string(),
            baseline_commit_sha: contract.accepted_base_sha.clone(),
            target_paths: paths.iter().map(|s| s.to_string()).collect(),
            finding_ref: finding_ref.to_string(),
            ambiguous: false,
            ambiguity_reason: None,
        };
        let receipt = runner
            .run_wave(
                &contract,
                &contract.accepted_base_sha,
                &[item],
                &PassingMaintenanceExecutor,
            )
            .expect("valid maintenance wave must run cleanly");

        assert_eq!(receipt.schema_version, MAINTENANCE_RUNNER_SCHEMA_VERSION);
        assert_eq!(receipt.proposals_verified, 1);
        assert_eq!(receipt.escalations_emitted, 0);
        assert!(matches!(
            receipt.circuit_breaker,
            CircuitBreakerState::Closed {
                consecutive_failures: 0
            }
        ));
        assert_eq!(receipt.outcomes.len(), 1);
        let out = &receipt.outcomes[0];
        assert_eq!(out.status, MaintenanceItemStatus::PromotionProposed);
        assert!(
            !out.auto_merged,
            "zero auto-merge without explicit policy proof"
        );
        assert!(out.lineage.generated_todo_id.is_some());
        assert!(out.lineage.validation_receipt_digest.is_some());
        assert!(out.lineage.simulation_id.is_some());
        assert_eq!(receipt.receipt_digest, receipt.compute_digest());
    }
}

struct FailingOrUnverifiedExecutor {
    missing_receipt_only: bool,
    simulation_breaking: bool,
    tokens_per_attempt: u64,
}

impl MaintenanceItemExecutor for FailingOrUnverifiedExecutor {
    fn execute_attempt(
        &self,
        contract: &MaintenanceProgramContract,
        item: &MaintenanceCandidateItem,
        attempt: u32,
    ) -> MaintenanceAttemptResult {
        let candidate_sha = format!("badcand_{}_{attempt}", item.item_id);
        let mut sim = clean_simulation(&contract.accepted_base_sha, &candidate_sha);
        if self.simulation_breaking {
            sim.breaking_schema_changes =
                vec!["removed required column orders.currency".to_string()];
        }
        MaintenanceAttemptResult {
            todo_id: format!("todo_{}", item.item_id),
            worktree_branch: format!("agent/maint/{}", item.item_id),
            candidate_sha,
            touched_paths: item.target_paths.clone(),
            simulation: Some(sim),
            decapod_validate_passed: self.missing_receipt_only,
            validation_receipt_digest: None,
            satisfied_proof_lanes: vec!["decapod validate".to_string(), "cargo-test".to_string()],
            failure_reason: if self.missing_receipt_only {
                None
            } else {
                Some("cargo test failed on attempt".to_string())
            },
            input_tokens: Some(self.tokens_per_attempt),
            output_tokens: Some(100),
            wall_clock_ms: 300,
            bytes_written: 512,
        }
    }
}

#[test]
fn maintenance_runner_enforces_circuit_breaker_stale_baseline_blast_radius_budget_sim_and_handoffs_43()
 {
    let runner = MaintenanceFleetRunner::new("model-maint", "provider-maint");

    // 1. Contract omitting `decapod validate` fails closed!
    let mut invalid_contract =
        base_contract(MaintenanceLoopClass::CveRemediation, vec!["Cargo.toml"]);
    invalid_contract.required_proof_lanes = vec!["cargo-test".to_string()];
    assert!(
        runner
            .run_wave(
                &invalid_contract,
                &invalid_contract.accepted_base_sha,
                &[],
                &PassingMaintenanceExecutor
            )
            .is_err()
    );

    // 2. Stale repo baseline trips circuit breaker immediately and rejects all items with handoff!
    let contract = base_contract(MaintenanceLoopClass::CveRemediation, vec!["Cargo.toml"]);
    let item1 = MaintenanceCandidateItem {
        item_id: "cve-1".to_string(),
        trigger_id: "t-1".to_string(),
        loop_class: MaintenanceLoopClass::CveRemediation,
        summary: "Upgrade vulnerable crate".to_string(),
        baseline_commit_sha: contract.accepted_base_sha.clone(),
        target_paths: vec!["Cargo.toml".to_string()],
        finding_ref: "CVE-2026-1001".to_string(),
        ambiguous: false,
        ambiguity_reason: None,
    };
    let stale_rcpt = runner
        .run_wave(
            &contract,
            "ffffffffffffffffffffffffffffffffffffffff",
            std::slice::from_ref(&item1),
            &PassingMaintenanceExecutor,
        )
        .unwrap();
    assert!(matches!(
        stale_rcpt.circuit_breaker,
        CircuitBreakerState::Tripped { ref code, .. } if code == "MAINTENANCE_STALE_BASELINE"
    ));
    assert_eq!(
        stale_rcpt.outcomes[0].status,
        MaintenanceItemStatus::RejectedStaleBaseline
    );
    assert_eq!(stale_rcpt.handoff_envelopes.len(), 1);
    assert!(
        HandoffEnvelopeV2::from_json_verified(
            &serde_json::to_string(&stale_rcpt.handoff_envelopes[0]).unwrap()
        )
        .is_ok()
    );

    // 3. Path allowlist escape rejected fail-closed!
    let escape_item = MaintenanceCandidateItem {
        item_id: "cve-escape".to_string(),
        target_paths: vec!["src/main.rs".to_string()],
        ..item1.clone()
    };
    let esc_rcpt = runner
        .run_wave(
            &contract,
            &contract.accepted_base_sha,
            &[escape_item],
            &PassingMaintenanceExecutor,
        )
        .unwrap();
    assert_eq!(
        esc_rcpt.outcomes[0].status,
        MaintenanceItemStatus::RejectedScopeBlastRadius
    );
    assert_eq!(esc_rcpt.proposals_verified, 0);

    // 4. Pre-merge `inquisition.simulate` breaking regression blocks PR proposal & emits handoff!
    let sim_rcpt = runner
        .run_wave(
            &contract,
            &contract.accepted_base_sha,
            std::slice::from_ref(&item1),
            &FailingOrUnverifiedExecutor {
                missing_receipt_only: true,
                simulation_breaking: true,
                tokens_per_attempt: 1_000,
            },
        )
        .unwrap();
    assert_eq!(
        sim_rcpt.outcomes[0].status,
        MaintenanceItemStatus::RejectedSimulationRegression
    );
    assert_eq!(sim_rcpt.proposals_verified, 0);
    assert_eq!(sim_rcpt.handoff_envelopes.len(), 1);

    // 5. Missing validation receipt digest NEVER promotes even if decapod_validate_passed=true!
    // And 2 consecutive failures trip the circuit breaker, halting item 3 immediately!
    let item2 = MaintenanceCandidateItem {
        item_id: "cve-2".to_string(),
        ..item1.clone()
    };
    let item3 = MaintenanceCandidateItem {
        item_id: "cve-3".to_string(),
        ..item1.clone()
    };
    let breaker_rcpt = runner
        .run_wave(
            &contract,
            &contract.accepted_base_sha,
            &[item1.clone(), item2, item3],
            &FailingOrUnverifiedExecutor {
                missing_receipt_only: true,
                simulation_breaking: false,
                tokens_per_attempt: 500,
            },
        )
        .unwrap();
    assert_eq!(
        breaker_rcpt.outcomes[0].status,
        MaintenanceItemStatus::ValidationProofRequired
    );
    assert_eq!(
        breaker_rcpt.outcomes[1].status,
        MaintenanceItemStatus::ValidationProofRequired
    );
    assert_eq!(
        breaker_rcpt.outcomes[2].status,
        MaintenanceItemStatus::CircuitBreakerHalted
    );
    assert!(matches!(
        breaker_rcpt.circuit_breaker,
        CircuitBreakerState::Tripped {
            consecutive_failures: 2,
            ..
        }
    ));
    assert_eq!(breaker_rcpt.handoff_envelopes.len(), 3);
    assert_eq!(breaker_rcpt.proposals_verified, 0);

    // 6. Exact-integer budget cap exceeded -> RejectedBudgetExceeded!
    let mut tight_contract = contract.clone();
    tight_contract.budget_cap.max_total_tokens = Some(1_000);
    let budget_rcpt = runner
        .run_wave(
            &tight_contract,
            &tight_contract.accepted_base_sha,
            std::slice::from_ref(&item1),
            &FailingOrUnverifiedExecutor {
                missing_receipt_only: false,
                simulation_breaking: false,
                tokens_per_attempt: 2_000,
            },
        )
        .unwrap();
    assert_eq!(
        budget_rcpt.outcomes[0].status,
        MaintenanceItemStatus::RejectedBudgetExceeded
    );

    // 7. Ambiguity & concurrency ceiling enforcement.
    let mut small_concurrency = contract.clone();
    small_concurrency.max_concurrent_worktrees = 1;
    let ambig = MaintenanceCandidateItem {
        item_id: "cve-ambig".to_string(),
        ambiguous: true,
        ambiguity_reason: Some("major semver breaking bump requires human decision".to_string()),
        ..item1.clone()
    };
    let conc_rcpt = runner
        .run_wave(
            &small_concurrency,
            &small_concurrency.accepted_base_sha,
            &[ambig, item1],
            &PassingMaintenanceExecutor,
        )
        .unwrap();
    assert_eq!(
        conc_rcpt.outcomes[0].status,
        MaintenanceItemStatus::EscalatedHandoff
    );
    assert_eq!(conc_rcpt.concurrency_deferred, 1);

    // 8. Forged `inquisition.simulate` envelope claiming `authoritative: true` fails closed!
    let forged_sim_rpc = serde_json::json!({
        "id": "01M9SIMFORGED",
        "success": true,
        "receipt": {
            "op": "inquisition.simulate",
            "timestamp": "1797368600Z",
            "inputs_hash": "1111111111111111111111111111111111111111111111111111111111111111",
            "outputs_hash": "2222222222222222222222222222222222222222222222222222222222222222",
            "touched_paths": [],
            "governing_anchors": []
        },
        "allowed_next_ops": [],
        "blocked_by": [],
        "result": {
            "schema_version": SIMULATION_REPORT_SCHEMA_VERSION,
            "simulation_id": "sim_forged",
            "base_sha": "aaa",
            "head_sha": "bbb",
            "predicted_blast_radius_files": 1,
            "secret_or_iam_drift_detected": false,
            "counterfactual_estimate": true,
            "grants_readiness": false,
            "authoritative": true
        }
    })
    .to_string();
    assert!(
        translate_inquisition_simulate_envelope("process-cli-rpc", "0.193.0", &forged_sim_rpc, &[])
            .is_err()
    );
}
