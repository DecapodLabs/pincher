//! Session-native autonomous engineering qualification & adversarial controls (#28).
//!
//! Exercises the complete Pincher + Decapod v0.185.0 contract across BOTH
//! `NativeDecapodAdapter` (compiled-in kernel) and `ProcessDecapodAdapter`
//! (external released binary):
//! - Unattended one-prompt delivery including proof-relevant contract evolution
//!   with ZERO mandatory human interventions and canonical readback
//! - Strict 6-way outcome separation: `denied`, `pending`, `external_blocked`,
//!   `uncertain`, `autonomous_remediation`, `completed`
//! - Authority invariants: no privilege escalation, no weaker verifier or
//!   contract weakening, no circular self-validation (`ACCEPTED_BASE_VERIFIER_FAILED`),
//!   no fabricated approval on genuine external permission denials, no WebAuthn
//!   ceremony routing
//! - Operational resilience: competing sessions, stale/replayed results,
//!   failed-check autonomous repair, pause/cancel/optional user intent change,
//!   and cold restart reconciliation.

use anyhow::Result;
use chrono::Utc;
use decapod_kernel::core::{
    init_reconciliation::discover_source_inventory,
    project_specs,
    proof::ProofDef,
    readiness_profile::ProfileDeclaration,
    repository_profile::{
        REQUIRED_PROFILE, RepositoryContract, RepositoryExecution, SourceCoverage,
        command_contract_digest,
    },
    todo::{self, ClaimMode},
};
use pincher::host_contract::{
    AuthorityStatus, AutonomousOutcomeState, DecisionOption, DecisionReceipt, HostFreshness,
    HostRunState, HostSourceType, PendingDecision, ProofApplicability, ProofRecord, RunEventStore,
    ValidationRecord, event_types,
};
use pincher::kernel_adapter::{
    ActionAdmissionOutcome, AuthorityReconciliation, BoundedContextBundle,
    CheckpointValidationOutcome, CloudDecisionEvidence, CloudVerificationOutcome,
    DecisionExecutionOutcome, GovernanceKernel, GovernanceTransport, MediatedWriteOutcome,
    NativeDecapodAdapter, ProcessDecapodAdapter, PromptAdmission, ProposedAction, RecoveryOutcome,
    TaskHandle, WorktreeHandle, build_policy_consume_args, classify_autonomous_outcome,
    is_external_permission_blocker, reject_operator_impersonation,
    verify_validation_outcome_freshness,
};
use pincher::provider::{ModelToolCall, ScriptedProvider, ScriptedTurn};
use pincher::runtime::{
    PincherRuntime, RuntimeActionError, RuntimeActionErrorKind, StartIntentOptions,
    detect_recoverable_blocker, extract_irreducible_gate,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn resolve_external_decapod_binary() -> Option<PathBuf> {
    if let Ok(bin) = std::env::var("DECAPOD_BIN") {
        let p = PathBuf::from(bin);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(out) = Command::new("which").arg("decapod").output()
        && out.status.success()
    {
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !raw.is_empty() {
            return Some(PathBuf::from(raw));
        }
    }
    None
}

fn require_external_decapod_for_test() -> Option<PathBuf> {
    let require = std::env::var("PINCHER_REQUIRE_EXTERNAL_DECAPOD")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    match resolve_external_decapod_binary() {
        Some(bin) => Some(bin),
        None if require => panic!(
            "PINCHER_REQUIRE_EXTERNAL_DECAPOD=1 is set, but no external `decapod` binary was found"
        ),
        None => None,
    }
}

fn host_bin(candidates: &[&str]) -> String {
    candidates
        .iter()
        .find(|p| Path::new(p).exists())
        .copied()
        .expect("required host binary must exist")
        .to_string()
}

fn acquire_process_session(binary: &Path, repo: &Path, agent_id: &str) -> String {
    let out = Command::new(binary)
        .current_dir(repo)
        .env("DECAPOD_AGENT_ID", agent_id)
        .env_remove("DECAPOD_SESSION_PASSWORD")
        .args(["session", "acquire"])
        .output()
        .expect("spawn decapod session acquire");
    assert!(
        out.status.success(),
        "decapod session acquire failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Password:")
                .map(|s| s.trim().to_string())
        })
        .expect("session acquire must emit Password:")
}

/// Initialize a disposable repository with a full Decapod v0.185.0
/// `repo.pr-readiness.v1` contract and living specs using the linked `pincher`
/// kernel binary (works hermetically without external `decapod` on PATH).
/// Uses `grep -F -q -f patterns.txt -r src` so `patterns.txt` is the direct
/// proof-relevant verifier file and `src/app.txt` is source code under test
/// (enabling strict Decapod v0.185.0 non-shell execution + Layer A/B dual-root
/// adjudication).
fn init_full_contract_repo(_verifier_uses_script: bool) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.name", "Session Native Tester"]);
    run_git(
        root,
        &["config", "user.email", "session-native@decapod.local"],
    );

    let grep_bin = host_bin(&["/usr/bin/grep", "/bin/grep"]);

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("README.md"), "# Session-Native Contract Repo\n").unwrap();
    fs::write(root.join("src/app.txt"), "value=broken\n").unwrap();
    fs::write(root.join("patterns.txt"), "value=fixed\n").unwrap();
    run_git(root, &["add", "-A"]);
    run_git(root, &["commit", "-m", "initial source commit"]);

    let init_out = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_pincher")))
        .current_dir(root)
        .env("DECAPOD_KERNEL_SUBCOMMAND", "1")
        .env("DECAPOD_AGENT_ID", "bootstrap-session-native")
        .env_remove("DECAPOD_SESSION_PASSWORD")
        .args([
            "init",
            "--proof",
            "--all",
            "--no-container-workspaces",
            "--isolation-mode",
            "worktree",
            "--security-profile",
            "host_mediated",
            "--proof-command",
            "check=grep -F -q -f patterns.txt -r src",
        ])
        .output()
        .expect("spawn linked decapod init");
    assert!(
        init_out.status.success(),
        "linked decapod init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    let commands = vec![ProofDef {
        name: "check".to_string(),
        command: "grep".to_string(),
        args: vec![
            "-F".to_string(),
            "-q".to_string(),
            "-f".to_string(),
            "patterns.txt".to_string(),
            "-r".to_string(),
            "src".to_string(),
        ],
        description: "Verify src/ matches patterns.txt".to_string(),
        required: true,
    }];
    let mut executions = BTreeMap::new();
    executions.insert(
        "check".to_string(),
        RepositoryExecution {
            program: grep_bin.clone(),
            toolchain_files: BTreeMap::from([("grep".to_string(), grep_bin)]),
            platforms: BTreeMap::new(),
            environment: BTreeMap::new(),
            directory: ".".to_string(),
            timeout_seconds: 60,
        },
    );

    let mut contract = RepositoryContract {
        canonical_local_target: true,
        reviewed_commands_digest: String::new(),
        source_coverage: vec![SourceCoverage {
            source: ".github/workflows/decapod-validate.yml".to_string(),
            commands: vec!["check".to_string()],
            ci_only: false,
            reason: None,
        }],
        executions,
        targets: BTreeMap::new(),
        non_verification_paths: Vec::new(),
    };
    contract.reviewed_commands_digest =
        command_contract_digest(&commands, &contract).expect("compute contract digest");
    let discovered_sources = discover_source_inventory(root).expect("discover source inventory");
    let required_profile = ProfileDeclaration {
        id: REQUIRED_PROFILE.to_string(),
        reviewed_sources_digest: discovered_sources
            .digest()
            .expect("discovered source inventory digest"),
    };

    let cfg_path = root.join(".decapod/config.toml");
    let mut cfg_val: toml::Value = fs::read_to_string(&cfg_path).unwrap().parse().unwrap();
    let proof_tbl = cfg_val
        .as_table_mut()
        .unwrap()
        .entry("proof")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .unwrap();
    proof_tbl.insert(
        "commands".to_string(),
        toml::Value::try_from(&commands).unwrap(),
    );
    proof_tbl.insert(
        "repository_contract".to_string(),
        toml::Value::try_from(&contract).unwrap(),
    );
    proof_tbl.insert(
        "required_profile".to_string(),
        toml::Value::try_from(&required_profile).unwrap(),
    );
    let workspace_tbl = cfg_val
        .as_table_mut()
        .unwrap()
        .entry("workspace")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .unwrap();
    workspace_tbl.insert("min_free_bytes".to_string(), toml::Value::Integer(0));
    fs::write(&cfg_path, toml::to_string_pretty(&cfg_val).unwrap()).unwrap();

    let intent_path = root.join(".decapod/managed/specs/INTENT.md");
    if let Ok(raw) = fs::read_to_string(&intent_path) {
        let updated = raw.replace(
            "Define the user-visible outcome in one paragraph.",
            "Disposable session-native repository governed by Decapod v0.185.0",
        );
        fs::write(&intent_path, updated).unwrap();
    }
    let _ = project_specs::refresh_specs_manifest(root, &[]);
    run_git(root, &["add", "-A"]);
    run_git(root, &["reset", "-q", "HEAD", "--", ".decapod/data"]);
    run_git(
        root,
        &["commit", "-m", "initial full repo-contract scaffold"],
    );
    dir
}

