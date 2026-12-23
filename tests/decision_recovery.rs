//! Independent human decision consumption, fail-closed Cloud/Local gate
//! verification, Amnion-aligned handoff/pause endpoints, and autonomous
//! Decapod ordinary-blocker recovery across Native and Process transports (#19).

use chrono::{Duration, Utc};
use decapod_kernel::core::{governance_document, project_specs};
use pincher::host_contract::{
    AuthorityStatus, DecisionOption, DecisionReceipt, HostFreshness, HostRunState, PendingDecision,
    ProofApplicability, RunEventStore, event_types,
};
use pincher::kernel_adapter::{
    CloudDecisionEvidence, CloudDecisionVerifier, CloudVerificationOutcome, GovernanceKernel,
    NativeDecapodAdapter, PolicyConsumeCarrier, ProcessDecapodAdapter, build_policy_consume_args,
    reject_operator_impersonation,
};
use pincher::provider::{ModelToolCall, ScriptedProvider, ScriptedTurn, SecretString};
use pincher::runtime::{
    ApplyDecisionOptions, PincherRuntime, RuntimeActionError, RuntimeActionErrorKind,
    StartIntentOptions, build_cloud_portal_consent_url, detect_recoverable_blocker,
    extract_irreducible_gate,
};
use pincher::server::{ServerState, serve_on_listener};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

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

fn init_disposable_native_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.name", "Decision Tester"]);
    run_git(root, &["config", "user.email", "decision@decapod.local"]);

    fs::write(root.join("README.md"), "# Decision Recovery Repo\n").unwrap();
    fs::write(root.join("app.txt"), "value=broken\n").unwrap();
    fs::write(
        root.join("check.sh"),
        "#!/bin/sh\ngrep -q 'value=fixed' app.txt\n",
    )
    .unwrap();

    let bootstrap = NativeDecapodAdapter::new("bootstrap-decision");
    bootstrap
        .ensure_local_repo_initialized(root, true)
        .expect("scaffold local repo");

    fs::write(
        root.join(".decapod/config.toml"),
        r#"schema_version = "1.0.0"

[init]
specs = false
ci = false
diagram_style = "ascii"
entrypoints = ["AGENTS.md", "CLAUDE.md", "GEMINI.md", "CODEX.md"]

[repo]
product_name = "decision-demo"
product_summary = "Disposable repo for #19 decision consumption and autonomous recovery"
architecture_direction = "Minimal governed repo with host_mediated writes"
product_type = "service_or_library"
done_criteria = "check.sh exits 0"
base_branch = "main"
container_workspaces = false
mode = "local"

[custody]
isolation = "worktree"

[security]
enforcement_profile = "host_mediated"

[[proof.commands]]
name = "check"
command = "sh"
args = ["check.sh"]
required = true
"#,
    )
    .unwrap();

    run_git(root, &["add", "-A"]);
    run_git(root, &["reset", "-q", "HEAD", "--", ".decapod/data"]);
    run_git(root, &["commit", "-m", "initial governed commit"]);
    dir
}

fn init_disposable_full_process_repo(binary: &Path) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.name", "Decision Tester"]);
    run_git(root, &["config", "user.email", "decision@decapod.local"]);

    fs::write(root.join("README.md"), "# Process Decision Repo\n").unwrap();
    fs::write(root.join("app.txt"), "value=broken\n").unwrap();
    run_git(root, &["add", "-A"]);
    run_git(root, &["commit", "-m", "initial source commit"]);

    let init_out = Command::new(binary)
        .current_dir(root)
        .env("DECAPOD_AGENT_ID", "bootstrap-decision")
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
            "check=grep -q --include=app.txt -r value=fixed .",
        ])
        .output()
        .expect("spawn decapod init");
    assert!(
        init_out.status.success(),
        "decapod init failed: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );

    {
        use decapod_kernel::core::{
            init_reconciliation::discover_source_inventory,
            proof::ProofDef,
            readiness_profile::ProfileDeclaration,
            repository_profile::{
                REQUIRED_PROFILE, RepositoryContract, RepositoryExecution, SourceCoverage,
                command_contract_digest,
            },
        };
        use std::collections::BTreeMap;

        let grep_bin = ["/usr/bin/grep", "/bin/grep"]
            .into_iter()
            .find(|p| Path::new(p).exists())
            .expect("grep binary must exist on host")
            .to_string();

        let commands = vec![ProofDef {
            name: "check".to_string(),
            command: "grep".to_string(),
            args: vec![
                "-q".to_string(),
                "--include=app.txt".to_string(),
                "-r".to_string(),
                "value=fixed".to_string(),
                ".".to_string(),
            ],
            description: "Verify app.txt value=fixed".to_string(),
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
        let discovered_sources =
            discover_source_inventory(root).expect("discover source inventory");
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
        fs::write(&cfg_path, toml::to_string_pretty(&cfg_val).unwrap()).unwrap();
    }

    let intent_path = root.join(".decapod/managed/specs/INTENT.md");
    if let Ok(raw) = fs::read_to_string(&intent_path) {
        let updated = raw.replace(
            "Define the user-visible outcome in one paragraph.",
            "Disposable decision recovery repository governed by Decapod",
        );
        fs::write(&intent_path, updated).unwrap();
    }
    let _ = project_specs::refresh_specs_manifest(root, &[]);
    run_git(root, &["add", "-A"]);
    run_git(root, &["reset", "-q", "HEAD", "--", ".decapod/data"]);
    run_git(root, &["commit", "-m", "initial decapod full scaffold"]);
    dir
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
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Password:")
                .map(|s| s.trim().to_string())
        })
        .expect("session acquire must emit Password:")
}

fn scripted_fix_and_validate_provider() -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Updating app.txt to value=fixed.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "call_fix_1".to_string(),
                name: "write_file".to_string(),
                arguments_json: serde_json::json!({
                    "path": "app.txt",
                    "content": "value=fixed\n",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Validating and committing candidate.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "call_val_1".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "Fix app value",
                    "summary": "Update app.txt to satisfy check",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["All checks verified.".to_string()],
            tool_calls: vec![],
        },
    ]))
}

