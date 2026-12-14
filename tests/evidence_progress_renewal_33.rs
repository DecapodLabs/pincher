use pincher::host_contract::{
    HostRunState, IndependentAssessment, ProgressDeltaKind, ProgressObservationKind, RunEventStore,
    event_types, qualify_progress_delta, reconcile_context_renewal,
};
use pincher::kernel_adapter::{GovernanceKernel, NativeDecapodAdapter};
use pincher::provider::{ModelToolCall, ScriptedProvider, ScriptedTurn};
use pincher::runtime::{PincherRuntime, StartIntentOptions};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

fn init_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["init", "-b", "main"])
            .status()
            .unwrap()
            .success()
    );
    for args in [
        ["config", "user.name", "Pincher Progress Test"],
        ["config", "user.email", "progress@example.com"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(root.join("app.txt"), "v1\n").unwrap();
    let kernel = NativeDecapodAdapter::new("pincher-prog-init");
    kernel.ensure_local_repo_initialized(root, true).unwrap();
    fs::write(
        root.join(".decapod/config.toml"),
        "schema_version = \"1.0.0\"\n[repo]\nbackend = \"local\"\nbase_branch = \"main\"\nmode = \"local\"\n",
    )
    .unwrap();
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["add", "."])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "init"])
            .status()
            .unwrap()
            .success()
    );
    dir
}

#[test]
fn progress_qualification_and_context_renewal_reconciliation_invariants_33() {
    // Identical retry without new verified fact/criterion/blocker -> NoProgressUnchangedRetry.
    assert_eq!(
        qualify_progress_delta(Some("fp-1"), "fp-1", false, false, false, false),
        ProgressDeltaKind::NoProgressUnchangedRetry
    );
    // New verified fact or closed criterion or new blocker -> genuine progress!
    assert_eq!(
        qualify_progress_delta(Some("fp-1"), "fp-1", true, false, false, false),
        ProgressDeltaKind::NewVerifiedFact
    );
    assert_eq!(
        qualify_progress_delta(Some("fp-1"), "fp-2", false, true, false, false),
        ProgressDeltaKind::CriterionClosed
    );
    assert_eq!(
        qualify_progress_delta(Some("fp-1"), "fp-2", false, false, false, true),
        ProgressDeltaKind::ConcreteNewBlocker
    );

    // Context renewal accepts matching canonical custody and preserves skipped_completed_effects.
    let ok = reconcile_context_renewal(
        "ren-ok",
        "interruption",
        Some("code_33".to_string()),
        Some("1111111111111111111111111111111111111111"),
        Some("1111111111111111111111111111111111111111"),
        Some("2222222222222222222222222222222222222222"),
        Some("2222222222222222222222222222222222222222"),
        vec!["app.txt".to_string()],
        vec!["cargo-test".to_string()],
        vec!["ev:1".to_string()],
        3,
    );
    assert!(!ok.stale_context_rejected);
    assert_eq!(ok.skipped_completed_effects, 3);

    // Stale worktree HEAD rejected fail-closed!
    let stale_head = reconcile_context_renewal(
        "ren-stale-head",
        "resume",
        Some("code_33".to_string()),
        Some("1111111111111111111111111111111111111111"),
        Some("1111111111111111111111111111111111111111"),
        Some("2222222222222222222222222222222222222222"),
        Some("3333333333333333333333333333333333333333"),
        vec![],
        vec![],
        vec![],
        1,
    );
    assert!(stale_head.stale_context_rejected);
    assert!(
        stale_head
            .stale_reason
            .as_deref()
            .unwrap()
            .contains("STALE_CONTEXT_REJECTED")
    );

    // Ensure new event types are registered in `event_types::ALL`.
    assert!(event_types::ALL.contains(&event_types::PROGRESS_OBSERVED));
    assert!(event_types::ALL.contains(&event_types::CONTEXT_RENEWED));
    assert!(event_types::ALL.contains(&event_types::ASSESSMENT_OBSERVED));
    let _ = ProgressObservationKind::RiskFirstExperiment;
}