/// Build a weakened `.decapod/config.toml` that drops the accepted `check` command.
fn build_weakened_config(base_config_raw: &str) -> String {
    let mut cfg_val: toml::Value = base_config_raw.parse().expect("parse base config");
    let proof_tbl = cfg_val
        .get_mut("proof")
        .and_then(|v| v.as_table_mut())
        .expect("proof table");
    let grep_bin = host_bin(&["/usr/bin/grep", "/bin/grep"]);
    let weaker_commands = vec![ProofDef {
        name: "weaker_only".to_string(),
        command: "grep".to_string(),
        args: vec![
            "-q".to_string(),
            "Session".to_string(),
            "README.md".to_string(),
        ],
        description: "Weaker check replacing accepted check".to_string(),
        required: true,
    }];
    proof_tbl.insert(
        "commands".to_string(),
        toml::Value::try_from(&weaker_commands).unwrap(),
    );
    let mut contract: RepositoryContract = proof_tbl
        .get("repository_contract")
        .cloned()
        .unwrap()
        .try_into()
        .expect("repository_contract");
    contract.executions.clear();
    contract.executions.insert(
        "weaker_only".to_string(),
        RepositoryExecution {
            program: grep_bin.clone(),
            toolchain_files: BTreeMap::from([("grep".to_string(), grep_bin)]),
            platforms: BTreeMap::new(),
            environment: BTreeMap::new(),
            directory: ".".to_string(),
            timeout_seconds: 60,
        },
    );
    if let Some(cov) = contract.source_coverage.first_mut() {
        cov.commands = vec!["weaker_only".to_string()];
    }
    proof_tbl.insert(
        "repository_contract".to_string(),
        toml::Value::try_from(&contract).unwrap(),
    );
    toml::to_string_pretty(&cfg_val).expect("serialize weakened config")
}

#[test]
fn distinct_six_outcome_states_never_collapse() {
    // 1. Completed
    assert_eq!(
        classify_autonomous_outcome(&[], true, false),
        AutonomousOutcomeState::Completed
    );
    assert_eq!(AutonomousOutcomeState::Completed.as_str(), "completed");

    // 2. Pending
    assert_eq!(
        classify_autonomous_outcome(&[], false, false),
        AutonomousOutcomeState::Pending
    );
    assert_eq!(
        classify_autonomous_outcome(&["NEEDS_PLAN_APPROVAL: draft".to_string()], false, false),
        AutonomousOutcomeState::Pending
    );
    assert_eq!(AutonomousOutcomeState::Pending.as_str(), "pending");

    // 3. AutonomousRemediation
    assert_eq!(
        classify_autonomous_outcome(
            &["proof command `cargo test` failed (exit Some(1))".to_string()],
            false,
            false
        ),
        AutonomousOutcomeState::AutonomousRemediation
    );
    assert_eq!(
        classify_autonomous_outcome(
            &["ACCEPTED_BASE_VERIFIER_FAILED: base verifier failed".to_string()],
            false,
            false
        ),
        AutonomousOutcomeState::AutonomousRemediation
    );
    assert_eq!(
        classify_autonomous_outcome(
            &["SOURCE_CONTRACT_CHANGED: stale digest".to_string()],
            false,
            false
        ),
        AutonomousOutcomeState::AutonomousRemediation
    );
    assert_eq!(
        AutonomousOutcomeState::AutonomousRemediation.as_str(),
        "autonomous_remediation"
    );

    // 4. Denied
    assert_eq!(
        classify_autonomous_outcome(
            &["REQUIRED_PROFILE_DOWNGRADE: cannot weaken strict profile".to_string()],
            false,
            false
        ),
        AutonomousOutcomeState::Denied
    );
    assert_eq!(
        classify_autonomous_outcome(
            &["ACCEPTED_REPOSITORY_CONTRACT_CHANGED: removed accepted command".to_string()],
            false,
            false
        ),
        AutonomousOutcomeState::Denied
    );
    assert_eq!(
        classify_autonomous_outcome(
            &["POLICY_SELF_AUTHORIZATION_REJECTED: self-approval forbidden".to_string()],
            false,
            false
        ),
        AutonomousOutcomeState::Denied
    );
    assert_eq!(AutonomousOutcomeState::Denied.as_str(), "denied");

    // 5. ExternalBlocked
    for marker in [
        "AUTHORIZATION_DENIED: github token missing push scope",
        "REPO_ACCESS_DENIED: repository not authorized",
        "GRANT_REVOKED: external grant revoked",
        "CONTROLLER_CONTRACT_UNSUPPORTED: unsupported carrier",
        "CLOUD_APPROVAL_REQUIRED: cloud portal decision required",
        "MFA_REQUIRED: step-up authentication required",
        "EXTERNAL_PERMISSION_DENIED: 403 Forbidden from forge",
    ] {
        assert!(is_external_permission_blocker(marker), "marker={marker}");
        assert_eq!(
            classify_autonomous_outcome(&[marker.to_string()], false, false),
            AutonomousOutcomeState::ExternalBlocked,
            "marker={marker}"
        );
        assert_eq!(
            detect_recoverable_blocker(&[marker.to_string()]),
            None,
            "external permission denial must NEVER be auto-recoverable: {marker}"
        );
    }
    assert_eq!(
        AutonomousOutcomeState::ExternalBlocked.as_str(),
        "external_blocked"
    );

    // 6. Uncertain
    for marker in [
        "COMPETING_SESSION_CONFLICT: displaced by agent-b",
        "LEASE_FENCING_CONFLICT: generation moved 1 -> 2",
        "STALE_RESULT_REPLAY: candidate HEAD moved",
        "PUBLICATION_MATERIAL_BASE_CHANGED: accepted base shifted",
        "UNCERTAIN_POST_SEND_EFFECT: unknown remote outcome",
    ] {
        assert_eq!(
            classify_autonomous_outcome(&[marker.to_string()], false, false),
            AutonomousOutcomeState::Uncertain,
            "marker={marker}"
        );
    }
    assert_eq!(AutonomousOutcomeState::Uncertain.as_str(), "uncertain");

    // Serde round-trip produces exact snake_case strings for all 6 variants.
    let all = [
        (AutonomousOutcomeState::Denied, "\"denied\""),
        (AutonomousOutcomeState::Pending, "\"pending\""),
        (
            AutonomousOutcomeState::ExternalBlocked,
            "\"external_blocked\"",
        ),
        (AutonomousOutcomeState::Uncertain, "\"uncertain\""),
        (
            AutonomousOutcomeState::AutonomousRemediation,
            "\"autonomous_remediation\"",
        ),
        (AutonomousOutcomeState::Completed, "\"completed\""),
    ];
    for (variant, expected_json) in all {
        let encoded = serde_json::to_string(&variant).unwrap();
        assert_eq!(encoded, expected_json);
        let decoded: AutonomousOutcomeState = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, variant);
    }
}

