use axum::http::StatusCode;
use pincher::host_contract::{
    HostEvent, HostFreshness, HostRunState, HostSourceType, INIT_REPO_RECEIPT_SCHEMA_VERSION,
    InitRepoReceipt, ObservationCoverageStatus, ObservationPublicationDisposition,
    ObservationPublicationReceipt, ObservationPublicationTransition, RepoBackendClassification,
    RepoDirectoryState, RunEventStore, event_types, reconcile_observation_publication_receipt,
};
use pincher::kernel_adapter::{
    NativeDecapodAdapter, classify_repo_config_toml, inspect_repo_directory_state,
    verify_effective_backend_parity,
};
use pincher::provider::{ScriptedProvider, ScriptedTurn, SecretString};
use pincher::runtime::{PincherRuntime, StartIntentOptions};
use pincher::server::{ServerState, serve_on_listener};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn make_git_repo_with_config(config_toml: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    let status = Command::new("git")
        .current_dir(root)
        .args(["init", "-b", "main"])
        .status()
        .expect("git init");
    assert!(status.success());

    for args in [
        ["config", "user.name", "Pincher Test"],
        ["config", "user.email", "pincher-test@example.com"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .expect("git config")
                .success()
        );
    }

    fs::create_dir_all(root.join(".decapod")).unwrap();
    fs::write(root.join(".decapod").join("config.toml"), config_toml).unwrap();
    fs::write(root.join("README.md"), "# Test Repo\n").unwrap();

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
fn typed_toml_classifier_handles_canonical_legacy_comments_tables_and_invalid_configs_32() {
    // Canonical hosted selector
    assert_eq!(
        classify_repo_config_toml("[repo]\nbackend = \"darkmatter\"\n"),
        RepoBackendClassification::HostedCanonical
    );
    assert_eq!(
        classify_repo_config_toml("[repo]\nbackend='darkmatter'\n"),
        RepoBackendClassification::HostedCanonical
    );

    // Legacy hosted selectors (standard and compact whitespace/quoting)
    assert_eq!(
        classify_repo_config_toml("[repo]\nbackend = \"cloud\"\n"),
        RepoBackendClassification::HostedLegacy
    );
    assert_eq!(
        classify_repo_config_toml("[repo]\nbackend='cloud'\n"),
        RepoBackendClassification::HostedLegacy
    );
    assert_eq!(
        classify_repo_config_toml("[repo]\nmode=\"cloud\"\n"),
        RepoBackendClassification::HostedLegacy
    );
    assert_eq!(
        classify_repo_config_toml("[cloud_control_plane]\norigin = \"https://example.invalid\"\n"),
        RepoBackendClassification::HostedLegacy
    );

    // Explicit Local with comments and unrelated tables must NEVER be hijacked
    assert_eq!(
        classify_repo_config_toml(
            "# legacy note: backend = \"cloud\" and backend = \"darkmatter\"\n\
             [repo]\n\
             backend = \"local\"\n\
             mode = \"local\"\n\
             [notes]\n\
             backend = \"cloud\"\n\
             mode = \"darkmatter\"\n\
             cloud_control_plane = \"not-a-repo-selector\"\n"
        ),
        RepoBackendClassification::Local
    );
    assert_eq!(
        classify_repo_config_toml(
            "# comment mentioning cloud_control_plane and backend = \"cloud\"\n\
             schema_version = \"1.0.0\"\n\
             [repo]\n\
             product_name = \"local-example\"\n"
        ),
        RepoBackendClassification::Local
    );

    // Conflicting local vs hosted selectors must fail closed as Ambiguous
    assert_eq!(
        classify_repo_config_toml("[repo]\nbackend = \"local\"\nmode = \"darkmatter\"\n"),
        RepoBackendClassification::Ambiguous
    );
    assert_eq!(
        classify_repo_config_toml(
            "[repo]\nbackend = \"local\"\n[cloud_control_plane]\norigin = \"https://example.invalid\"\n"
        ),
        RepoBackendClassification::Ambiguous
    );
    assert_eq!(
        classify_repo_config_toml("[repo]\nbackend = \"mystery\"\n"),
        RepoBackendClassification::Ambiguous
    );

    // Malformed TOML or non-string selector fails closed as Malformed
    assert_eq!(
        classify_repo_config_toml("[repo\nbackend = \"cloud\"\n"),
        RepoBackendClassification::Malformed
    );
    assert_eq!(
        classify_repo_config_toml("[repo]\nbackend = 42\n"),
        RepoBackendClassification::Malformed
    );
}

#[tokio::test]
async fn authenticated_init_repo_endpoint_classifies_hosted_local_worktree_and_invalid_preserving_bytes_32()
 {
    let allowed_repo = make_git_repo_with_config("[repo]\nbackend = \"local\"\n");
    let canonical_hosted =
        make_git_repo_with_config("schema_version = \"1.0.0\"\n[repo]\nbackend = \"darkmatter\"\n");
    let legacy_compact = make_git_repo_with_config("[repo]\nbackend='cloud'\n");
    let local_with_comments = make_git_repo_with_config(
        "# old: backend = \"cloud\" and backend = \"darkmatter\"\n\
         [repo]\n\
         backend = \"local\"\n\
         [docs]\n\
         backend = \"cloud\"\n",
    );
    let malformed = make_git_repo_with_config("[repo\nbackend = \"darkmatter\"\n");
    let conflicting = make_git_repo_with_config("[repo]\nbackend = \"local\"\nmode = \"cloud\"\n");

    // Linked git worktree of the canonical hosted repo must also classify as CloudAssociated.
    let wt_parent = TempDir::new().unwrap();
    let wt_path = wt_parent.path().join("hosted-wt");
    assert!(
        Command::new("git")
            .current_dir(canonical_hosted.path())
            .args([
                "worktree",
                "add",
                "-b",
                "agent/test/hosted-wt",
                wt_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(
        inspect_repo_directory_state(&wt_path),
        RepoDirectoryState::CloudAssociated
    );

    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-init-32-test"));
    let cache = TempDir::new().unwrap();
    let runtime = PincherRuntime::new(
        kernel,
        Arc::new(ScriptedProvider::new(vec![])),
        RunEventStore::new(cache.path()),
        "pincher-init-32-test",
    );
    let token = "pincher-32-auth-token-0123456789";
    let state = ServerState::new(
        runtime,
        None,
        SecretString::new(token),
        vec![allowed_repo.path().to_path_buf()],
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        serve_on_listener(listener, state, async move {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let auth = format!("Bearer {token}");

    async fn post_init(
        client: &reqwest::Client,
        addr: std::net::SocketAddr,
        auth: &str,
        dir: &Path,
    ) -> (StatusCode, InitRepoReceipt, Vec<u8>, Vec<u8>) {
        let cfg = dir.join(".decapod").join("config.toml");
        let before = fs::read(&cfg).unwrap();
        let resp = client
            .post(format!("http://{addr}/v1/init-repo"))
            .header("Authorization", auth)
            .json(&serde_json::json!({
                "path": dir.to_string_lossy(),
                "create_git_if_missing": false
            }))
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let receipt: InitRepoReceipt = resp.json().await.unwrap();
        let after = fs::read(&cfg).unwrap();
        (status, receipt, before, after)
    }

    // 1. Canonical hosted (`backend = "darkmatter"`) -> refused as CloudAssociated, bytes untouched
    let (st, r, before, after) = post_init(&client, addr, &auth, canonical_hosted.path()).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.schema_version, INIT_REPO_RECEIPT_SCHEMA_VERSION);
    assert_eq!(r.prior_state, RepoDirectoryState::CloudAssociated);
    assert_eq!(r.status, "refused");
    assert!(!r.initialized);
    assert!(r.message.contains("CLOUD_ASSOCIATED_REPO"));
    assert_eq!(before, after, "config.toml must remain byte-identical");

    // 2. Linked git worktree of canonical hosted repo -> identical CloudAssociated refusal
    let (st, r, before, after) = post_init(&client, addr, &auth, &wt_path).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.prior_state, RepoDirectoryState::CloudAssociated);
    assert_eq!(r.status, "refused");
    assert_eq!(
        before, after,
        "worktree config.toml must remain byte-identical"
    );

    // 3. Compact legacy hosted (`backend='cloud'`) -> identical CloudAssociated refusal
    let (st, r, before, after) = post_init(&client, addr, &auth, legacy_compact.path()).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.prior_state, RepoDirectoryState::CloudAssociated);
    assert_eq!(r.status, "refused");
    assert!(r.message.contains("CLOUD_ASSOCIATED_REPO"));
    assert_eq!(
        before, after,
        "legacy config.toml must remain byte-identical"
    );

    // 4. Explicit Local with misleading comments & unrelated tables -> already_managed, bytes untouched
    let (st, r, before, after) = post_init(&client, addr, &auth, local_with_comments.path()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r.prior_state, RepoDirectoryState::Managed);
    assert_eq!(r.status, "already_managed");
    assert!(r.config_verified);
    assert!(r.local_only);
    assert_eq!(
        before, after,
        "local config.toml must remain byte-identical"
    );

    // 5. Malformed TOML -> fail closed with INVALID_REPO_CONFIG, bytes untouched
    let (st, r, before, after) = post_init(&client, addr, &auth, malformed.path()).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.prior_state, RepoDirectoryState::InvalidConfig);
    assert_eq!(r.status, "refused");
    assert!(!r.initialized);
    assert!(r.message.contains("INVALID_REPO_CONFIG"));
    assert_eq!(
        before, after,
        "malformed config.toml must remain byte-identical"
    );

    // 6. Conflicting local vs hosted selectors -> fail closed with INVALID_REPO_CONFIG, bytes untouched
    let (st, r, before, after) = post_init(&client, addr, &auth, conflicting.path()).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.prior_state, RepoDirectoryState::InvalidConfig);
    assert_eq!(r.status, "refused");
    assert!(r.message.contains("INVALID_REPO_CONFIG"));
    assert_eq!(
        before, after,
        "conflicting config.toml must remain byte-identical"
    );

    let _ = tx.send(());
    let _ = srv.await;
}

#[test]
fn observation_publication_reconciliation_enforces_idempotency_freshness_retries_and_recovery_33() {
    let base_receipt = ObservationPublicationReceipt {
        obligation_id: "obs_01m9qs001".to_string(),
        repo_id: "org-1/repo-1".to_string(),
        commit_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        tree_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        predecessor_sha: Some("9999999999999999999999999999999999999999".to_string()),
        disposition: ObservationPublicationDisposition::Pending,
        coverage: ObservationCoverageStatus::Partial,
        readback_verified: false,
        attempt_count: 0,
        max_attempts: 3,
        evidence_refs: vec!["checkpoint:ckpt-1".to_string()],
        reason_code: None,
        observed_at: "2026-12-13T14:00:00Z".to_string(),
    };

    // 1. Pending obligation for current accepted head resumes cleanly with attempt=1.
    assert_eq!(
        reconcile_observation_publication_receipt(
            &base_receipt,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            false
        ),
        ObservationPublicationTransition::ResumePublish {
            obligation_id: "obs_01m9qs001".to_string(),
            next_attempt: 1,
        }
    );

    // 2. PublishedUnverified must verify persisted readback without replaying upload side effects.
    let mut unverified = base_receipt.clone();
    unverified.disposition = ObservationPublicationDisposition::PublishedUnverified;
    unverified.attempt_count = 1;
    assert_eq!(
        reconcile_observation_publication_receipt(
            &unverified,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            false
        ),
        ObservationPublicationTransition::VerifyReadbackOnly {
            obligation_id: "obs_01m9qs001".to_string(),
        }
    );

    // 3. Verified + readback_verified skips replay across restarts and context resets.
    let mut verified = base_receipt.clone();
    verified.disposition = ObservationPublicationDisposition::Verified;
    verified.readback_verified = true;
    verified.coverage = ObservationCoverageStatus::Complete;
    assert_eq!(
        reconcile_observation_publication_receipt(
            &verified,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            false
        ),
        ObservationPublicationTransition::SkipAlreadyVerified {
            obligation_id: "obs_01m9qs001".to_string(),
        }
    );

    // 4. Stale context (accepted head moved) is rejected before acting.
    assert_eq!(
        reconcile_observation_publication_receipt(
            &base_receipt,
            "cccccccccccccccccccccccccccccccccccccccc",
            false
        ),
        ObservationPublicationTransition::RejectStaleContext {
            obligation_id: "obs_01m9qs001".to_string(),
            receipt_commit_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            accepted_commit_sha: "cccccccccccccccccccccccccccccccccccccccc".to_string(),
        }
    );

    // 5. Bounded retry exhaustion stops honestly without inventing completion.
    let mut exhausted = base_receipt.clone();
    exhausted.disposition = ObservationPublicationDisposition::Failed;
    exhausted.attempt_count = 3;
    exhausted.reason_code = Some("OBSERVATION_CONTROL_UNAVAILABLE".to_string());
    assert_eq!(
        reconcile_observation_publication_receipt(
            &exhausted,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            false
        ),
        ObservationPublicationTransition::BoundedStop {
            obligation_id: "obs_01m9qs001".to_string(),
            reason_code: "OBSERVATION_CONTROL_UNAVAILABLE".to_string(),
        }
    );

    // 6. Explicit cancellation stops immediately.
    assert_eq!(
        reconcile_observation_publication_receipt(
            &base_receipt,
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            true
        ),
        ObservationPublicationTransition::BoundedStop {
            obligation_id: "obs_01m9qs001".to_string(),
            reason_code: "OBSERVATION_PUBLICATION_CANCELLED".to_string(),
        }
    );

    // 7. Typed observation publication events survive RunEventStore persistence/reload cleanly.
    let cache = TempDir::new().unwrap();
    let repo_root = TempDir::new().unwrap();
    let store = RunEventStore::new(cache.path());
    let mut recovered = base_receipt.clone();
    recovered.disposition = ObservationPublicationDisposition::Recovered;
    recovered.readback_verified = true;
    recovered.attempt_count = 2;

    let ev_pending = HostEvent::new(
        1,
        base_receipt.disposition.event_type(),
        HostSourceType::Pincher,
        HostFreshness::Fresh,
        "intent-obs-33",
        "run-obs-33",
        "corr-obs-33",
        None,
        "pincher-agent",
        None,
        None,
        "native",
        serde_json::to_value(&base_receipt).unwrap(),
    );
    let ev_recovered = HostEvent::new(
        2,
        recovered.disposition.event_type(),
        HostSourceType::Decapod,
        HostFreshness::Fresh,
        "intent-obs-33",
        "run-obs-33",
        "corr-obs-33",
        None,
        "pincher-agent",
        None,
        None,
        "native",
        serde_json::to_value(&recovered).unwrap(),
    );
    store.append_event(repo_root.path(), &ev_pending).unwrap();
    store.append_event(repo_root.path(), &ev_recovered).unwrap();

    let replayed = store
        .read_events(repo_root.path(), "run-obs-33", None)
        .unwrap();
    assert_eq!(replayed.len(), 2);
    assert_eq!(
        replayed[0].event_type,
        event_types::OBSERVATION_PUBLICATION_PENDING
    );
    assert_eq!(
        replayed[1].event_type,
        event_types::OBSERVATION_PUBLICATION_RECOVERED
    );
    assert!(event_types::ALL.contains(&event_types::OBSERVATION_PUBLICATION_PENDING));
    assert!(event_types::ALL.contains(&event_types::OBSERVATION_PUBLICATION_RECOVERED));
}

#[tokio::test]
async fn runtime_handoff_and_resumed_sessions_enforce_backend_parity_before_mutation_32() {
    let canonical_hosted =
        make_git_repo_with_config("schema_version = \"1.0.0\"\n[repo]\nbackend = \"darkmatter\"\n");
    let legacy_hosted = make_git_repo_with_config("[repo]\nbackend='cloud'\n");
    let local_repo = make_git_repo_with_config("[repo]\nbackend = \"local\"\n");

    // Linked git worktree of canonical hosted repo must also refuse local backend routing.
    let wt_parent = TempDir::new().unwrap();
    let hosted_wt = wt_parent.path().join("hosted-wt-runtime");
    assert!(
        Command::new("git")
            .current_dir(canonical_hosted.path())
            .args([
                "worktree",
                "add",
                "-b",
                "agent/test/hosted-wt-runtime",
                hosted_wt.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success()
    );

    // Direct parity checks: hosted -> local rejected, local -> hosted rejected, local -> local ok.
    let err_canon =
        verify_effective_backend_parity(canonical_hosted.path(), RepoBackendClassification::Local)
            .expect_err("hosted canonical must reject local backend");
    assert_eq!(err_canon.0, "BACKEND_CONFIGURATION_MISMATCH");

    let err_wt = verify_effective_backend_parity(&hosted_wt, RepoBackendClassification::Local)
        .expect_err("hosted worktree must reject local backend");
    assert_eq!(err_wt.0, "BACKEND_CONFIGURATION_MISMATCH");

    let err_legacy =
        verify_effective_backend_parity(legacy_hosted.path(), RepoBackendClassification::Local)
            .expect_err("hosted legacy must reject local backend");
    assert_eq!(err_legacy.0, "BACKEND_CONFIGURATION_MISMATCH");

    let err_local_to_hosted = verify_effective_backend_parity(
        local_repo.path(),
        RepoBackendClassification::HostedCanonical,
    )
    .expect_err("explicit local must reject hosted override");
    assert_eq!(err_local_to_hosted.0, "BACKEND_CONFIGURATION_MISMATCH");

    let ok_local =
        verify_effective_backend_parity(local_repo.path(), RepoBackendClassification::Local)
            .expect("explicit local matches local");
    assert_eq!(
        ok_local.configured_backend,
        RepoBackendClassification::Local
    );

    // Governed runtime refuses canonical hosted, legacy hosted, and hosted worktree BEFORE mutation.
    let cache = TempDir::new().unwrap();
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-32-runtime"));
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Local run succeeded".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["Should not run after config changed to hosted".to_string()],
            tool_calls: vec![],
        },
    ]));
    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path()),
        "pincher-32-runtime",
    );

    for repo_path in [canonical_hosted.path(), legacy_hosted.path(), &hosted_wt] {
        let cfg_path = repo_path.join(".decapod").join("config.toml");
        let before = fs::read(&cfg_path).unwrap();
        let mut opts = StartIntentOptions::new(repo_path, "Attempt governed work on hosted repo");
        opts.run_project_tests = false;
        let detail = runtime.run_intent(opts).await.unwrap();
        assert_eq!(detail.summary.state, HostRunState::Blocked);
        assert!(detail.summary.todo_id.is_none());
        assert!(detail.summary.worktree_path.is_none());
        assert_eq!(
            detail.denied_actions[0].code,
            "BACKEND_CONFIGURATION_MISMATCH"
        );
        let after = fs::read(&cfg_path).unwrap();
        assert_eq!(before, after, "hosted config.toml must stay byte-identical");
    }

    // Resumed session: start cleanly on explicit Local, then switch config to canonical hosted ->
    // resume_run MUST fail closed with BACKEND_CONFIGURATION_MISMATCH before mutation!
    let mut local_opts = StartIntentOptions::new(local_repo.path(), "Start local session");
    local_opts.run_project_tests = false;
    let local_detail = runtime.run_intent(local_opts).await.unwrap();
    assert!(local_detail.summary.todo_id.is_some());

    let hosted_cfg = "schema_version = \"1.0.0\"\n[repo]\nbackend = \"darkmatter\"\n";
    fs::write(
        local_repo.path().join(".decapod").join("config.toml"),
        hosted_cfg,
    )
    .unwrap();
    let resume_err = runtime
        .resume_run(local_repo.path(), &local_detail.summary.run_id, None)
        .await
        .expect_err("resumed session must refuse hosted backend mismatch before mutation");
    assert!(
        resume_err
            .to_string()
            .contains("BACKEND_CONFIGURATION_MISMATCH"),
        "unexpected resume error: {resume_err}"
    );
    assert_eq!(
        fs::read_to_string(local_repo.path().join(".decapod").join("config.toml")).unwrap(),
        hosted_cfg
    );
}