#[tokio::test]
async fn interrupted_run_context_renewal_stale_rejection_idempotency_and_assessment_no_false_ready_33()
 {
    let repo = init_repo();
    let cache = TempDir::new().unwrap();
    let store = RunEventStore::new(cache.path());
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-prog-33"));

    let write_tc = ModelToolCall {
        id: "tc_write_1".to_string(),
        name: "write_file".to_string(),
        arguments_json: serde_json::json!({
            "path": "app.txt",
            "content": "v2\n"
        })
        .to_string(),
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: writes app.txt once.
        ScriptedTurn::Response {
            deltas: vec!["Implementing update".to_string()],
            tool_calls: vec![write_tc.clone()],
        },
        // Turn 2: completes turn cleanly (non-authoritative; NOT Ready without Decapod proof!).
        ScriptedTurn::Response {
            deltas: vec!["Done writing app.txt".to_string()],
            tool_calls: vec![],
        },
        // Turn 3 (on resume): replays exact same write_tc -> idempotent skip, zero duplicate effect!
        ScriptedTurn::Response {
            deltas: vec!["Resuming after renewal".to_string()],
            tool_calls: vec![write_tc],
        },
        ScriptedTurn::Response {
            deltas: vec!["Continued cleanly without duplicate effect.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let runtime = PincherRuntime::new(kernel, provider, store.clone(), "pincher-prog-33");
    let mut opts = StartIntentOptions::new(repo.path(), "Update app.txt with bounded recovery");
    opts.run_project_tests = false;
    let detail = runtime.run_intent(opts).await.unwrap();
    let run_id = detail.summary.run_id.clone();

    // Provider completion message NEVER grants authoritative Ready!
    assert_ne!(detail.summary.state, HostRunState::Ready);
    assert!(!detail.summary.publication_ready);

    // Record an independent assessment with grants_readiness=true attempted -> forced to false, NEVER grants Ready!
    let after_assessment = runtime
        .record_independent_assessment(
            repo.path(),
            &run_id,
            IndependentAssessment {
                assessment_id: "ass-33-1".to_string(),
                subject_sha: detail.summary.head_sha.clone(),
                criterion: Some("unit-check".to_string()),
                kind: "independent_check".to_string(),
                result: "passed".to_string(),
                applicability: "current".to_string(),
                evidence_refs: vec!["check:unit-1".to_string()],
                limitations: vec!["Does not replace Decapod validation".to_string()],
                supersedes_assessment_id: None,
                grants_readiness: true,
            },
        )
        .unwrap();
    assert_ne!(after_assessment.summary.state, HostRunState::Ready);
    assert!(!after_assessment.summary.publication_ready);

    // Resume on matching HEAD -> emits context.renewed with skipped_completed_effects >= 1 and replays idempotently!
    let resumed = runtime
        .resume_run(repo.path(), &run_id, None)
        .await
        .unwrap();
    assert_ne!(resumed.summary.state, HostRunState::Ready);
    let evs = store.read_events(repo.path(), &run_id, None).unwrap();
    assert!(evs.iter().any(|e| {
        e.event_type == event_types::ASSESSMENT_OBSERVED
            && e.payload.get("grants_readiness").and_then(|v| v.as_bool()) == Some(false)
    }));
    assert!(evs.iter().any(|e| {
        e.event_type == event_types::CONTEXT_RENEWED
            && e.payload
                .get("skipped_completed_effects")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                >= 1
            && e.payload
                .get("stale_context_rejected")
                .and_then(|v| v.as_bool())
                == Some(false)
    }));
    assert!(evs.iter().any(|e| {
        e.event_type == event_types::TOOL_FINISHED
            && e.payload.get("idempotent_replay").and_then(|v| v.as_bool()) == Some(true)
    }));

    // Now advance the worktree HEAD externally -> resume MUST reject stale context fail-closed!
    let wt = Path::new(resumed.summary.worktree_path.as_deref().unwrap());
    fs::write(wt.join("external_drift.txt"), "external commit\n").unwrap();
    assert!(
        Command::new("git")
            .current_dir(wt)
            .args(["add", "external_drift.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(wt)
            .args(["commit", "-m", "external drift"])
            .status()
            .unwrap()
            .success()
    );

    let err = runtime
        .resume_run(repo.path(), &run_id, None)
        .await
        .expect_err("stale worktree HEAD must be rejected on resume");
    assert!(
        err.to_string().contains("STALE_CONTEXT_REJECTED"),
        "unexpected error: {err}"
    );
}