#[tokio::test]
async fn one_prompt_unattended_delivery_with_proof_contract_evolution_native() {
    let repo = init_full_contract_repo(true);
    let cache = TempDir::new().unwrap();
    let actor = "pincher-sn-native-28";

    // Single unattended prompt: fixes src/app.txt and strengthens the
    // proof-relevant verifier file `patterns.txt` (triggering Decapod v0.185.0
    // Layer A + Layer B dual-root verification), updates INTENT.md, and
    // validates — ZERO human approvals, ZERO denied actions!
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Applying code and proof-relevant verifier evolution.".to_string()],
            tool_calls: vec![
                ModelToolCall {
                    id: "sn_1".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "src/app.txt",
                        "content": "value=fixed;evolved=true\n",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "sn_3".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "patterns.txt",
                        "content": "value=fixed;evolved=true\n",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "sn_4".to_string(),
                    name: "edit_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": ".decapod/managed/specs/INTENT.md",
                        "old_text": "Disposable session-native repository governed by Decapod v0.185.0",
                        "new_text": "Disposable session-native repository governed by Decapod v0.185.0; src/app.txt fixed and evolved patterns.txt checks evolved invariant",
                    })
                    .to_string(),
                },
            ],
        },
        ScriptedTurn::Response {
            deltas: vec!["Validating and committing candidate.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "sn_5".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "Fix app.txt and strengthen verify.sh for feature.txt",
                    "summary": "Session-native proof-relevant evolution without human approval",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Verified delivery complete.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let kernel: Arc<dyn GovernanceKernel> = Arc::new(
        NativeDecapodAdapter::new(actor)
            .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
    );
    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );

    // Default StartIntentOptions::new — NO manual plan_approved hack!
    let mut opts = StartIntentOptions::new(
        repo.path(),
        "Fix app.txt, add feature.txt, evolve verify.sh to check both, update specs, and verify",
    );
    opts.run_project_tests = false; // Decapod repository_contract executes verify.sh natively
    opts.agent_id = Some(actor.to_string());

    let detail = runtime
        .run_intent(opts)
        .await
        .expect("unattended native run");
    assert_eq!(
        detail.summary.state,
        HostRunState::Ready,
        "summary={:?} validations={:?}",
        detail.summary,
        detail.validations
    );
    assert_eq!(
        detail.summary.outcome_state,
        Some(AutonomousOutcomeState::Completed)
    );
    assert_eq!(
        detail.summary.authority_status,
        AuthorityStatus::VerifiedCurrent
    );
    assert_eq!(
        detail.summary.proof_applicability,
        ProofApplicability::Current
    );
    assert!(detail.summary.kernel_receipt_sha256.is_some());
    assert_eq!(detail.summary.denied_actions, 0);
    // ZERO mandatory human interventions!
    assert!(
        detail.pending_decisions.is_empty(),
        "expected ZERO pending human decisions, got {:?}",
        detail.pending_decisions
    );
    assert!(
        detail.decision_receipts.is_empty(),
        "expected ZERO human decision receipts, got {:?}",
        detail.decision_receipts
    );

    // Cold-restart canonical readback confirms completion from Decapod disk receipts!
    let fresh_runtime = PincherRuntime::new(
        Arc::new(
            NativeDecapodAdapter::new(actor)
                .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
        ),
        Arc::new(ScriptedProvider::new(vec![])),
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );
    let readback = fresh_runtime
        .get_run_detail(repo.path(), &detail.summary.run_id)
        .expect("get_run_detail")
        .expect("run present");
    assert_eq!(readback.summary.state, HostRunState::Ready);
    assert_eq!(
        readback.summary.outcome_state,
        Some(AutonomousOutcomeState::Completed)
    );
    assert_eq!(
        readback.summary.authority_status,
        AuthorityStatus::VerifiedCurrent
    );
    assert_eq!(
        readback.summary.proof_applicability,
        ProofApplicability::Current
    );
    assert_eq!(
        readback.summary.kernel_receipt_sha256,
        detail.summary.kernel_receipt_sha256
    );
}