#[test]
fn canonical_ack_sha256_matches_amnion_v1_formula() {
    let receipt = DecisionReceipt {
        receipt_id: "rcpt_01test".to_string(),
        receipt_sha256: None,
        decision_id: "dec_01test".to_string(),
        run_id: "run_01test".to_string(),
        action: "approve".to_string(),
        comment: Some("Looks good".to_string()),
        actor: "alexhraber".to_string(),
        subject_rev: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
        operation: Some("repository.contract.transition".to_string()),
        scope: Some("repo.pr-readiness.v1".to_string()),
        custody_id: Some("todo_01abc".to_string()),
        request_id: Some("req_01xyz".to_string()),
        authority_basis: Some("local_human_decision".to_string()),
        external_decision_id: None,
        policy_receipt_envelope: None,
        authority_generation: Some(1),
        expires_at: None,
        canonical_ack_sha256: None,
        intent_id: Some("int_01".to_string()),
        session_id: Some("sess_01".to_string()),
        work_unit_id: Some("wu_01".to_string()),
        freshness: HostFreshness::Fresh,
        decided_at: Utc::now(),
    }
    .with_canonical_ack_sha256("/tmp/repo", "accepted")
    .with_computed_sha256();

    let expected_preimage = "v1|receipt_id=rcpt_01test|actor=alexhraber|repo_id=/tmp/repo|subject_rev=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa|operation=repository.contract.transition|scope=repo.pr-readiness.v1|custody_id=todo_01abc|request_id=req_01xyz|status=accepted";
    let expected = format!("{:x}", Sha256::digest(expected_preimage.as_bytes()));
    let got = receipt
        .canonical_ack_sha256
        .as_deref()
        .expect("canonical_ack_sha256 must be populated");
    assert_eq!(got.len(), 64);
    assert!(got.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(got, expected);
    assert!(
        receipt
            .receipt_sha256
            .as_deref()
            .is_some_and(|s| s.starts_with("sha256:"))
    );
}

#[tokio::test]
async fn irreducible_plan_gate_emits_typed_decision_and_consumes_to_ready_native() {
    let repo = init_disposable_native_repo();
    let cache = TempDir::new().unwrap();
    let actor = "pincher-decision-native";
    let kernel: Arc<dyn GovernanceKernel> = Arc::new(
        NativeDecapodAdapter::new(actor)
            .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
    );
    let runtime = PincherRuntime::new(
        kernel,
        scripted_fix_and_validate_provider(),
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );

    // Intentionally leave plan_approved = false so Decapod emits NEEDS_PLAN_APPROVAL!
    let mut opts = StartIntentOptions::new(repo.path(), "Fix app.txt and validate");
    opts.plan_approved = false;
    opts.agent_id = Some(actor.to_string());

    let paused = runtime.run_intent(opts).await.expect("run_intent");
    assert_eq!(paused.summary.state, HostRunState::AwaitingApproval);
    assert_eq!(paused.summary.pending_decisions, 1);
    let decision = paused
        .pending_decisions
        .first()
        .expect("typed PendingDecision emitted");
    assert_eq!(decision.category, "plan_approval");
    assert_eq!(decision.scope.as_deref(), Some("workbranch.plan.approve"));
    assert!(decision.target_repo.is_some());
    assert!(decision.candidate_sha.is_some());
    assert!(decision.consequences.is_some());
    assert_eq!(
        decision.authority_required.as_deref(),
        Some("human_plan_approval")
    );
    assert_eq!(decision.consent_channel.as_deref(), Some("local"));
    assert!(decision.expires_at.is_some_and(|e| e > Utc::now()));
    // Guardrail: ZERO terminal CLI handoffs or operator env instructions!
    assert!(!decision.rationale.contains("DECAPOD_AGENT_ID=operator"));
    assert!(!decision.rationale.contains("decapod govern"));

    let req_id = "req_native_plan_approve_01".to_string();
    let candidate_sha = decision.candidate_sha.clone();
    let ready = runtime
        .apply_decision_with_options(
            repo.path(),
            &paused.summary.run_id,
            &decision.decision_id,
            "approve",
            Some("Approved in Amnion".to_string()),
            "alexhraber",
            ApplyDecisionOptions {
                request_id: Some(req_id.clone()),
                subject_rev: candidate_sha.clone(),
                session_id: Some("sess_amnion_1".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("apply_decision_with_options");

    assert_eq!(
        ready.summary.state,
        HostRunState::Ready,
        "summary={:?} validations={:?}",
        ready.summary,
        ready.validations
    );
    assert_eq!(
        ready.summary.authority_status,
        AuthorityStatus::VerifiedCurrent
    );
    assert_eq!(
        ready.summary.proof_applicability,
        ProofApplicability::Current
    );
    assert!(ready.summary.kernel_receipt_sha256.is_some());
    let rcpt = ready
        .decision_receipts
        .last()
        .expect("decision receipt recorded");
    assert_eq!(rcpt.request_id.as_deref(), Some(req_id.as_str()));
    assert_eq!(rcpt.session_id.as_deref(), Some("sess_amnion_1"));
    assert_eq!(rcpt.canonical_ack_sha256.as_deref().map(str::len), Some(64));

    // Idempotent replay with identical request_id + payload returns 200 without duplicating receipt!
    let replayed = runtime
        .apply_decision_with_options(
            repo.path(),
            &paused.summary.run_id,
            &decision.decision_id,
            "approve",
            Some("Approved in Amnion".to_string()),
            "alexhraber",
            ApplyDecisionOptions {
                request_id: Some(req_id.clone()),
                subject_rev: candidate_sha.clone(),
                session_id: Some("sess_amnion_1".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("idempotent replay must succeed");
    assert_eq!(
        replayed.decision_receipts.len(),
        ready.decision_receipts.len()
    );

    // Conflicting replay with SAME request_id but different action MUST fail closed with 409 Conflict!
    let conflict = runtime
        .apply_decision_with_options(
            repo.path(),
            &paused.summary.run_id,
            &decision.decision_id,
            "deny",
            Some("Changed mind".to_string()),
            "alexhraber",
            ApplyDecisionOptions {
                request_id: Some(req_id),
                subject_rev: candidate_sha,
                ..Default::default()
            },
        )
        .await
        .expect_err("conflicting request_id must fail closed");
    let action_err = conflict
        .downcast_ref::<RuntimeActionError>()
        .expect("typed RuntimeActionError");
    assert_eq!(action_err.kind, RuntimeActionErrorKind::Conflict);
    assert_eq!(action_err.code, "REQUEST_ID_CONFLICT");
}

#[tokio::test]
async fn irreducible_plan_gate_emits_typed_decision_and_consumes_to_ready_process() {
    let Some(binary) = require_external_decapod_for_test() else {
        return;
    };
    let repo = init_disposable_full_process_repo(&binary);
    let cache = TempDir::new().unwrap();
    let actor = "pincher-decision-process";
    let pw = acquire_process_session(&binary, repo.path(), actor);
    let adapter = ProcessDecapodAdapter::for_repo(repo.path(), actor)
        .with_binary(&binary)
        .with_session_password(Some(pw));
    let kernel: Arc<dyn GovernanceKernel> = Arc::new(adapter);

    // Scripted provider edits app.txt AND updates living spec INTENT.md so full CLI validate passes once plan is approved!
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Fixing app.txt and updating INTENT.md.".to_string()],
            tool_calls: vec![
                ModelToolCall {
                    id: "call_p1".to_string(),
                    name: "write_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": "app.txt",
                        "content": "value=fixed\n",
                    })
                    .to_string(),
                },
                ModelToolCall {
                    id: "call_p2".to_string(),
                    name: "edit_file".to_string(),
                    arguments_json: serde_json::json!({
                        "path": ".decapod/managed/specs/INTENT.md",
                        "old_text": "Disposable decision recovery repository governed by Decapod",
                        "new_text": "Disposable decision recovery repository governed by Decapod; app.txt verified fixed",
                    })
                    .to_string(),
                },
            ],
        },
        ScriptedTurn::Response {
            deltas: vec!["Running validate_and_commit.".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "call_p3".to_string(),
                name: "validate_and_commit".to_string(),
                arguments_json: serde_json::json!({
                    "commit_message": "Fix app.txt and living specs",
                    "summary": "Update app.txt and INTENT.md",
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

    let mut opts = StartIntentOptions::new(repo.path(), "Fix app.txt via process transport");
    opts.plan_approved = false;
    opts.run_project_tests = false; // Decapod repository_contract executes `check` natively
    opts.agent_id = Some(actor.to_string());

    let paused = runtime.run_intent(opts).await.expect("process run_intent");
    assert_eq!(paused.summary.state, HostRunState::AwaitingApproval);
    let decision = paused
        .pending_decisions
        .first()
        .expect("typed PendingDecision emitted in process mode");
    assert_eq!(decision.category, "plan_approval");
    assert_eq!(decision.scope.as_deref(), Some("workbranch.plan.approve"));

    let ready = runtime
        .apply_decision_with_options(
            repo.path(),
            &paused.summary.run_id,
            &decision.decision_id,
            "approve",
            Some("Approved in process mode".to_string()),
            "alexhraber",
            ApplyDecisionOptions {
                request_id: Some("req_process_plan_approve_01".to_string()),
                subject_rev: decision.candidate_sha.clone(),
                ..Default::default()
            },
        )
        .await
        .expect("process apply_decision_with_options");

    assert_eq!(
        ready.summary.state,
        HostRunState::Ready,
        "summary={:?} validations={:?}",
        ready.summary,
        ready.validations
    );
    assert_eq!(
        ready.summary.authority_status,
        AuthorityStatus::VerifiedCurrent
    );
    assert_eq!(
        ready.summary.proof_applicability,
        ProofApplicability::Current
    );
    assert!(ready.summary.kernel_receipt_sha256.is_some());
}

#[tokio::test]
async fn cloud_gate_rejects_bare_click_and_accepts_verified_cloud_receipt() {
    let repo = init_disposable_native_repo();
    // Append [cloud] metadata so extract_irreducible_gate recognizes Cloud association.
    let cfg_path = repo.path().join(".decapod/config.toml");
    let mut cfg = fs::read_to_string(&cfg_path).unwrap();
    cfg.push_str(
        r#"
[cloud]
enabled = true
repo_id = "org/decision-demo"
portal_url = "https://cloud.decapod.test"
"#,
    );
    fs::write(&cfg_path, cfg).unwrap();

    let cache = TempDir::new().unwrap();
    let actor = "pincher-cloud-native";

    // Start a run that pauses via request_human_decision, then test Cloud gate extraction + verification!
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Requesting review".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "call_req".to_string(),
                name: "request_human_decision".to_string(),
                arguments_json: serde_json::json!({
                    "title": "Confirm change",
                    "rationale": "Awaiting Cloud review",
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Proceeding after Cloud approval.".to_string()],
            tool_calls: vec![],
        },
    ]));

    // 1. WITHOUT a configured Cloud verifier, bare UI "approve" MUST FAIL CLOSED!
    let kernel_no_cloud: Arc<dyn GovernanceKernel> = Arc::new(
        NativeDecapodAdapter::new(actor)
            .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
    );
    let runtime_no_cloud = PincherRuntime::new(
        kernel_no_cloud,
        provider.clone(),
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );

    let mut opts = StartIntentOptions::new(repo.path(), "Update repository contract");
    opts.plan_approved = true;
    opts.agent_id = Some(actor.to_string());
    let mut paused = runtime_no_cloud.run_intent(opts).await.expect("run_intent");

    // Extract a real Cloud repository-contract gate from Decapod's exact failure format:
    let fake_outcome = pincher::kernel_adapter::CheckpointValidationOutcome {
        candidate_sha: paused.summary.head_sha.clone().unwrap(),
        candidate_tree_sha: None,
        accepted_base_sha: Some("1111111111111111111111111111111111111111".to_string()),
        checkpoint_id: None,
        validation: pincher::host_contract::ValidationRecord {
            validation_id: "obs_val_cloud".to_string(),
            kernel_receipt_id: None,
            kernel_receipt_sha256: None,
            validation_scope: Some("blocked".to_string()),
            publication_ready: false,
            passed: false,
            candidate_sha: paused.summary.head_sha.clone().unwrap(),
            candidate_tree_sha: None,
            accepted_base_sha: Some("1111111111111111111111111111111111111111".to_string()),
            authority_status: AuthorityStatus::Blocked,
            proof_applicability: ProofApplicability::Missing,
            outcome_state: pincher::host_contract::AutonomousOutcomeState::ExternalBlocked,
            pass_count: 1,
            fail_count: 1,
            failures: vec![format!(
                "ACCEPTED_REPOSITORY_CONTRACT_CHANGED: repository proof policy changed without active transition approval (transition_id=tr_cloud_01, scope=repo.pr-readiness.v1, base=1111111111111111111111111111111111111111, head={})",
                paused.summary.head_sha.as_deref().unwrap()
            )],
            checks: vec![],
            source_type: pincher::host_contract::HostSourceType::Decapod,
            freshness: HostFreshness::Fresh,
            validated_at: Utc::now(),
        },
        proof: pincher::host_contract::ProofRecord {
            proof_id: "obs_prf_cloud".to_string(),
            kernel_receipt_id: None,
            kernel_receipt_sha256: None,
            validation_scope: Some("blocked".to_string()),
            publication_ready: false,
            verified: false,
            candidate_sha: paused.summary.head_sha.clone().unwrap(),
            candidate_tree_sha: None,
            accepted_base_sha: Some("1111111111111111111111111111111111111111".to_string()),
            authority_status: AuthorityStatus::Blocked,
            proof_applicability: ProofApplicability::Missing,
            checkpoint_id: None,
            evidence_refs: vec![],
            source_type: pincher::host_contract::HostSourceType::Decapod,
            freshness: HostFreshness::Fresh,
            verified_at: Utc::now(),
        },
    };
    let mut cloud_decision =
        extract_irreducible_gate(repo.path(), &paused, &fake_outcome).expect("extract Cloud gate");
    assert_eq!(
        cloud_decision.consent_channel.as_deref(),
        Some("cloud_portal")
    );
    assert_eq!(
        cloud_decision.consent_url.as_deref(),
        Some(
            "https://cloud.decapod.test/?governance_request=tr_cloud_01&project_id=org%2Fdecision-demo"
        )
    );
    assert_eq!(
        cloud_decision.cloud_request_id.as_deref(),
        Some("tr_cloud_01")
    );
    assert_eq!(
        cloud_decision.scope.as_deref(),
        Some("repo.pr-readiness.v1")
    );
    assert_eq!(
        cloud_decision.authority_required.as_deref(),
        Some("cloud_repository_contract_transition")
    );
    assert!(!cloud_decision.rationale.contains("DECAPOD_AGENT_ID"));

    // Attach this cloud_portal pending decision to the persisted run detail for end-to-end test.
    cloud_decision.category = "agent_request".to_string(); // resume model turn without re-running contract validate
    paused.pending_decisions.clear();
    paused.pending_decisions.push(cloud_decision.clone());
    paused.summary.pending_decisions = 1;
    let store = RunEventStore::new(cache.path().to_path_buf());
    store
        .save_observation_snapshot(repo.path(), &paused)
        .unwrap();

    // Bare UI click MUST FAIL CLOSED with 403 CLOUD_AUTHORITY_UNVERIFIED!
    let bare_err = runtime_no_cloud
        .apply_decision_with_options(
            repo.path(),
            &paused.summary.run_id,
            &cloud_decision.decision_id,
            "approve",
            Some("Bare UI click".to_string()),
            "alexhraber",
            ApplyDecisionOptions::default(),
        )
        .await
        .expect_err("bare UI click on cloud_portal gate MUST fail closed");
    let ae = bare_err
        .downcast_ref::<RuntimeActionError>()
        .expect("RuntimeActionError");
    assert_eq!(ae.kind, RuntimeActionErrorKind::Forbidden);
    assert_eq!(ae.code, "CLOUD_AUTHORITY_UNVERIFIED");

    // 2. Attach an independent Cloud verifier callback and test BOTH mismatch rejection AND valid receipt acceptance!
    let verifier: CloudDecisionVerifier = Arc::new(|_dec, ev| {
        let Some(e) = ev else {
            return CloudVerificationOutcome {
                verified: false,
                status: "missing_evidence".to_string(),
                reason: "CLOUD_AUTHORITY_UNVERIFIED: Cloud decision receipt evidence missing"
                    .to_string(),
                authority_basis: None,
                external_decision_id: None,
                authority_generation: None,
                expires_at: None,
            };
        };
        CloudVerificationOutcome {
            verified: e.status.as_deref() == Some("authorized"),
            status: e.status.clone().unwrap_or_else(|| "pending".to_string()),
            reason: "verified by mock Decapod Cloud".to_string(),
            authority_basis: Some("cloud_verified_decision".to_string()),
            external_decision_id: e.external_decision_id.clone(),
            authority_generation: e.authority_generation,
            expires_at: e.expires_at,
        }
    });

    let consume_log = cache.path().join("cloud_policy_consume.log");
    let stub_bin = write_policy_consume_stub(cache.path(), &consume_log);

    let kernel_cloud: Arc<dyn GovernanceKernel> = Arc::new(
        NativeDecapodAdapter::new(actor)
            .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher")))
            .with_policy_cli_binary(&stub_bin)
            .with_cloud_verifier(verifier.clone()),
    );
    let runtime_cloud = PincherRuntime::new(
        kernel_cloud,
        Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
            deltas: vec!["Cloud approval consumed.".to_string()],
            tool_calls: vec![],
        }])),
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );

    // Stale generation (`current_generation_matches = Some(false)`) MUST fail closed!
    let stale_gen_err = runtime_cloud
        .apply_decision_with_options(
            repo.path(),
            &paused.summary.run_id,
            &cloud_decision.decision_id,
            "approve",
            None,
            "alexhraber",
            ApplyDecisionOptions {
                evidence: Some(CloudDecisionEvidence {
                    external_decision_id: Some("cld_dec_stale".to_string()),
                    status: Some("authorized".to_string()),
                    candidate_sha: cloud_decision.candidate_sha.clone(),
                    base_sha: cloud_decision.base_sha.clone(),
                    scope: cloud_decision.scope.clone(),
                    authority_generation: Some(1),
                    current_generation_matches: Some(false),
                    expires_at: Some(Utc::now() + Duration::minutes(30)),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect_err("stale Cloud authority generation must fail closed");
    assert_eq!(
        stale_gen_err
            .downcast_ref::<RuntimeActionError>()
            .unwrap()
            .code,
        "CLOUD_AUTHORITY_UNVERIFIED"
    );

    // Valid independently verified Cloud receipt MUST succeed and record authority_basis + external_decision_id!
    let approved = runtime_cloud
        .apply_decision_with_options(
            repo.path(),
            &paused.summary.run_id,
            &cloud_decision.decision_id,
            "approve",
            Some("Cloud portal approved".to_string()),
            "alexhraber",
            ApplyDecisionOptions {
                request_id: Some("req_cloud_ok_01".to_string()),
                subject_rev: cloud_decision.candidate_sha.clone(),
                evidence: Some(CloudDecisionEvidence {
                    external_decision_id: Some("cld_dec_01".to_string()),
                    status: Some("authorized".to_string()),
                    candidate_sha: cloud_decision.candidate_sha.clone(),
                    base_sha: cloud_decision.base_sha.clone(),
                    scope: cloud_decision.scope.clone(),
                    authority_generation: Some(1),
                    current_generation_matches: Some(true),
                    expires_at: Some(Utc::now() + Duration::minutes(30)),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("verified Cloud decision must succeed");

    let rcpt = approved.decision_receipts.last().expect("receipt");
    assert_eq!(
        rcpt.authority_basis.as_deref(),
        Some("cloud_verified_decision")
    );
    let logged = fs::read_to_string(&consume_log)
        .expect("verified Cloud contract decision must invoke decapod govern policy consume");
    assert!(logged.contains(&format!("AGENT={actor}")), "log={logged}");
    assert!(!logged.contains("AGENT=operator"), "log={logged}");
    assert!(
        logged.contains("ARGS=govern policy consume --scope repo.pr-readiness.v1 --cloud-decision-id cld_dec_01 --format json"),
        "log={logged}"
    );
    assert_eq!(rcpt.external_decision_id.as_deref(), Some("cld_dec_01"));
    assert_eq!(rcpt.authority_generation, Some(1));
    assert_eq!(rcpt.canonical_ack_sha256.as_deref().map(str::len), Some(64));

    // Also prove ProcessDecapodAdapter enforces the EXACT SAME Cloud verification logic!
    let proc_no_verifier = ProcessDecapodAdapter::new(actor);
    assert!(
        !proc_no_verifier
            .verify_cloud_decision(&cloud_decision, None)
            .verified
    );
    let proc_with_verifier = ProcessDecapodAdapter::new(actor).with_cloud_verifier(verifier);
    assert!(
        proc_with_verifier
            .verify_cloud_decision(
                &cloud_decision,
                Some(&CloudDecisionEvidence {
                    external_decision_id: Some("cld_dec_02".to_string()),
                    status: Some("authorized".to_string()),
                    candidate_sha: cloud_decision.candidate_sha.clone(),
                    base_sha: cloud_decision.base_sha.clone(),
                    scope: cloud_decision.scope.clone(),
                    authority_generation: Some(1),
                    current_generation_matches: Some(true),
                    expires_at: Some(Utc::now() + Duration::minutes(15)),
                    ..Default::default()
                }),
            )
            .verified
    );
}

#[tokio::test]
async fn cold_restart_preserves_pending_decision_and_completes_on_reconnect() {
    let repo = init_disposable_native_repo();
    let cache = TempDir::new().unwrap();
    let actor = "pincher-restart-19";

    let (run_id, decision_id, candidate_sha) = {
        let kernel: Arc<dyn GovernanceKernel> = Arc::new(
            NativeDecapodAdapter::new(actor)
                .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
        );
        let runtime = PincherRuntime::new(
            kernel,
            scripted_fix_and_validate_provider(),
            RunEventStore::new(cache.path().to_path_buf()),
            actor,
        );
        let mut opts = StartIntentOptions::new(repo.path(), "Fix app.txt across cold restart");
        opts.plan_approved = false;
        opts.agent_id = Some(actor.to_string());
        let paused = runtime.run_intent(opts).await.expect("run_intent");
        assert_eq!(paused.summary.state, HostRunState::AwaitingApproval);
        let dec = paused.pending_decisions.first().unwrap();
        (
            paused.summary.run_id.clone(),
            dec.decision_id.clone(),
            dec.candidate_sha.clone(),
        )
    };
    // First PincherRuntime is completely dropped — simulate full cold process restart!

    let kernel2: Arc<dyn GovernanceKernel> = Arc::new(
        NativeDecapodAdapter::new(actor)
            .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
    );
    let runtime2 = PincherRuntime::new(
        kernel2,
        Arc::new(ScriptedProvider::new(vec![])),
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );
    let reloaded = runtime2
        .get_run_detail(repo.path(), &run_id)
        .expect("get_run_detail")
        .expect("run exists after cold restart");
    assert_eq!(reloaded.summary.state, HostRunState::AwaitingApproval);
    assert_eq!(reloaded.pending_decisions.len(), 1);
    assert_eq!(reloaded.pending_decisions[0].decision_id, decision_id);
    assert_eq!(
        reloaded.pending_decisions[0].scope.as_deref(),
        Some("workbranch.plan.approve")
    );

    let finished = runtime2
        .apply_decision_with_options(
            repo.path(),
            &run_id,
            &decision_id,
            "approve",
            Some("Approved after cold restart".to_string()),
            "alexhraber",
            ApplyDecisionOptions {
                request_id: Some("req_restart_01".to_string()),
                subject_rev: candidate_sha,
                ..Default::default()
            },
        )
        .await
        .expect("apply decision after cold restart");
    assert_eq!(finished.summary.state, HostRunState::Ready);
    assert_eq!(
        finished.summary.authority_status,
        AuthorityStatus::VerifiedCurrent
    );
    assert_eq!(
        finished.summary.proof_applicability,
        ProofApplicability::Current
    );
}

#[tokio::test]
async fn http_decisions_handoff_and_pause_enforce_fail_closed_and_amnion_routes() {
    let repo = init_disposable_native_repo();
    let cache = TempDir::new().unwrap();
    let actor = "pincher-http-19";
    let kernel: Arc<dyn GovernanceKernel> = Arc::new(
        NativeDecapodAdapter::new(actor)
            .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher"))),
    );
    let runtime = PincherRuntime::new(
        kernel,
        scripted_fix_and_validate_provider(),
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );

    let token = "pincher_test_secret_token_19";
    let state = ServerState::new(
        runtime.clone(),
        None,
        SecretString::new(token),
        vec![repo.path().to_path_buf()],
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        let _ = serve_on_listener(listener, state, async move {
            let _ = rx.await;
        })
        .await;
    });

    let client = reqwest::Client::new();
    let base = format!("http://{addr}");
    let auth = format!("Bearer {token}");
    let repo_str = repo.path().to_string_lossy().to_string();

    // 1. Start run pausing at NEEDS_PLAN_APPROVAL.
    let mut opts = StartIntentOptions::new(repo.path(), "Fix app.txt over HTTP");
    opts.plan_approved = false;
    opts.agent_id = Some(actor.to_string());
    let paused = runtime.run_intent(opts).await.expect("run_intent");
    let run_id = paused.summary.run_id.clone();
    let dec = paused.pending_decisions[0].clone();

    // 2. Stale subject_rev -> HTTP 409 DECISION_STALE_REVISION!
    let stale_resp = client
        .post(format!("{base}/v1/runs/{run_id}/decisions"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "decision_id": dec.decision_id,
            "action": "approve",
            "actor": "alexhraber",
            "subject_rev": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_resp.status(), reqwest::StatusCode::CONFLICT);
    let stale_json: serde_json::Value = stale_resp.json().await.unwrap();
    assert_eq!(stale_json["code"], "DECISION_STALE_REVISION");

    // 3. Foreign decision_id -> HTTP 404 DECISION_NOT_FOUND!
    let foreign_resp = client
        .post(format!("{base}/v1/runs/{run_id}/decisions"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "decision_id": "dec_foreign_other_run",
            "action": "approve",
            "actor": "alexhraber",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_resp.status(), reqwest::StatusCode::NOT_FOUND);
    let foreign_json: serde_json::Value = foreign_resp.json().await.unwrap();
    assert_eq!(foreign_json["code"], "DECISION_NOT_FOUND");

    // 4. Inject an expired PendingDecision and verify HTTP 409 DECISION_EXPIRED!
    let store = RunEventStore::new(cache.path().to_path_buf());
    let detail_path = store.detail_cache_path(repo.path(), &run_id);
    let mut detail_disk: pincher::host_contract::RunDetail =
        serde_json::from_slice(&fs::read(&detail_path).unwrap()).unwrap();
    detail_disk.pending_decisions.push(PendingDecision {
        decision_id: "dec_expired_01".to_string(),
        run_id: run_id.clone(),
        title: "Expired gate".to_string(),
        rationale: "Already expired".to_string(),
        category: "plan_approval".to_string(),
        options: vec![DecisionOption {
            id: "approve".to_string(),
            label: "Approve".to_string(),
            description: None,
        }],
        requested_at: Utc::now() - Duration::hours(2),
        proposed_action: Some("govern.plan.approve".to_string()),
        target_path: None,
        target_repo: Some(detail_disk.summary.repo_path.clone()),
        scope: Some("workbranch.plan.approve".to_string()),
        candidate_sha: detail_disk.summary.head_sha.clone(),
        base_sha: None,
        consequences: None,
        authority_required: Some("human_plan_approval".to_string()),
        expires_at: Some(Utc::now() - Duration::minutes(5)),
        consent_channel: Some("local".to_string()),
        consent_url: None,
        cloud_request_id: None,
        expected_revision: None,
        authority_generation: None,
        resolved: false,
    });
    fs::write(
        &detail_path,
        serde_json::to_vec_pretty(&detail_disk).unwrap(),
    )
    .unwrap();

    let exp_resp = client
        .post(format!("{base}/v1/runs/{run_id}/decisions"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "decision_id": "dec_expired_01",
            "action": "approve",
            "actor": "alexhraber",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_resp.status(), reqwest::StatusCode::CONFLICT);
    let exp_json: serde_json::Value = exp_resp.json().await.unwrap();
    assert_eq!(exp_json["code"], "DECISION_EXPIRED");

    // 5. Pause the AwaitingApproval run -> HTTP 200, Interrupted, emits `run.paused`!
    let pause_resp = client
        .post(format!("{base}/v1/runs/{run_id}/pause"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "request_id": "req_pause_01",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(pause_resp.status(), reqwest::StatusCode::OK);
    let paused_body: serde_json::Value = pause_resp.json().await.unwrap();
    assert_eq!(paused_body["summary"]["state"], "interrupted");
    let events = runtime.read_events(repo.path(), &run_id, None).unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.event_type == event_types::RUN_PAUSED)
    );

    // 6. Approve the valid pending decision -> HTTP 200, Ready!
    let ok_resp = client
        .post(format!("{base}/v1/runs/{run_id}/decisions"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "decision_id": dec.decision_id,
            "action": "approve",
            "actor": "alexhraber",
            "request_id": "req_http_ok_01",
            "subject_rev": dec.candidate_sha,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
    let ok_body: serde_json::Value = ok_resp.json().await.unwrap();
    assert_eq!(ok_body["summary"]["state"], "ready");

    // 7. Re-submitting against an already-resolved decision with a NEW request_id -> 409 DECISION_ALREADY_RESOLVED!
    let resolved_resp = client
        .post(format!("{base}/v1/runs/{run_id}/decisions"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "decision_id": dec.decision_id,
            "action": "approve",
            "actor": "alexhraber",
            "request_id": "req_http_second_02",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resolved_resp.status(), reqwest::StatusCode::CONFLICT);
    let resolved_json: serde_json::Value = resolved_resp.json().await.unwrap();
    assert_eq!(resolved_json["code"], "DECISION_ALREADY_RESOLVED");

    // 8. Pausing a terminal Ready run -> HTTP 409 RUN_NOT_PAUSABLE without mutating state!
    let term_pause = client
        .post(format!("{base}/v1/runs/{run_id}/pause"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({ "repo": repo_str }))
        .send()
        .await
        .unwrap();
    assert_eq!(term_pause.status(), reqwest::StatusCode::CONFLICT);
    let term_json: serde_json::Value = term_pause.json().await.unwrap();
    assert_eq!(term_json["code"], "RUN_NOT_PAUSABLE");

    // 9. Handoff accept -> HTTP 200, HandedOff, emits `handoff.accepted`, idempotent replay + 409 conflict!
    let h_accept = client
        .post(format!("{base}/v1/runs/{run_id}/handoff"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "handoff_id": "hnd_01",
            "action": "accept",
            "actor": "alexhraber",
            "comment": "Ship it",
            "request_id": "req_hnd_01",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(h_accept.status(), reqwest::StatusCode::OK);
    let h_body: serde_json::Value = h_accept.json().await.unwrap();
    assert_eq!(h_body["summary"]["state"], "handed_off");
    let h_events = runtime.read_events(repo.path(), &run_id, None).unwrap();
    assert!(
        h_events
            .iter()
            .any(|e| e.event_type == event_types::HANDOFF_ACCEPTED)
    );

    // Idempotent replay of handoff request_id -> HTTP 200!
    let h_replay = client
        .post(format!("{base}/v1/runs/{run_id}/handoff"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "handoff_id": "hnd_01",
            "action": "accept",
            "actor": "alexhraber",
            "comment": "Ship it",
            "request_id": "req_hnd_01",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(h_replay.status(), reqwest::StatusCode::OK);

    // Conflicting handoff request_id -> HTTP 409 REQUEST_ID_CONFLICT!
    let h_conflict = client
        .post(format!("{base}/v1/runs/{run_id}/handoff"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "handoff_id": "hnd_01",
            "action": "reject",
            "actor": "alexhraber",
            "request_id": "req_hnd_01",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(h_conflict.status(), reqwest::StatusCode::CONFLICT);
    let hc_json: serde_json::Value = h_conflict.json().await.unwrap();
    assert_eq!(hc_json["code"], "REQUEST_ID_CONFLICT");

    // 10. Handoff reject with a fresh request_id -> HTTP 200, Blocked, emits `handoff.rejected`!
    let h_reject = client
        .post(format!("{base}/v1/runs/{run_id}/handoff"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo_str,
            "handoff_id": "hnd_02",
            "action": "reject",
            "actor": "alexhraber",
            "comment": "Needs more tests",
            "request_id": "req_hnd_02",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(h_reject.status(), reqwest::StatusCode::OK);
    let hr_body: serde_json::Value = h_reject.json().await.unwrap();
    assert_eq!(hr_body["summary"]["state"], "blocked");
    let h_events2 = runtime.read_events(repo.path(), &run_id, None).unwrap();
    assert!(
        h_events2
            .iter()
            .any(|e| e.event_type == event_types::HANDOFF_REJECTED)
    );

    let _ = tx.send(());
    let _ = srv.await;
}

#[test]
fn ordinary_blocker_recovery_without_human_intervention_native_and_process() {
    // Operator impersonation MUST always fail closed!
    assert!(reject_operator_impersonation("operator").is_err());
    assert!(reject_operator_impersonation("OPERATOR").is_err());
    assert!(reject_operator_impersonation("pincher-agent").is_ok());

    // Recoverable vs irreducible classification:
    assert_eq!(
        detect_recoverable_blocker(&["OUT_OF_SYNC_SPECS: manifest outdated".to_string()]),
        Some("OUT_OF_SYNC_SPECS")
    );
    assert_eq!(
        detect_recoverable_blocker(&["SESSION_REQUIRED: acquire session".to_string()]),
        Some("SESSION_REQUIRED")
    );
    assert_eq!(
        detect_recoverable_blocker(&["EXECUTION_CUSTODY_STALE: renew lease".to_string()]),
        Some("EXECUTION_CUSTODY_STALE")
    );
    assert_eq!(
        detect_recoverable_blocker(&[
            "ACCEPTED_REPOSITORY_CONTRACT_CHANGED: policy changed".to_string()
        ]),
        None
    );
    assert_eq!(
        detect_recoverable_blocker(&["NEEDS_PLAN_APPROVAL: plan is draft".to_string()]),
        None
    );

    // Native adapter ordinary recovery:
    let native_repo = init_disposable_native_repo();
    let native_actor = "pincher-recover-native";
    let native = NativeDecapodAdapter::for_repo(native_repo.path(), native_actor);
    let n_task = native
        .create_and_claim_task(native_repo.path(), native_actor, "recover native", "test")
        .expect("native task");
    let n_wt = native
        .ensure_isolated_worktree(native_repo.path(), native_actor, &n_task.task_id, "recover")
        .expect("native worktree");

    let n_sess = native
        .recover_ordinary_blocker(
            native_repo.path(),
            &n_wt.worktree_path,
            native_actor,
            &n_task.task_id,
            "SESSION_REQUIRED",
        )
        .expect("native session recovery");
    assert!(n_sess.recovered);
    assert_eq!(n_sess.action_taken, "session.acquire");

    let n_lease = native
        .recover_ordinary_blocker(
            native_repo.path(),
            &n_wt.worktree_path,
            native_actor,
            &n_task.task_id,
            "EXECUTION_CUSTODY_STALE",
        )
        .expect("native lease recovery");
    assert!(n_lease.recovered);
    assert_eq!(n_lease.action_taken, "todo.renew_lease");

    let n_irred = native
        .recover_ordinary_blocker(
            native_repo.path(),
            &n_wt.worktree_path,
            native_actor,
            &n_task.task_id,
            "ACCEPTED_REPOSITORY_CONTRACT_CHANGED",
        )
        .expect("native irreducible must not error, must return recovered=false");
    assert!(!n_irred.recovered);
    assert_eq!(n_irred.action_taken, "none");

    // Process adapter ordinary recovery (strictly via external `decapod` binary, ZERO native fallback!):
    let Some(binary) = require_external_decapod_for_test() else {
        return;
    };
    let proc_repo = init_disposable_full_process_repo(&binary);
    let proc_actor = "pincher-recover-process";
    let pw = acquire_process_session(&binary, proc_repo.path(), proc_actor);
    let proc_adapter = ProcessDecapodAdapter::for_repo(proc_repo.path(), proc_actor)
        .with_binary(&binary)
        .with_session_password(Some(pw));
    let p_task = proc_adapter
        .create_and_claim_task(proc_repo.path(), proc_actor, "recover process", "test")
        .expect("process task");
    let p_wt = proc_adapter
        .ensure_isolated_worktree(proc_repo.path(), proc_actor, &p_task.task_id, "recover")
        .expect("process worktree");

    let p_specs = proc_adapter
        .recover_ordinary_blocker(
            proc_repo.path(),
            &p_wt.worktree_path,
            proc_actor,
            &p_task.task_id,
            "OUT_OF_SYNC_SPECS",
        )
        .expect("process specs.refresh recovery");
    assert!(p_specs.recovered);
    assert_eq!(p_specs.action_taken, "specs.refresh");

    let p_sess = proc_adapter
        .recover_ordinary_blocker(
            proc_repo.path(),
            &p_wt.worktree_path,
            proc_actor,
            &p_task.task_id,
            "SESSION_REQUIRED",
        )
        .expect("process session recovery");
    assert!(p_sess.recovered);
    assert_eq!(p_sess.action_taken, "session.acquire");

    let p_lease = proc_adapter
        .recover_ordinary_blocker(
            proc_repo.path(),
            &p_wt.worktree_path,
            proc_actor,
            &p_task.task_id,
            "EXECUTION_CUSTODY_STALE",
        )
        .expect("process lease recovery");
    assert!(p_lease.recovered);
    assert_eq!(p_lease.action_taken, "todo.renew_lease");

    let p_irred = proc_adapter
        .recover_ordinary_blocker(
            proc_repo.path(),
            &p_wt.worktree_path,
            proc_actor,
            &p_task.task_id,
            "ACCEPTED_REPOSITORY_CONTRACT_CHANGED",
        )
        .expect("process irreducible returns recovered=false");
    assert!(!p_irred.recovered);
    assert_eq!(p_irred.action_taken, "none");

    // Ensure workbranch governance file was never tampered with for self-approval:
    let plan = governance_document::read_section(&p_wt.worktree_path, "plan")
        .unwrap()
        .expect("plan section exists");
    assert_ne!(
        plan.get("state").and_then(|v| v.as_str()),
        Some("APPROVED"),
        "ordinary blocker recovery must NEVER self-approve workbranch plan"
    );
}

#[cfg(unix)]
fn write_policy_consume_stub(dir: &Path, log_path: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let stub = dir.join("fake-decapod-policy-consume.sh");
    let script = format!(
        "#!/bin/sh\nset -eu\nHEAD_SHA=$(git rev-parse HEAD 2>/dev/null || echo none)\nprintf 'AGENT=%s\\nHEAD=%s\\nARGS=%s\\n---\\n' \"${{DECAPOD_AGENT_ID:-}}\" \"$HEAD_SHA\" \"$*\" >> \"{}\"\nprintf '{{\"status\":\"ok\",\"consumed\":true}}\\n'\n",
        log_path.display()
    );
    fs::write(&stub, script).expect("write policy consume stub");
    let mut perms = fs::metadata(&stub).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&stub, perms).expect("chmod +x stub");
    stub
}

#[test]
fn propodus_portal_deeplink_matches_admin_js_contract() {
    let req_uuid = "11111111-2222-4333-8444-555555555555";
    assert_eq!(
        build_cloud_portal_consent_url(
            "https://decapodlabs.ai/darkmatter",
            Some(req_uuid),
            Some("org-559/repo-a"),
        ),
        format!(
            "https://decapodlabs.ai/darkmatter/?governance_request={req_uuid}&project_id=org-559%2Frepo-a"
        )
    );
    assert_eq!(
        build_cloud_portal_consent_url("https://decapodlabs.ai/darkmatter/", Some(req_uuid), None,),
        format!("https://decapodlabs.ai/darkmatter/?governance_request={req_uuid}")
    );
    assert_eq!(
        build_cloud_portal_consent_url("https://cloud.decapod.test/", None, None),
        "https://cloud.decapod.test/"
    );

    // Also verify extract_irreducible_gate with Cloud config WITHOUT repo_id and WITH local config.
    let cloud_repo = TempDir::new().unwrap();
    fs::create_dir_all(cloud_repo.path().join(".decapod")).unwrap();
    fs::write(
        cloud_repo.path().join(".decapod/config.toml"),
        "[cloud]\nenabled = true\nportal_url = \"https://decapodlabs.ai/darkmatter/\"\n",
    )
    .unwrap();

    let local_repo = TempDir::new().unwrap();
    fs::create_dir_all(local_repo.path().join(".decapod")).unwrap();
    fs::write(
        local_repo.path().join(".decapod/config.toml"),
        "[repo]\nmode = \"local\"\n",
    )
    .unwrap();

    let fake_detail = pincher::host_contract::RunDetail {
        summary: pincher::host_contract::RunSummary {
            schema_version: pincher::host_contract::HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            run_id: "run_deeplink_01".to_string(),
            intent_id: "int_deeplink_01".to_string(),
            intent: "Update proof contract".to_string(),
            state: HostRunState::AwaitingApproval,
            source_type: pincher::host_contract::HostSourceType::Decapod,
            freshness: HostFreshness::Fresh,
            authoritative: false,
            authority_status: AuthorityStatus::Blocked,
            proof_applicability: ProofApplicability::Missing,
            publication_ready: false,
            validation_scope: Some("blocked".to_string()),
            kernel_receipt_id: None,
            kernel_receipt_sha256: None,
            repo_path: cloud_repo.path().to_string_lossy().to_string(),
            worktree_path: None,
            branch: Some("agent/pincher/todo_01".to_string()),
            head_sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            candidate_tree_sha: None,
            accepted_base_sha: Some("1111111111111111111111111111111111111111".to_string()),
            expected_base_sha: None,
            path_scope: Vec::new(),
            boundary_verified: None,
            agent_id: "pincher-deeplink".to_string(),
            todo_id: Some("todo_01".to_string()),
            work_unit_id: None,
            transport: "native_library".to_string(),
            request_mode: pincher::host_contract::RequestMode::GovernedChange,
            selection_context: None,
            comparison_context: None,
            inference_binding: None,
            active_target: None,
            disposition: None,
            outcome_state: Some(pincher::host_contract::AutonomousOutcomeState::ExternalBlocked),
            pending_decisions: 0,
            denied_actions: 0,
            validation_passed: Some(false),
            proof_verified: Some(false),
            event_count: 0,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            error_message: None,
        },
        messages: vec![],
        pending_decisions: vec![],
        decision_receipts: vec![],
        denied_actions: vec![],
        validations: vec![],
        proofs: vec![],
        modified_files: vec![],
        comparisons: vec![],
        assessments: vec![],
        inquisition_capsule: None,
        handoff_envelopes: vec![],
        resource_meters: vec![],
        tool_guard_audits: vec![],
        tool_effect_receipts: vec![],
        orchestration_route: None,
        concise_lifecycle: None,
        usage_posture: None,
        session_observation: None,
        last_assistant_message: None,
    };

    let fake_outcome = pincher::kernel_adapter::CheckpointValidationOutcome {
        candidate_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        candidate_tree_sha: None,
        accepted_base_sha: Some("1111111111111111111111111111111111111111".to_string()),
        checkpoint_id: None,
        validation: pincher::host_contract::ValidationRecord {
            validation_id: "val_deeplink".to_string(),
            kernel_receipt_id: None,
            kernel_receipt_sha256: None,
            validation_scope: Some("blocked".to_string()),
            publication_ready: false,
            passed: false,
            candidate_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            candidate_tree_sha: None,
            accepted_base_sha: Some("1111111111111111111111111111111111111111".to_string()),
            authority_status: AuthorityStatus::Blocked,
            proof_applicability: ProofApplicability::Missing,
            outcome_state: pincher::host_contract::AutonomousOutcomeState::Denied,
            pass_count: 0,
            fail_count: 1,
            failures: vec![format!(
                "ACCEPTED_REPOSITORY_CONTRACT_CHANGED: transition_id={req_uuid}, scope=repo.pr-readiness.v1, base=1111111111111111111111111111111111111111, head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            )],
            checks: vec![],
            source_type: pincher::host_contract::HostSourceType::Decapod,
            freshness: HostFreshness::Fresh,
            validated_at: Utc::now(),
        },
        proof: pincher::host_contract::ProofRecord {
            proof_id: "prf_deeplink".to_string(),
            kernel_receipt_id: None,
            kernel_receipt_sha256: None,
            validation_scope: Some("blocked".to_string()),
            publication_ready: false,
            verified: false,
            candidate_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            candidate_tree_sha: None,
            accepted_base_sha: Some("1111111111111111111111111111111111111111".to_string()),
            authority_status: AuthorityStatus::Blocked,
            proof_applicability: ProofApplicability::Missing,
            checkpoint_id: None,
            evidence_refs: vec![],
            source_type: pincher::host_contract::HostSourceType::Decapod,
            freshness: HostFreshness::Fresh,
            verified_at: Utc::now(),
        },
    };

    let cloud_gate = extract_irreducible_gate(cloud_repo.path(), &fake_detail, &fake_outcome)
        .expect("cloud gate");
    assert_eq!(
        cloud_gate.consent_url.as_deref(),
        Some(format!("https://decapodlabs.ai/darkmatter/?governance_request={req_uuid}").as_str())
    );
    assert!(
        !cloud_gate
            .consent_url
            .as_deref()
            .unwrap()
            .contains("/approvals/")
    );

    // Under Decapod v0.185.0 (#28), ordinary local ACCEPTED_REPOSITORY_CONTRACT_CHANGED
    // is machine-adjudicated and MUST NOT be routed to a local passkey/WebAuthn or
    // human approval gate.
    assert!(
        extract_irreducible_gate(local_repo.path(), &fake_detail, &fake_outcome).is_none(),
        "local ACCEPTED_REPOSITORY_CONTRACT_CHANGED must not route to human passkey/WebAuthn gate"
    );

    // Explicit POLICY_TRANSITION_REQUIRED on a local repo still emits a typed
    // PendingDecision without referencing removed local_webauthn or CLI handoffs.
    let mut explicit_policy_outcome = fake_outcome.clone();
    explicit_policy_outcome.validation.failures = vec![format!(
        "POLICY_TRANSITION_REQUIRED: transition_id={req_uuid}, scope=repo.pr-readiness.v1, base=1111111111111111111111111111111111111111, head=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    )];
    let local_gate =
        extract_irreducible_gate(local_repo.path(), &fake_detail, &explicit_policy_outcome)
            .expect("explicit local POLICY_TRANSITION_REQUIRED gate");
    assert_eq!(local_gate.consent_channel.as_deref(), Some("local"));
    assert_eq!(local_gate.consent_url, None);
    assert!(!local_gate.rationale.contains("local_webauthn"));
    assert!(
        !local_gate
            .rationale
            .contains("decapod govern policy request")
    );
    assert!(!local_gate.rationale.contains("DECAPOD_AGENT_ID=operator"));
    assert!(!local_gate.rationale.contains("ssh-keygen"));
}

#[cfg(unix)]
#[test]
fn consume_decision_invokes_policy_consume_before_validation_for_v1_v2_and_cloud() {
    let repo = init_disposable_native_repo();
    let scratch = TempDir::new().unwrap();
    let actor = "pincher-policy-consume-native";
    let log_path = scratch.path().join("policy_consume_calls.log");
    let stub_bin = write_policy_consume_stub(scratch.path(), &log_path);

    let adapter = NativeDecapodAdapter::for_repo(repo.path(), actor)
        .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher")))
        .with_policy_cli_binary(&stub_bin);
    let task = adapter
        .create_and_claim_task(repo.path(), actor, "consume policy receipts", "test #2294")
        .expect("create task");
    let wt = adapter
        .ensure_isolated_worktree(repo.path(), actor, &task.task_id, "policy-consume")
        .expect("worktree");
    adapter
        .approve_workbranch_plan(&wt.worktree_path)
        .expect("approve plan");

    let transition_hex64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    // 1. Ed25519 v1 receipt envelope + explicit 64-hex transition_id
    let pre_v1_head = run_git(&wt.worktree_path, &["rev-parse", "HEAD"]);
    fs::write(wt.worktree_path.join("v1.txt"), "v1 receipt change\n").unwrap();
    let v1_envelope =
        r#"{"schema_version":1,"signature_scheme":"ed25519","transition_id":"0123"}"#.to_string();
    let local_decision = PendingDecision {
        decision_id: "dec_v1_01".to_string(),
        run_id: "run_consume_01".to_string(),
        title: "Contract transition".to_string(),
        rationale: "Requires signed receipt".to_string(),
        category: "repository_contract_transition".to_string(),
        options: vec![],
        requested_at: Utc::now(),
        proposed_action: Some("repository.contract.transition".to_string()),
        target_path: None,
        target_repo: Some(repo.path().to_string_lossy().to_string()),
        scope: Some("repo.pr-readiness.v1".to_string()),
        candidate_sha: Some(pre_v1_head.clone()),
        base_sha: None,
        consequences: None,
        authority_required: Some("maintainer_repository_contract_transition".to_string()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        consent_channel: Some("local".to_string()),
        consent_url: None,
        cloud_request_id: Some(transition_hex64.to_string()),
        expected_revision: Some(1),
        authority_generation: Some(1),
        resolved: false,
    };
    let v1_receipt = DecisionReceipt {
        receipt_id: "rcpt_v1_01".to_string(),
        receipt_sha256: None,
        decision_id: "dec_v1_01".to_string(),
        run_id: "run_consume_01".to_string(),
        action: "approve".to_string(),
        comment: None,
        actor: "alexhraber".to_string(),
        subject_rev: Some(pre_v1_head.clone()),
        operation: Some("repository.contract.transition".to_string()),
        scope: Some("repo.pr-readiness.v1".to_string()),
        custody_id: Some(task.task_id.clone()),
        request_id: Some("req_v1".to_string()),
        authority_basis: Some("signed_policy_receipt".to_string()),
        external_decision_id: None,
        policy_receipt_envelope: Some(v1_envelope.clone()),
        authority_generation: Some(1),
        expires_at: None,
        canonical_ack_sha256: None,
        intent_id: None,
        session_id: None,
        work_unit_id: None,
        freshness: HostFreshness::Fresh,
        decided_at: Utc::now(),
    };
    let v1_out = adapter
        .consume_decision_and_execute(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            &local_decision,
            &v1_receipt,
            false,
        )
        .expect("v1 receipt consume_decision_and_execute");
    assert!(v1_out.executed);
    assert_eq!(v1_out.action_taken, "policy.consume_and_validate");
    let post_v1_head = run_git(&wt.worktree_path, &["rev-parse", "HEAD"]);
    assert_ne!(
        pre_v1_head, post_v1_head,
        "checkpoint_and_validate should commit after policy consume"
    );

    // 2. Obsolete WebAuthn v2 passkey receipt envelope MUST fail closed (#28 / Decapod v0.185.0)
    let v2_envelope =
        r#"{"schema_version":2,"signature_scheme":"webauthn_es256","origin":"http://127.0.0.1:41234"}"#
            .to_string();
    let mut v2_decision = local_decision.clone();
    v2_decision.decision_id = "dec_v2_01".to_string();
    v2_decision.cloud_request_id = None;
    let mut v2_receipt = v1_receipt.clone();
    v2_receipt.receipt_id = "rcpt_v2_01".to_string();
    v2_receipt.decision_id = "dec_v2_01".to_string();
    v2_receipt.authority_basis = Some("local_webauthn".to_string());
    v2_receipt.policy_receipt_envelope = Some(v2_envelope);
    let v2_err = adapter
        .consume_decision_and_execute(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            &v2_decision,
            &v2_receipt,
            false,
        )
        .expect_err("removed WebAuthn v2 passkey receipt must fail closed");
    assert!(
        v2_err.to_string().contains("WEBAUTHN_CEREMONY_UNSUPPORTED"),
        "err={v2_err}"
    );

    // 3. Verified Cloud decision (--cloud-decision-id)
    let pre_cloud_head = run_git(&wt.worktree_path, &["rev-parse", "HEAD"]);
    fs::write(
        wt.worktree_path.join("cloud.txt"),
        "cloud decision change\n",
    )
    .unwrap();
    let cloud_uuid = "22222222-3333-4444-8555-666666666666";
    let mut cloud_decision = local_decision.clone();
    cloud_decision.decision_id = "dec_cloud_01".to_string();
    cloud_decision.consent_channel = Some("cloud_portal".to_string());
    cloud_decision.cloud_request_id = Some(cloud_uuid.to_string());
    let mut cloud_receipt = v1_receipt.clone();
    cloud_receipt.receipt_id = "rcpt_cloud_01".to_string();
    cloud_receipt.decision_id = "dec_cloud_01".to_string();
    cloud_receipt.authority_basis = Some("cloud_verified_decision".to_string());
    cloud_receipt.external_decision_id = Some(cloud_uuid.to_string());
    cloud_receipt.policy_receipt_envelope = None;
    let cloud_out = adapter
        .consume_decision_and_execute(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            &cloud_decision,
            &cloud_receipt,
            false,
        )
        .expect("cloud decision consume_decision_and_execute");
    assert!(cloud_out.executed);
    assert_eq!(cloud_out.action_taken, "policy.consume_and_validate");

    // Verify both valid invocations (v1 Ed25519 + verified Cloud) logged in order,
    // under basic-trust agent identity, and executed BEFORE checkpoint_and_validate
    // committed each change (and rejected WebAuthn v2 NEVER invoked the CLI)!
    let log = fs::read_to_string(&log_path).expect("read consume log");
    let entries: Vec<&str> = log
        .split("---\n")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(
        entries.len(),
        2,
        "expected 2 consume invocations (v1 + cloud; webauthn v2 rejected), got:\n{log}"
    );

    assert!(entries[0].contains(&format!("AGENT={actor}")));
    assert!(entries[0].contains(&format!("HEAD={pre_v1_head}")));
    assert!(entries[0].contains(&format!(
        "ARGS=govern policy consume --scope repo.pr-readiness.v1 --transition-id {transition_hex64} --receipt {v1_envelope} --format json"
    )));

    assert!(entries[1].contains(&format!("AGENT={actor}")));
    assert!(entries[1].contains(&format!("HEAD={pre_cloud_head}")));
    assert!(entries[1].contains(&format!(
        "ARGS=govern policy consume --scope repo.pr-readiness.v1 --cloud-decision-id {cloud_uuid} --format json"
    )));
    assert!(!log.contains("AGENT=operator"));

    // 4. Verify --cloud-lookup argument generation when authority_basis = cloud_lookup
    let mut lookup_receipt = cloud_receipt.clone();
    lookup_receipt.authority_basis = Some("cloud_lookup".to_string());
    lookup_receipt.external_decision_id = None;
    let (carrier, scope, args) =
        build_policy_consume_args(&cloud_decision, &lookup_receipt).expect("cloud lookup args");
    assert_eq!(carrier, PolicyConsumeCarrier::CloudLookup);
    assert_eq!(scope, "repo.pr-readiness.v1");
    assert_eq!(
        args,
        vec![
            "govern",
            "policy",
            "consume",
            "--scope",
            "repo.pr-readiness.v1",
            "--cloud-lookup",
            "--format",
            "json"
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn contract_transition_refuses_bare_unverified_approval_fail_closed() {
    let repo = init_disposable_native_repo();
    let cache = TempDir::new().unwrap();
    let actor = "pincher-failclosed-contract";
    let log_path = cache.path().join("must_not_run.log");
    let stub_bin = write_policy_consume_stub(cache.path(), &log_path);

    let adapter = NativeDecapodAdapter::for_repo(repo.path(), actor)
        .with_worker_binary(PathBuf::from(env!("CARGO_BIN_EXE_pincher")))
        .with_policy_cli_binary(&stub_bin);
    let task = adapter
        .create_and_claim_task(repo.path(), actor, "failclosed contract", "test #2294")
        .expect("task");
    let wt = adapter
        .ensure_isolated_worktree(repo.path(), actor, &task.task_id, "failclosed")
        .expect("wt");

    let local_decision = PendingDecision {
        decision_id: "dec_bare_local".to_string(),
        run_id: "run_bare_01".to_string(),
        title: "Local contract transition".to_string(),
        rationale: "Needs local_webauthn receipt".to_string(),
        category: "repository_contract_transition".to_string(),
        options: vec![],
        requested_at: Utc::now(),
        proposed_action: Some("repository.contract.transition".to_string()),
        target_path: None,
        target_repo: Some(repo.path().to_string_lossy().to_string()),
        scope: Some("repo.pr-readiness.v1".to_string()),
        candidate_sha: Some(run_git(&wt.worktree_path, &["rev-parse", "HEAD"])),
        base_sha: None,
        consequences: None,
        authority_required: Some("maintainer_repository_contract_transition".to_string()),
        expires_at: Some(Utc::now() + Duration::hours(1)),
        consent_channel: Some("local".to_string()),
        consent_url: None,
        cloud_request_id: None,
        expected_revision: Some(1),
        authority_generation: Some(1),
        resolved: false,
    };

    let bare_receipt = DecisionReceipt {
        receipt_id: "rcpt_bare_01".to_string(),
        receipt_sha256: None,
        decision_id: "dec_bare_local".to_string(),
        run_id: "run_bare_01".to_string(),
        action: "approve".to_string(),
        comment: Some("Bare UI click".to_string()),
        actor: "alexhraber".to_string(),
        subject_rev: local_decision.candidate_sha.clone(),
        operation: Some("repository.contract.transition".to_string()),
        scope: Some("repo.pr-readiness.v1".to_string()),
        custody_id: Some(task.task_id.clone()),
        request_id: Some("req_bare_01".to_string()),
        authority_basis: Some("local_human_decision".to_string()),
        external_decision_id: None,
        policy_receipt_envelope: None,
        authority_generation: Some(1),
        expires_at: None,
        canonical_ack_sha256: None,
        intent_id: None,
        session_id: None,
        work_unit_id: None,
        freshness: HostFreshness::Fresh,
        decided_at: Utc::now(),
    };

    // 1. Direct kernel call on local contract transition WITHOUT receipt MUST FAIL CLOSED
    //    without routing to removed local_webauthn or `decapod govern policy request`.
    let local_err = adapter
        .consume_decision_and_execute(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            &local_decision,
            &bare_receipt,
            false,
        )
        .expect_err("bare local approval without receipt must fail closed");
    let local_msg = local_err.to_string();
    assert!(
        local_msg.contains("LOCAL_AUTHORITY_RECEIPT_REQUIRED"),
        "err={local_msg}"
    );
    assert!(!local_msg.contains("local_webauthn"), "err={local_msg}");
    assert!(
        !local_msg.contains("decapod govern policy request"),
        "err={local_msg}"
    );

    // 2. Direct kernel call on cloud_portal contract transition WITHOUT verified Cloud proof MUST FAIL CLOSED.
    let mut cloud_decision = local_decision.clone();
    cloud_decision.decision_id = "dec_bare_cloud".to_string();
    cloud_decision.consent_channel = Some("cloud_portal".to_string());
    let cloud_err = adapter
        .consume_decision_and_execute(
            repo.path(),
            &wt.worktree_path,
            actor,
            &task.task_id,
            &cloud_decision,
            &bare_receipt,
            false,
        )
        .expect_err("bare cloud_portal approval without verified Cloud proof must fail closed");
    assert!(
        cloud_err.to_string().contains("CLOUD_AUTHORITY_UNVERIFIED"),
        "err={cloud_err}"
    );

    // 3. Operator impersonation MUST ALWAYS FAIL CLOSED.
    let op_adapter =
        NativeDecapodAdapter::for_repo(repo.path(), "operator").with_policy_cli_binary(&stub_bin);
    let op_err = op_adapter
        .consume_decision_and_execute(
            repo.path(),
            &wt.worktree_path,
            "operator",
            &task.task_id,
            &local_decision,
            &bare_receipt,
            false,
        )
        .expect_err("operator impersonation must fail closed");
    assert!(
        op_err.to_string().contains("OPERATOR_IMPERSONATION_DENIED"),
        "err={op_err}"
    );

    // Confirm policy consume stub was NEVER invoked for any unverified/rejected path!
    assert!(
        !log_path.exists(),
        "policy consume CLI must never run on rejected bare/operator approvals"
    );

    // 4. End-to-end PincherRuntime::apply_decision_with_options rejects bare local contract click with 403!
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["Requesting contract review".to_string()],
        tool_calls: vec![ModelToolCall {
            id: "call_local_req".to_string(),
            name: "request_human_decision".to_string(),
            arguments_json: serde_json::json!({
                "title": "Confirm contract",
                "rationale": "Awaiting local_webauthn approval",
            })
            .to_string(),
        }],
    }]));
    let runtime = PincherRuntime::new(
        Arc::new(adapter),
        provider,
        RunEventStore::new(cache.path().to_path_buf()),
        actor,
    );
    let mut start_opts = StartIntentOptions::new(repo.path(), "Update contract locally");
    start_opts.plan_approved = true;
    start_opts.agent_id = Some(actor.to_string());
    let mut paused = runtime.run_intent(start_opts).await.expect("run_intent");

    let mut local_contract_dec = local_decision.clone();
    local_contract_dec.run_id = paused.summary.run_id.clone();
    local_contract_dec.candidate_sha = paused.summary.head_sha.clone();
    paused.pending_decisions.clear();
    paused.pending_decisions.push(local_contract_dec.clone());
    paused.summary.pending_decisions = 1;
    let store = RunEventStore::new(cache.path().to_path_buf());
    store
        .save_observation_snapshot(repo.path(), &paused)
        .unwrap();

    let rt_err = runtime
        .apply_decision_with_options(
            repo.path(),
            &paused.summary.run_id,
            &local_contract_dec.decision_id,
            "approve",
            Some("Bare local UI click".to_string()),
            "alexhraber",
            ApplyDecisionOptions::default(),
        )
        .await
        .expect_err("bare local contract approval must fail closed at runtime boundary");
    let ae = rt_err
        .downcast_ref::<RuntimeActionError>()
        .expect("RuntimeActionError");
    assert_eq!(ae.kind, RuntimeActionErrorKind::Forbidden);
    assert_eq!(ae.code, "LOCAL_AUTHORITY_RECEIPT_REQUIRED");
    assert!(!ae.message.contains("local_webauthn"));
    assert!(!ae.message.contains("decapod govern policy request"));
}