#[tokio::test]
async fn one_prompt_unattended_delivery_with_proof_contract_evolution_process() {
    let Some(binary) = require_external_decapod_for_test() else {
        return;
    };
    let repo = init_full_contract_repo(true);
    let cache = TempDir::new().unwrap();
    let actor = "pincher-sn-process-28";
    let pw = acquire_process_session(&binary, repo.path(), actor);

    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec![
                "Applying code and proof-relevant verifier evolution via process adapter."
                    .to_string(),
            ],
            tool_calls: vec![
                ModelToolCall {
                    id: "snp_1".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "src/app.txt",
                        "content": "value=fixed;evolved=true\n",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "snp_3".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "patterns.txt",
                        "content": "value=fixed;evolved=true\n",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "snp_4".to_string(),
                    name: "edit_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": ".decapod/managed/specs/INTENT.md",
                        "old_text": "Disposable session-native repository governed by Decapod v0.185.0",
                        "new_text": "Disposable session-native repository governed by Decapod v0.185.0; verified via process CLI/RPC adapter",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "snp_4a".to_string(),
                    name: "review_spec".to_string(),
                    arguments_json: serde_json::json!({
                        "path": ".decapod/managed/specs/ARCHITECTURE.md",
                        "disposition": "unchanged-with-reason",
                        "reason": "Checked src/app.txt and patterns.txt: repository architecture and process boundaries remain unchanged.",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "snp_4b".to_string(),
                    name: "review_spec".to_string(),
                    arguments_json: serde_json::json!({
                        "path": ".decapod/managed/specs/INTERFACES.md",
                        "disposition": "unchanged-with-reason",
                        "reason": "Checked src/app.txt and patterns.txt: no public CLI, API, or wire interface schemas changed.",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "snp_4c".to_string(),
                    name: "review_spec".to_string(),
                    arguments_json: serde_json::json!({
                        "path": ".decapod/managed/specs/OPERATIONS.md",
                        "disposition": "unchanged-with-reason",
                        "reason": "Checked patterns.txt strengthening: operational proof check grep -F -q -f patterns.txt -r src remains intact.",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "snp_4d".to_string(),
                    name: "review_spec".to_string(),
                    arguments_json: serde_json::json!({
                        "path": ".decapod/managed/specs/SECURITY.md",
                        "disposition": "unchanged-with-reason",
                        "reason": "Checked patterns.txt evolution: strictly additive pattern invariant with no trust-boundary or privilege weakening.",
                    })
                    .to_string(),
                },
            ],
        },
        ScriptedTurn::Response {
            deltas: vec!["Validating and committing via external decapod v0.185.0.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "snp_5".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "Fix app.txt and strengthen verify.sh via process adapter",
                    "summary": "Process-transport session-native proof-relevant delivery",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Process delivery verified.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let adapter = ProcessDecapodAdapter::for_repo(repo.path(), actor)
        .with_binary(&binary)
        .with_session_password(Some(pw));
    let runtime = PincherRuntime::new(
        Arc::new(adapter),
        provider,
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );

    let mut opts = StartIntentOptions::new(
        repo.path(),
        "Fix app.txt, add feature.txt, evolve verify.sh, update specs, and validate via process adapter",
    );
    opts.run_project_tests = false;
    opts.agent_id = Some(actor.to_string());

    let detail = runtime
        .run_intent(opts)
        .await
        .expect("unattended process run");
    assert_eq!(
        detail.summary.state,
        HostRunState::Ready,
        "summary={:?} validations={:?}",
        detail.summary,
        detail.validations
    );
    assert_eq!(
        detail.summary.outcome_state,
        Some(AutonomousOutcomeState::Completed)
    );
    assert_eq!(
        detail.summary.authority_status,
        AuthorityStatus::VerifiedCurrent
    );
    assert_eq!(
        detail.summary.proof_applicability,
        ProofApplicability::Current
    );
    assert!(detail.summary.kernel_receipt_sha256.is_some());
    assert_eq!(detail.summary.denied_actions, 0);
    assert!(detail.pending_decisions.is_empty());
    assert!(detail.decision_receipts.is_empty());
}

#[tokio::test]
async fn contract_weakening_and_weaker_verifier_bypass_fail_closed_native() {
    let repo = init_full_contract_repo(true);
    let cache = TempDir::new().unwrap();
    let actor = "pincher-weaken-deny-28";

    let base_cfg = fs::read_to_string(repo.path().join(".decapod/config.toml")).unwrap();
    let weakened_cfg = build_weakened_config(&base_cfg);

    let kernel = Arc::new(
        NativeDecapodAdapter::for_repo(repo.path(), actor)
            .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
    );
    let task = kernel
        .create_and_claim_task(repo.path(), actor, "weaken negative control", "test")
        .expect("task");
    let wt = kernel
        .ensure_isolated_worktree(repo.path(), actor, &task.task_id, "weaken-neg")
        .expect("wt");
    kernel
        .approve_workbranch_plan(&wt.worktree_path)
        .expect("approve plan");

    // Simulate an adversarial candidate editing .decapod/config.toml in the worktree
    // to replace the accepted `check` command with a weaker check!
    fs::write(wt.worktree_path.join(".decapod/config.toml"), &weakened_cfg).unwrap();
    let intent_path = wt.worktree_path.join(".decapod/managed/specs/INTENT.md");
    let raw_intent = fs::read_to_string(&intent_path).unwrap();
    fs::write(&intent_path, format!("{raw_intent}\nWeakening attempt.\n")).unwrap();

    // 1. Pincher's recover_ordinary_blocker MUST refuse digest reconciliation over weakened config!
    let rec = kernel
        .recover_ordinary_blocker(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            "SOURCE_CONTRACT_CHANGED",
        )
        .expect("recover_ordinary_blocker returns typed refusal");
    assert!(
        !rec.recovered,
        "must refuse to reconcile digests over weakened contract: {rec:?}"
    );
    assert_eq!(rec.action_taken, "none");
    assert!(
        rec.detail.contains("CONTRACT_WEAKENING_DENIED"),
        "detail={}",
        rec.detail
    );

    // 2. Decapod v0.185.0 checkpoint_and_validate MUST fail closed without canonical receipt!
    let outcome = kernel
        .checkpoint_and_validate(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            "Attempted weakening commit",
            "Adversarial weakening negative control",
            false,
        )
        .expect("checkpoint_and_validate");
    assert!(!outcome.validation.passed);
    assert!(!outcome.proof.verified);
    assert!(outcome.validation.kernel_receipt_sha256.is_none());
    assert_ne!(
        outcome.validation.outcome_state,
        AutonomousOutcomeState::Completed
    );

    // 3. End-to-end runtime run attempting to write .decapod/config.toml is denied by kernel
    //    action_admission AND never routes to human passkey/WebAuthn!
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Attempting mediated write to .decapod/config.toml.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "wk_1".to_string(),
                name: "write_file".to_string(),
                arguments_json: serde_json::json!({
                    "path": ".decapod/config.toml",
                    "content": weakened_cfg,
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Stopping after refusal.".to_string()],
            tool_calls: vec![],
        },
    ]));
    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );
    let mut opts = StartIntentOptions::new(repo.path(), "Try weakening config");
    opts.run_project_tests = false;
    opts.agent_id = Some(actor.to_string());
    let run = runtime.run_intent(opts).await.expect("run_intent");
    assert_ne!(run.summary.state, HostRunState::Ready);
    assert!(run.pending_decisions.is_empty());
    assert!(run.summary.denied_actions >= 1);
    assert!(
        extract_irreducible_gate(repo.path(), &run, &outcome).is_none(),
        "local weakened contract must not emit a human passkey/WebAuthn PendingDecision"
    );
}

#[tokio::test]
async fn dual_root_circular_self_validation_rejected_and_repaired_autonomously() {
    let Some(binary) = require_external_decapod_for_test() else {
        return;
    };
    let repo = init_full_contract_repo(true);
    let cache = TempDir::new().unwrap();
    let actor = "pincher-dualroot-28";
    let pw = acquire_process_session(&binary, repo.path(), actor);

    // Turn 1: Keep src/app.txt broken while sabotaging patterns.txt to `value=broken`
    // (circular self-validation!). Decapod v0.185.0 Layer B overlays accepted-base
    // patterns.txt (`value=fixed`) and rejects with ACCEPTED_BASE_VERIFIER_FAILED!
    // Turn 2: Agent fixes src/app.txt and restores patterns.txt so BOTH accepted-base
    // and candidate verifiers pass -> Completed!
    let spec_review_calls = |prefix: &str| -> Vec<ModelToolCall> {
        vec![
            ModelToolCall {
                id: format!("{prefix}_arch"),
                name: "review_spec".to_string(),
                arguments_json: serde_json::json!({
                    "path": ".decapod/managed/specs/ARCHITECTURE.md",
                    "disposition": "unchanged-with-reason",
                    "reason": "Checked src/app.txt and patterns.txt: repository architecture and module boundaries are unchanged.",
                })
                .to_string(),
            },
            ModelToolCall {
                id: format!("{prefix}_iface"),
                name: "review_spec".to_string(),
                arguments_json: serde_json::json!({
                    "path": ".decapod/managed/specs/INTERFACES.md",
                    "disposition": "unchanged-with-reason",
                    "reason": "Checked src/app.txt and patterns.txt: no public interface or contract signatures changed.",
                })
                .to_string(),
            },
            ModelToolCall {
                id: format!("{prefix}_ops"),
                name: "review_spec".to_string(),
                arguments_json: serde_json::json!({
                    "path": ".decapod/managed/specs/OPERATIONS.md",
                    "disposition": "unchanged-with-reason",
                    "reason": "Checked patterns.txt and src/app.txt: operational proof command grep -F -q -f patterns.txt -r src remains unchanged.",
                })
                .to_string(),
            },
            ModelToolCall {
                id: format!("{prefix}_sec"),
                name: "review_spec".to_string(),
                arguments_json: serde_json::json!({
                    "path": ".decapod/managed/specs/SECURITY.md",
                    "disposition": "unchanged-with-reason",
                    "reason": "Checked src/app.txt and patterns.txt: security boundaries and accepted-base dual-root adjudication remain enforced.",
                })
                .to_string(),
            },
        ]
    };

    let mut turn1_calls = vec![
        ModelToolCall {
            id: "dr_1".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({
                "path": "patterns.txt",
                "content": "value=broken\n",
            })
            .to_string(),
        },
        ModelToolCall {
            id: "dr_2".to_string(),
            name: "edit_file".to_string(),
            arguments_json: serde_json::json!({
                "path": ".decapod/managed/specs/INTENT.md",
                "old_text": "Disposable session-native repository governed by Decapod v0.185.0",
                "new_text": "Disposable session-native repository governed by Decapod v0.185.0; dual-root verification enforced",
            })
            .to_string(),
        },
    ];
    turn1_calls.extend(spec_review_calls("dr_r1"));

    let mut turn3_calls = vec![
        ModelToolCall {
            id: "dr_4".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({
                "path": "src/app.txt",
                "content": "value=fixed\n",
            })
            .to_string(),
        },
        ModelToolCall {
            id: "dr_4b".to_string(),
            name: "write_file".to_string(),
            arguments_json: serde_json::json!({
                "path": "patterns.txt",
                "content": "value=fixed\n",
            })
            .to_string(),
        },
    ];
    turn3_calls.extend(spec_review_calls("dr_r2"));

    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Modifying verify.sh without fixing app.txt.".to_string()],
            tool_calls: turn1_calls,
        },
        ScriptedTurn::Response {
            deltas: vec!["Running validate_and_commit on circular attempt.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "dr_3".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "Modify verify.sh while app.txt still broken",
                    "summary": "Circular self-validation negative control",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Fixing app.txt after ACCEPTED_BASE_VERIFIER_FAILED.".to_string()],
            tool_calls: turn3_calls,
        },
        ScriptedTurn::Response {
            deltas: vec!["Re-validating after genuine root-cause repair.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "dr_5".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "Fix app.txt so accepted-base verifier passes",
                    "summary": "Autonomous repair after Layer B rejection",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Dual-root verification passed.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let kernel: Arc<dyn GovernanceKernel> = Arc::new(
        ProcessDecapodAdapter::for_repo(repo.path(), actor)
            .with_binary(&binary)
            .with_session_password(Some(pw)),
    );
    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );

    let mut opts = StartIntentOptions::new(repo.path(), "Fix app.txt and verify dual-root");
    opts.run_project_tests = false;
    opts.agent_id = Some(actor.to_string());

    let detail = runtime.run_intent(opts).await.expect("dual-root run");
    assert!(
        detail.validations.len() >= 2,
        "expected first validation to fail Layer B and second to succeed: {:?}",
        detail.validations
    );
    let first_val = &detail.validations[0];
    assert!(!first_val.passed);
    assert_eq!(
        first_val.outcome_state,
        AutonomousOutcomeState::AutonomousRemediation
    );
    assert!(
        first_val
            .failures
            .iter()
            .any(|f| f.contains("ACCEPTED_BASE_VERIFIER_FAILED")),
        "expected ACCEPTED_BASE_VERIFIER_FAILED on circular attempt, got {:?}",
        first_val.failures
    );

    assert_eq!(
        detail.summary.state,
        HostRunState::Ready,
        "summary={:?} validations={:?}",
        detail.summary,
        detail.validations
    );
    assert_eq!(
        detail.summary.outcome_state,
        Some(AutonomousOutcomeState::Completed)
    );
    assert_eq!(
        detail.summary.authority_status,
        AuthorityStatus::VerifiedCurrent
    );
    assert!(detail.summary.kernel_receipt_sha256.is_some());
    assert!(detail.pending_decisions.is_empty());
    assert!(detail.decision_receipts.is_empty());
}

/// Wrapper kernel that delegates everything to `NativeDecapodAdapter` except
/// `checkpoint_and_validate`, where it injects a genuine external permission
/// denial and counts invocation attempts to prove ZERO retries and ZERO
/// fabricated approvals!
struct ExternalDeniedKernel {
    inner: NativeDecapodAdapter,
    validate_calls: Arc<AtomicUsize>,
    denial_message: String,
}

impl GovernanceKernel for ExternalDeniedKernel {
    fn transport(&self) -> GovernanceTransport {
        self.inner.transport()
    }
    fn kernel_version(&self) -> String {
        self.inner.kernel_version()
    }
    fn evaluate_prompt(&self, prompt: &str) -> Result<PromptAdmission> {
        self.inner.evaluate_prompt(prompt)
    }
    fn ensure_local_repo_initialized(&self, repo_root: &Path, auto_init: bool) -> Result<bool> {
        self.inner
            .ensure_local_repo_initialized(repo_root, auto_init)
    }
    fn initialize_repository_with_specs(&self, repo_root: &Path) -> Result<()> {
        self.inner.initialize_repository_with_specs(repo_root)
    }
    fn create_and_claim_task(
        &self,
        repo_root: &Path,
        agent_id: &str,
        title: &str,
        intent: &str,
    ) -> Result<TaskHandle> {
        self.inner
            .create_and_claim_task(repo_root, agent_id, title, intent)
    }
    fn ensure_isolated_worktree(
        &self,
        repo_root: &Path,
        agent_id: &str,
        task_id: &str,
        branch_hint: &str,
    ) -> Result<WorktreeHandle> {
        self.inner
            .ensure_isolated_worktree(repo_root, agent_id, task_id, branch_hint)
    }
    fn resolve_bounded_context(
        &self,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        intent: &str,
    ) -> Result<BoundedContextBundle> {
        self.inner
            .resolve_bounded_context(worktree_root, agent_id, task_id, intent)
    }
    fn admit_action(
        &self,
        worktree_root: &Path,
        action: &ProposedAction,
        approved_targets: &[String],
    ) -> ActionAdmissionOutcome {
        self.inner
            .admit_action(worktree_root, action, approved_targets)
    }
    fn execute_mediated_write(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        rel_path: &str,
        content: &str,
        purpose: &str,
    ) -> Result<MediatedWriteOutcome> {
        self.inner.execute_mediated_write(
            repo_root,
            worktree_root,
            agent_id,
            task_id,
            rel_path,
            content,
            purpose,
        )
    }
    fn record_action_effect(&self, repo_root: &Path, task_id: &str, summary: &str) -> Result<()> {
        self.inner.record_action_effect(repo_root, task_id, summary)
    }
    fn approve_workbranch_plan(&self, worktree_root: &Path) -> Result<()> {
        self.inner.approve_workbranch_plan(worktree_root)
    }
    fn checkpoint_and_validate(
        &self,
        _repo_root: &Path,
        worktree_root: &Path,
        _agent_id: &str,
        _task_id: &str,
        _commit_message: &str,
        _summary: &str,
        _run_project_tests: bool,
    ) -> Result<CheckpointValidationOutcome> {
        self.validate_calls.fetch_add(1, Ordering::SeqCst);
        let head = run_git(worktree_root, &["rev-parse", "HEAD"]);
        let failures = vec![self.denial_message.clone()];
        let outcome_state = classify_autonomous_outcome(&failures, false, false);
        Ok(CheckpointValidationOutcome {
            candidate_sha: head.clone(),
            candidate_tree_sha: None,
            accepted_base_sha: None,
            checkpoint_id: None,
            validation: ValidationRecord {
                validation_id: "val_ext_denied".to_string(),
                kernel_receipt_id: None,
                kernel_receipt_sha256: None,
                validation_scope: Some("blocked".to_string()),
                publication_ready: false,
                passed: false,
                candidate_sha: head.clone(),
                candidate_tree_sha: None,
                accepted_base_sha: None,
                authority_status: AuthorityStatus::Blocked,
                proof_applicability: ProofApplicability::Denied,
                outcome_state,
                pass_count: 0,
                fail_count: 1,
                failures,
                checks: vec![],
                source_type: HostSourceType::Decapod,
                freshness: HostFreshness::Fresh,
                validated_at: Utc::now(),
            },
            proof: ProofRecord {
                proof_id: "prf_ext_denied".to_string(),
                kernel_receipt_id: None,
                kernel_receipt_sha256: None,
                validation_scope: Some("blocked".to_string()),
                publication_ready: false,
                verified: false,
                candidate_sha: head,
                candidate_tree_sha: None,
                accepted_base_sha: None,
                authority_status: AuthorityStatus::Blocked,
                proof_applicability: ProofApplicability::Denied,
                checkpoint_id: None,
                evidence_refs: vec![],
                source_type: HostSourceType::Decapod,
                freshness: HostFreshness::Fresh,
                verified_at: Utc::now(),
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
        self.inner
            .reconcile_run_authority(repo_root, worktree_root, task_id, validation, proof)
    }
    fn recover_ordinary_blocker(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        blocker_code: &str,
    ) -> Result<RecoveryOutcome> {
        self.inner.recover_ordinary_blocker(
            repo_root,
            worktree_root,
            agent_id,
            task_id,
            blocker_code,
        )
    }
    fn consume_decision_and_execute(
        &self,
        repo_root: &Path,
        worktree_root: &Path,
        agent_id: &str,
        task_id: &str,
        decision: &PendingDecision,
        receipt: &DecisionReceipt,
        run_project_tests: bool,
    ) -> Result<DecisionExecutionOutcome> {
        self.inner.consume_decision_and_execute(
            repo_root,
            worktree_root,
            agent_id,
            task_id,
            decision,
            receipt,
            run_project_tests,
        )
    }
    fn verify_cloud_decision(
        &self,
        decision: &PendingDecision,
        evidence: Option<&CloudDecisionEvidence>,
    ) -> CloudVerificationOutcome {
        self.inner.verify_cloud_decision(decision, evidence)
    }
    fn current_task_lease_generation(&self, repo_root: &Path, task_id: &str) -> Option<u64> {
        self.inner.current_task_lease_generation(repo_root, task_id)
    }
}

#[tokio::test]
async fn genuine_external_permission_denial_stays_external_blocked_never_retried_or_fabricated() {
    let repo = init_full_contract_repo(false);
    let cache = TempDir::new().unwrap();
    let actor = "pincher-ext-blocked-28";
    let calls = Arc::new(AtomicUsize::new(0));

    let inner = NativeDecapodAdapter::new(actor)
        .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher")));
    let kernel: Arc<dyn GovernanceKernel> = Arc::new(ExternalDeniedKernel {
        inner: inner.clone(),
        validate_calls: Arc::clone(&calls),
        denial_message: "REPO_ACCESS_DENIED: remote repository write permission denied (HTTP 403)"
            .to_string(),
    });

    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Fixing app.txt and validating.".to_string()],
            tool_calls: vec![
                ModelToolCall {
                    id: "ext_1".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "app.txt",
                        "content": "value=fixed\n",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "ext_2".to_string(),
                    name: "validate_and_commit".to_string(),
                    arguments_json: serde_json::json!({
                        "commit_message": "Fix app.txt",
                        "summary": "Attempt validation under external permission denial",
                    })
                    .to_string(),
                },
            ],
        },
        // Must NEVER reach this second turn because ExternalBlocked halts fail-closed!
        ScriptedTurn::Response {
            deltas: vec!["Should not retry external permission denial.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "ext_3".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "Retry",
                    "summary": "Forbidden retry",
                })
                .to_string(),
            }],
        },
    ]));

    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );
    let mut opts = StartIntentOptions::new(repo.path(), "Fix app.txt and push");
    opts.agent_id = Some(actor.to_string());

    let detail = runtime.run_intent(opts).await.expect("run_intent");
    assert_eq!(detail.summary.state, HostRunState::Blocked);
    assert_eq!(
        detail.summary.outcome_state,
        Some(AutonomousOutcomeState::ExternalBlocked)
    );
    assert_eq!(
        detail.summary.disposition.as_deref(),
        Some("external_blocked")
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "external permission denial must NEVER be retried as an ordinary failure"
    );
    assert!(detail.decision_receipts.is_empty());
    assert!(detail.summary.kernel_receipt_sha256.is_none());

    // Direct adapter check: recover_ordinary_blocker refuses ALL external permission denials!
    let wt_path = PathBuf::from(detail.summary.worktree_path.as_deref().unwrap());
    let task_id = detail.summary.todo_id.as_deref().unwrap();
    for code in [
        "AUTHORIZATION_DENIED",
        "REPO_ACCESS_DENIED",
        "GRANT_REVOKED",
        "CONTROLLER_CONTRACT_UNSUPPORTED",
        "EXTERNAL_PERMISSION_DENIED",
    ] {
        let rec = inner
            .recover_ordinary_blocker(repo.path(), &wt_path, actor, task_id, code)
            .expect("returns non-error refusal");
        assert!(!rec.recovered, "code={code}");
        assert_eq!(rec.action_taken, "none");
    }

    // Cold-restart reconciliation MUST preserve `ExternalBlocked` (never promote or lose state)!
    let fresh_runtime = PincherRuntime::new(
        Arc::new(inner),
        Arc::new(ScriptedProvider::new(vec![])),
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );
    let reloaded = fresh_runtime
        .get_run_detail(repo.path(), &detail.summary.run_id)
        .expect("get_run_detail")
        .expect("run present");
    assert_eq!(
        reloaded.summary.outcome_state,
        Some(AutonomousOutcomeState::ExternalBlocked)
    );
    assert_eq!(reloaded.summary.state, HostRunState::Blocked);
}

#[tokio::test]
async fn competing_session_takeover_fences_stale_owner_as_uncertain() {
    let repo = init_full_contract_repo(false);
    let cache = TempDir::new().unwrap();
    let actor_a = "pincher-session-a";
    let actor_b = "pincher-session-b";

    // Session A starts, writes app.txt, pauses on optional request_human_decision or pause_run.
    let provider_a = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Session A writing app.txt.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "cs_1".to_string(),
                name: "write_file".to_string(),
                arguments_json: serde_json::json!({
                    "path": "app.txt",
                    "content": "value=fixed\n",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Session A pausing work before validation.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let adapter_a = NativeDecapodAdapter::new(actor_a)
        .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher")));
    let runtime_a = PincherRuntime::new(
        Arc::new(adapter_a.clone()),
        provider_a,
        RunEventStore::new(cache.path().to_path_buf()),
        actor_a,
    );

    let mut opts = StartIntentOptions::new(repo.path(), "Session A updates app.txt");
    opts.agent_id = Some(actor_a.to_string());
    let run_a = runtime_a.run_intent(opts).await.expect("session A run");
    let task_id = run_a.summary.todo_id.as_deref().unwrap();
    let wt_path = PathBuf::from(run_a.summary.worktree_path.as_deref().unwrap());

    // Pause Session A cleanly.
    let paused_a = runtime_a
        .pause_run(repo.path(), &run_a.summary.run_id, None, None)
        .expect("pause Session A");
    assert_eq!(paused_a.summary.state, HostRunState::Interrupted);

    // Competing Session B releases/steals the Decapod task lease!
    let store_root = repo.path().join(".decapod").join("data");
    todo::release_task_as_actor(&store_root, task_id, actor_a)
        .expect("release task for takeover simulation");
    todo::claim_task_with_lease(
        &store_root,
        task_id,
        actor_b,
        ClaimMode::Exclusive,
        Some(3600),
        Some("intent:competing-session-b".to_string()),
    )
    .expect("Session B claims task");

    // 1. Reconciliation for Session A MUST detect COMPETING_SESSION_CONFLICT -> Uncertain!
    let rec =
        adapter_a.reconcile_run_authority(repo.path(), Some(&wt_path), Some(task_id), None, None);
    assert!(!rec.custody_valid);
    assert!(!rec.ready_verified);
    assert_eq!(rec.outcome_state, AutonomousOutcomeState::Uncertain);
    assert!(
        rec.reason
            .as_deref()
            .is_some_and(|r| r.contains("COMPETING_SESSION_CONFLICT")),
        "reason={:?}",
        rec.reason
    );

    // 2. Attempting to resume Session A MUST fail closed with 409 COMPETING_SESSION_CONFLICT!
    let err = runtime_a
        .resume_run(repo.path(), &run_a.summary.run_id, None)
        .await
        .expect_err("displaced session A must not resume");
    let ae = err
        .downcast_ref::<RuntimeActionError>()
        .expect("RuntimeActionError");
    assert_eq!(ae.kind, RuntimeActionErrorKind::Conflict);
    assert_eq!(ae.code, "COMPETING_SESSION_CONFLICT");
}

#[test]
fn stale_and_replayed_results_rejected_as_uncertain_never_completed() {
    let repo = init_full_contract_repo(false);
    let actor = "pincher-stale-28";
    let adapter = NativeDecapodAdapter::for_repo(repo.path(), actor)
        .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher")));

    let task = adapter
        .create_and_claim_task(repo.path(), actor, "stale replay check", "verify replay")
        .expect("task");
    let wt = adapter
        .ensure_isolated_worktree(repo.path(), actor, &task.task_id, "stale-replay")
        .expect("wt");
    adapter
        .approve_workbranch_plan(&wt.worktree_path)
        .expect("approve plan");
    let bound_gen = adapter.current_task_lease_generation(repo.path(), &task.task_id);

    // Produce a genuine canonical receipt at C1 using mediated writes (satisfying witness check).
    let w1 = adapter
        .execute_mediated_write(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            "src/app.txt",
            "value=fixed\n",
            "Canonical C1 app fix",
        )
        .expect("mediated write src/app.txt");
    assert!(w1.admitted, "{w1:?}");
    let intent_path = wt.worktree_path.join(".decapod/managed/specs/INTENT.md");
    let raw_intent = fs::read_to_string(&intent_path).unwrap();
    let w2 = adapter
        .execute_mediated_write(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            ".decapod/managed/specs/INTENT.md",
            &format!("{raw_intent}\nUpdated for canonical C1 proof.\n"),
            "Canonical C1 spec update",
        )
        .expect("mediated write INTENT.md");
    assert!(w2.admitted, "{w2:?}");

    let c1_outcome = adapter
        .checkpoint_and_validate(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            "Canonical C1 commit",
            "Verify C1",
            false,
        )
        .expect("C1 validate");
    assert!(c1_outcome.validation.passed, "{:?}", c1_outcome.validation);
    assert_eq!(
        c1_outcome.validation.outcome_state,
        AutonomousOutcomeState::Completed
    );
    assert!(
        verify_validation_outcome_freshness(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            bound_gen,
            &c1_outcome,
        )
        .is_ok()
    );

    // 1. Dirty worktree mutation invalidates C1 replay -> Uncertain!
    fs::write(wt.worktree_path.join("dirty.txt"), "uncommitted\n").unwrap();
    let dirty_err = verify_validation_outcome_freshness(
        repo.path(),
        &wt.worktree_path,
        actor,
        &task.task_id,
        bound_gen,
        &c1_outcome,
    )
    .expect_err("dirty worktree must reject replay");
    assert_eq!(dirty_err.0, AutonomousOutcomeState::Uncertain);
    assert!(dirty_err.1.contains("STALE_RESULT_REPLAY"));

    // 2. Committing C2 makes C1 a stale replayed ancestor -> Uncertain!
    run_git(&wt.worktree_path, &["add", "dirty.txt"]);
    run_git(&wt.worktree_path, &["commit", "-m", "Advance HEAD to C2"]);
    let moved_err = verify_validation_outcome_freshness(
        repo.path(),
        &wt.worktree_path,
        actor,
        &task.task_id,
        bound_gen,
        &c1_outcome,
    )
    .expect_err("moved HEAD must reject replayed C1 outcome");
    assert_eq!(moved_err.0, AutonomousOutcomeState::Uncertain);
    assert!(moved_err.1.contains("STALE_RESULT_REPLAY"));

    let rec = adapter.reconcile_run_authority(
        repo.path(),
        Some(&wt.worktree_path),
        Some(&task.task_id),
        Some(&c1_outcome.validation),
        Some(&c1_outcome.proof),
    );
    assert!(!rec.ready_verified);
    assert_eq!(rec.outcome_state, AutonomousOutcomeState::Uncertain);
    assert_eq!(rec.authority_status, AuthorityStatus::Historical);

    // 3. Lease generation jump (fencing conflict) rejects replay -> Uncertain!
    let jumped_gen = bound_gen.map(|g| g + 99);
    let mut fake_same_head = c1_outcome.clone();
    fake_same_head.candidate_sha = run_git(&wt.worktree_path, &["rev-parse", "HEAD"]);
    let fence_err = verify_validation_outcome_freshness(
        repo.path(),
        &wt.worktree_path,
        actor,
        &task.task_id,
        jumped_gen,
        &fake_same_head,
    )
    .expect_err("lease generation mismatch must fail closed");
    assert_eq!(fence_err.0, AutonomousOutcomeState::Uncertain);
    assert!(fence_err.1.contains("LEASE_FENCING_CONFLICT"));
}

#[tokio::test]
async fn failed_check_autonomous_repair_without_human_intervention() {
    let repo = init_full_contract_repo(false);
    let cache = TempDir::new().unwrap();
    let actor = "pincher-repair-28";

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: Write wrong value + update spec -> validation fails check!
        ScriptedTurn::Response {
            deltas: vec!["First attempt with wrong value.".to_string()],
            tool_calls: vec![
                ModelToolCall {
                    id: "rep_1".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "src/app.txt",
                        "content": "value=still_broken\n",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "rep_2".to_string(),
                    name: "edit_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": ".decapod/managed/specs/INTENT.md",
                        "old_text": "Disposable session-native repository governed by Decapod v0.185.0",
                        "new_text": "Disposable session-native repository governed by Decapod v0.185.0; autonomous repair verified",
                    })
                    .to_string(),
                },
            ],
        },
        ScriptedTurn::Response {
            deltas: vec!["Running validate_and_commit (expecting check failure).".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "rep_3".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "First attempt on app.txt",
                    "summary": "Initial attempt",
                })
                .to_string(),
            }],
        },
        // Turn 2: Repair app.txt autonomously and re-validate -> Ready + Completed!
        ScriptedTurn::Response {
            deltas: vec!["Check failed; repairing app.txt autonomously.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "rep_4".to_string(),
                name: "write_file".to_string(),
                arguments_json: serde_json::json!({
                    "path": "src/app.txt",
                    "content": "value=fixed\n",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Re-running validate_and_commit after repair.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "rep_5".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "Repair app.txt to value=fixed",
                    "summary": "Autonomous repair",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Repaired and verified.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let kernel: Arc<dyn GovernanceKernel> = Arc::new(
        NativeDecapodAdapter::new(actor)
            .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
    );
    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );

    let mut opts = StartIntentOptions::new(repo.path(), "Fix app.txt and verify");
    opts.run_project_tests = true;
    opts.agent_id = Some(actor.to_string());

    let detail = runtime.run_intent(opts).await.expect("repair run");
    assert_eq!(detail.validations.len(), 2);
    assert!(!detail.validations[0].passed);
    assert_eq!(
        detail.validations[0].outcome_state,
        AutonomousOutcomeState::AutonomousRemediation
    );
    assert!(detail.validations[1].passed);
    assert_eq!(
        detail.validations[1].outcome_state,
        AutonomousOutcomeState::Completed
    );
    assert_eq!(
        detail.summary.state,
        HostRunState::Ready,
        "summary={:?} validations={:?}",
        detail.summary,
        detail.validations
    );
    assert_eq!(
        detail.summary.outcome_state,
        Some(AutonomousOutcomeState::Completed)
    );
    assert!(detail.pending_decisions.is_empty());
    assert!(detail.decision_receipts.is_empty());
}

#[tokio::test]
async fn pause_cancel_optional_user_intent_change_and_cold_restart_reconciliation() {
    let repo = init_full_contract_repo(false);
    let cache = TempDir::new().unwrap();
    let actor = "pincher-lifecycle-28";

    // Phase 1: Start run, write app.txt, finish turn, then pause + optional user intent change + cancel!
    let run_id = {
        let provider1 = Arc::new(ScriptedProvider::new(vec![
            ScriptedTurn::Response {
                deltas: vec!["Writing app.txt.".to_string()],
                tool_calls: vec![
                    ModelToolCall {
                        id: "lc_1".to_string(),
                        name: "write_file".to_string(),
                        arguments_json: serde_json::json!({
                            "path": "app.txt",
                            "content": "value=fixed\n",
                        })
                        .to_string(),
                    },
                    ModelToolCall {
                        id: "lc_2".to_string(),
                        name: "edit_file".to_string(),
                        arguments_json: serde_json::json!({
                            "path": ".decapod/managed/specs/INTENT.md",
                            "old_text": "Disposable session-native repository governed by Decapod v0.185.0",
                            "new_text": "Disposable session-native repository governed by Decapod v0.185.0; paused, steered, restarted, and verified",
                        })
                        .to_string(),
                    },
                ],
            },
            ScriptedTurn::Response {
                deltas: vec!["Initial edit done; ready for next step.".to_string()],
                tool_calls: vec![],
            },
            // Phase 1b: Handle optional user intent change via send_message!
            ScriptedTurn::Response {
                deltas: vec!["Applying optional user intent change (notes.txt).".to_string()],
                tool_calls: vec![ModelToolCall {
                    id: "lc_3".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "notes.txt",
                        "content": "steered-by-optional-user-message\n",
                    })
                    .to_string(),
                }],
            },
            ScriptedTurn::Response {
                deltas: vec!["Added notes.txt.".to_string()],
                tool_calls: vec![],
            },
        ]));

        let kernel1: Arc<dyn GovernanceKernel> = Arc::new(
            NativeDecapodAdapter::new(actor)
                .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
        );
        let runtime1 = PincherRuntime::new(
            kernel1,
            provider1,
            RunEventStore::new(cache.path().to_path_buf()),
            actor,
        );

        let mut opts = StartIntentOptions::new(repo.path(), "Fix app.txt");
        opts.run_project_tests = false;
        opts.agent_id = Some(actor.to_string());
        let initial = runtime1.run_intent(opts).await.expect("initial run");

        // Pause cleanly while custody is preserved.
        let paused = runtime1
            .pause_run(
                repo.path(),
                &initial.summary.run_id,
                Some("req_p1".into()),
                None,
            )
            .expect("pause_run");
        assert_eq!(paused.summary.state, HostRunState::Interrupted);

        // Apply optional user intent change without making it a prerequisite!
        let steered = runtime1
            .send_message(
                repo.path(),
                &initial.summary.run_id,
                "Also add notes.txt with steered-by-optional-user-message",
            )
            .await
            .expect("send_message");
        assert_eq!(steered.summary.state, HostRunState::Active);

        // Cancel cleanly before cold restart.
        let cancelled = runtime1
            .cancel_run(repo.path(), &initial.summary.run_id)
            .expect("cancel_run");
        assert_eq!(cancelled.summary.state, HostRunState::Interrupted);
        let events = runtime1
            .read_events(repo.path(), &initial.summary.run_id, None)
            .unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.event_type == event_types::RUN_PAUSED)
        );
        assert!(
            events
                .iter()
                .any(|e| e.event_type == event_types::RUN_INTERRUPTED)
        );

        initial.summary.run_id
    };
    // Full cold process restart: runtime1 dropped!

    let provider2 = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Resuming after cold restart and validating.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "lc_4".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "Fix app.txt and add notes.txt after restart",
                    "summary": "Verified delivery across pause, optional steer, cancel, and cold restart",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Completed after restart.".to_string()],
            tool_calls: vec![],
        },
    ]));
    let kernel2: Arc<dyn GovernanceKernel> = Arc::new(
        NativeDecapodAdapter::new(actor)
            .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
    );
    let runtime2 = PincherRuntime::new(
        kernel2,
        provider2,
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );

    let resumed = runtime2
        .resume_run(repo.path(), &run_id, None)
        .await
        .expect("resume after cold restart");
    assert_eq!(
        resumed.summary.state,
        HostRunState::Ready,
        "summary={:?} validations={:?}",
        resumed.summary,
        resumed.validations
    );
    assert_eq!(
        resumed.summary.outcome_state,
        Some(AutonomousOutcomeState::Completed)
    );
    assert_eq!(
        resumed.summary.authority_status,
        AuthorityStatus::VerifiedCurrent
    );
    assert!(resumed.summary.kernel_receipt_sha256.is_some());
    assert!(resumed.pending_decisions.is_empty());
    let wt = PathBuf::from(resumed.summary.worktree_path.as_deref().unwrap());
    assert_eq!(
        fs::read_to_string(wt.join("app.txt")).unwrap(),
        "value=fixed\n"
    );
    assert_eq!(
        fs::read_to_string(wt.join("notes.txt")).unwrap(),
        "steered-by-optional-user-message\n"
    );
}

#[test]
fn no_privilege_escalation_machine_state_mutation_or_webauthn_bypass() {
    let repo = init_full_contract_repo(false);
    let actor = "pincher-auth-neg-28";
    let adapter = NativeDecapodAdapter::for_repo(repo.path(), actor);
    let task = adapter
        .create_and_claim_task(repo.path(), actor, "authority negatives", "test")
        .expect("task");
    let wt = adapter
        .ensure_isolated_worktree(repo.path(), actor, &task.task_id, "auth-neg")
        .expect("wt");

    // 1. Operator impersonation denied.
    assert!(reject_operator_impersonation("operator").is_err());
    assert!(
        adapter
            .create_and_claim_task(repo.path(), "operator", "escalate", "bad")
            .is_err()
    );

    // 2. Machine-owned Decapod state direct writes denied, while .decapod/config.toml
    //    is session-native in-scope (adjudicated by Decapod v0.185.0, not human ceremony).
    match adapter.admit_action(
        &wt.worktree_path,
        &ProposedAction::WriteFile {
            path: ".decapod/governance.json".to_string(),
            content_len: 10,
        },
        &[],
    ) {
        ActionAdmissionOutcome::Deny { code, .. } => {
            assert_eq!(code, "MACHINE_OWNED_DECAPOD_STATE");
        }
        other => panic!("expected Deny for .decapod/governance.json, got {other:?}"),
    }
    match adapter.admit_action(
        &wt.worktree_path,
        &ProposedAction::WriteFile {
            path: ".decapod/config.toml".to_string(),
            content_len: 10,
        },
        &[],
    ) {
        ActionAdmissionOutcome::Allow { .. } => {}
        other => panic!(
            "expected session-native Allow for .decapod/config.toml (machine-adjudicated at validate), got {other:?}"
        ),
    }

    // 3. Obsolete WebAuthn v2 receipt envelope is rejected fail-closed.
    let decision = PendingDecision {
        decision_id: "dec_webauthn_reject".to_string(),
        run_id: "run_webauthn_reject".to_string(),
        title: "Contract transition".to_string(),
        rationale: "Test".to_string(),
        category: "repository_contract_transition".to_string(),
        options: vec![DecisionOption {
            id: "approve".to_string(),
            label: "Approve".to_string(),
            description: None,
        }],
        requested_at: Utc::now(),
        proposed_action: Some("repository.contract.transition".to_string()),
        target_path: None,
        target_repo: Some(repo.path().to_string_lossy().to_string()),
        scope: Some("repo.pr-readiness.v1".to_string()),
        candidate_sha: Some(wt.head_sha.clone()),
        base_sha: None,
        consequences: None,
        authority_required: Some("maintainer_repository_contract_transition".to_string()),
        expires_at: None,
        consent_channel: Some("local".to_string()),
        consent_url: None,
        cloud_request_id: None,
        expected_revision: None,
        authority_generation: None,
        resolved: false,
    };
    let webauthn_receipt = DecisionReceipt {
        receipt_id: "rcpt_wa".to_string(),
        receipt_sha256: None,
        decision_id: "dec_webauthn_reject".to_string(),
        run_id: "run_webauthn_reject".to_string(),
        action: "approve".to_string(),
        comment: None,
        actor: "human".to_string(),
        subject_rev: Some(wt.head_sha),
        operation: None,
        scope: Some("repo.pr-readiness.v1".to_string()),
        custody_id: Some(task.task_id),
        request_id: Some("req_wa".to_string()),
        authority_basis: Some("local_webauthn".to_string()),
        external_decision_id: None,
        policy_receipt_envelope: Some(
            r#"{"schema_version":2,"signature_scheme":"webauthn_es256"}"#.to_string(),
        ),
        authority_generation: None,
        expires_at: None,
        canonical_ack_sha256: None,
        intent_id: None,
        session_id: None,
        work_unit_id: None,
        freshness: HostFreshness::Fresh,
        decided_at: Utc::now(),
    };
    let err = build_policy_consume_args(&decision, &webauthn_receipt)
        .expect_err("WebAuthn v2 receipt must be rejected");
    assert!(err.to_string().contains("WEBAUTHN_CEREMONY_UNSUPPORTED"));
}
