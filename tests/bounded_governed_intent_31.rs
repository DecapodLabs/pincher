use axum::http::StatusCode;
use pincher::decapod::NativeDecapodControlPlane;
use pincher::host_contract::{HostRunState, RunDetail, RunEventStore};
use pincher::kernel_adapter::{
    GovernanceKernel, NativeDecapodAdapter, ProcessDecapodAdapter, git_rev_parse_head,
    git_rev_parse_ref, path_within_scope, resolve_accepted_base_ref,
    validate_and_canonicalize_path_scope,
};
use pincher::provider::{ModelToolCall, ScriptedProvider, ScriptedTurn, SecretString};
use pincher::runtime::{PincherRuntime, StartIntentOptions};
use pincher::server::{ServerState, serve_on_listener};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn init_disposable_decapod_repo() -> (TempDir, String) {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();

    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["init", "-b", "main"])
            .status()
            .expect("git init")
            .success()
    );
    for args in [
        ["config", "user.name", "Pincher Bounded Test"],
        ["config", "user.email", "pincher-bounded@example.com"],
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

    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("src").join("allowed.txt"), "initial allowed\n").unwrap();
    fs::write(root.join("docs").join("outside.txt"), "outside scope\n").unwrap();
    fs::write(root.join("README.md"), "# Bounded Repo\n").unwrap();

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
            .args(["commit", "-m", "initial commit"])
            .status()
            .unwrap()
            .success()
    );

    let kernel = NativeDecapodAdapter::new("pincher-init-31");
    kernel
        .ensure_local_repo_initialized(root, true)
        .expect("init local decapod repo");
    fs::write(
        root.join(".decapod").join("config.toml"),
        "schema_version = \"1.0.0\"\n\n[repo]\nbackend = \"local\"\nbase_branch = \"main\"\nmode = \"local\"\n",
    )
    .unwrap();

    // Commit initialized .decapod files so main has a clean accepted base SHA.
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
            .args(["commit", "-m", "init decapod"])
            .status()
            .unwrap()
            .success()
    );

    let base_sha = git_rev_parse_ref(root, "main").expect("main sha");
    (dir, base_sha)
}

fn commit_new_file_on_main(root: &Path, name: &str, body: &str) -> String {
    fs::write(root.join(name), body).unwrap();
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["add", name])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", &format!("advance main: {name}")])
            .status()
            .unwrap()
            .success()
    );
    git_rev_parse_ref(root, "main").expect("new main sha")
}

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ModelToolCall {
    ModelToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments_json: args.to_string(),
    }
}

#[test]
fn canonical_path_scope_rejects_escapes_and_normalizes_valid_paths_31() {
    let (repo, _) = init_disposable_decapod_repo();
    let root = repo.path();

    let canonical = validate_and_canonicalize_path_scope(
        root,
        &[
            "./src/allowed.txt".to_string(),
            "src/".to_string(),
            "src/allowed.txt".to_string(),
        ],
    )
    .expect("valid paths canonicalize");
    assert_eq!(canonical, vec!["src", "src/allowed.txt"]);
    assert!(path_within_scope("src/allowed.txt", &canonical));
    assert!(path_within_scope("src/nested/new.rs", &canonical));
    assert!(!path_within_scope("docs/outside.txt", &canonical));

    for bad in [
        "",
        "   ",
        ".",
        "../outside.txt",
        "src/../../etc/passwd",
        "/etc/passwd",
        ".git/config",
        ".decapod/governance.json",
        "src\\windows.rs",
        "src/bad\0name.rs",
    ] {
        let err = validate_and_canonicalize_path_scope(root, &[bad.to_string()])
            .expect_err("must reject inadmissible path");
        assert_eq!(err.0, "INADMISSIBLE_PATH_SCOPE", "path={bad:?}");
    }
}

#[tokio::test]
async fn bounded_intent_exact_base_and_scope_admitted_and_enforced_native_and_http_31() {
    let (repo, base_sha) = init_disposable_decapod_repo();
    let cache = TempDir::new().unwrap();
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-31-native"));

    // Turn 1 tries an out-of-scope write (must be denied with SCOPE_ESCAPE) AND an in-scope write.
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Attempting out-of-scope then in-scope write".to_string()],
            tool_calls: vec![
                tool_call(
                    "tc_escape",
                    "write_file",
                    serde_json::json!({
                        "path": "docs/outside.txt",
                        "content": "should not be written\n"
                    }),
                ),
                tool_call(
                    "tc_allowed",
                    "write_file",
                    serde_json::json!({
                        "path": "src/allowed.txt",
                        "content": "updated within bounded scope\n"
                    }),
                ),
            ],
        },
        ScriptedTurn::Response {
            deltas: vec!["Completed bounded update inside src/allowed.txt.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let runtime = PincherRuntime::new(
        Arc::clone(&kernel) as Arc<dyn GovernanceKernel>,
        provider,
        RunEventStore::new(cache.path()),
        "pincher-31-native",
    );

    let token = "pincher-31-token-0123456789";
    let state = ServerState::new(
        runtime,
        None,
        SecretString::new(token),
        vec![repo.path().to_path_buf()],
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
    let resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "intent": "Update src/allowed.txt within bounded scope",
            "synchronous": true,
            "run_project_tests": false,
            "expected_base": base_sha,
            "path_scope": ["./src/allowed.txt"],
            "intent_confirmed": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let detail: RunDetail = resp.json().await.unwrap();

    assert_eq!(detail.summary.boundary_verified, Some(true));
    assert_eq!(
        detail.summary.expected_base_sha.as_deref(),
        Some(base_sha.as_str())
    );
    assert_eq!(detail.summary.path_scope, vec!["src/allowed.txt"]);
    let task_id = detail.summary.todo_id.as_deref().expect("admitted task id");
    // Read back authoritative Decapod task scope natively!
    let readback_scope = kernel
        .read_task_scope(repo.path(), task_id)
        .expect("read task scope");
    assert_eq!(readback_scope.as_deref(), Some("src/allowed.txt"));

    // Out-of-scope write was denied with SCOPE_ESCAPE; in-scope write succeeded inside isolated worktree.
    assert!(
        detail
            .denied_actions
            .iter()
            .any(|d| d.code == "SCOPE_ESCAPE"),
        "expected SCOPE_ESCAPE denial: {:?}",
        detail.denied_actions
    );
    let wt = Path::new(detail.summary.worktree_path.as_deref().unwrap());
    assert_eq!(
        fs::read_to_string(wt.join("docs").join("outside.txt")).unwrap(),
        "outside scope\n"
    );
    assert_eq!(
        fs::read_to_string(wt.join("src").join("allowed.txt")).unwrap(),
        "updated within bounded scope\n"
    );
    // Main repo checkout untouched!
    assert_eq!(
        fs::read_to_string(repo.path().join("src").join("allowed.txt")).unwrap(),
        "initial allowed\n"
    );

    let _ = tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn stale_base_scope_escape_and_unconfirmed_intent_block_before_inference_or_edits_31() {
    let (repo, initial_sha) = init_disposable_decapod_repo();
    let _advanced_sha = commit_new_file_on_main(repo.path(), "advance.txt", "advanced\n");

    let cache = TempDir::new().unwrap();
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-31-precond"));
    // Scripted provider with a mutating tool call — MUST NEVER BE CALLED!
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["If called, precondition failed to block!".to_string()],
        tool_calls: vec![tool_call(
            "tc_should_never_run",
            "write_file",
            serde_json::json!({
                "path": "src/allowed.txt",
                "content": "BAD MUTATION\n"
            }),
        )],
    }]));

    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path()),
        "pincher-31-precond",
    );

    // 1. Stale base -> BASE_MISMATCH, zero tasks, zero edits, zero inference.
    let mut stale_opts = StartIntentOptions::new(repo.path(), "Bounded edit on stale base");
    stale_opts.expected_base = Some(initial_sha.clone());
    stale_opts.path_scope = vec!["src/allowed.txt".to_string()];
    stale_opts.run_project_tests = false;
    let stale_detail = runtime.run_intent(stale_opts).await.unwrap();
    assert_eq!(stale_detail.summary.state, HostRunState::Blocked);
    assert!(stale_detail.summary.todo_id.is_none());
    assert!(stale_detail.summary.worktree_path.is_none());
    assert!(stale_detail.last_assistant_message.is_none());
    assert_eq!(stale_detail.denied_actions[0].code, "BASE_MISMATCH");

    // 2. Scope escape -> INADMISSIBLE_PATH_SCOPE, zero tasks, zero edits, zero inference.
    let mut escape_opts = StartIntentOptions::new(repo.path(), "Bounded edit with escape");
    escape_opts.path_scope = vec!["../escape.txt".to_string()];
    escape_opts.run_project_tests = false;
    let escape_detail = runtime.run_intent(escape_opts).await.unwrap();
    assert_eq!(escape_detail.summary.state, HostRunState::Blocked);
    assert!(escape_detail.summary.todo_id.is_none());
    assert!(escape_detail.last_assistant_message.is_none());
    assert_eq!(
        escape_detail.denied_actions[0].code,
        "INADMISSIBLE_PATH_SCOPE"
    );

    // 3. Unconfirmed intent -> INTENT_CONFIRMATION_REQUIRED (distinct from plan approval).
    let mut unconfirmed_opts = StartIntentOptions::new(repo.path(), "Unconfirmed bounded intent");
    unconfirmed_opts.intent_confirmed = false;
    unconfirmed_opts.plan_approved = true;
    unconfirmed_opts.run_project_tests = false;
    let unconfirmed_detail = runtime.run_intent(unconfirmed_opts).await.unwrap();
    assert_eq!(unconfirmed_detail.summary.state, HostRunState::Blocked);
    assert!(unconfirmed_detail.summary.todo_id.is_none());
    assert!(unconfirmed_detail.last_assistant_message.is_none());
    assert_eq!(
        unconfirmed_detail.denied_actions[0].code,
        "INTENT_CONFIRMATION_REQUIRED"
    );

    // Repository bytes remained untouched across all rejected attempts.
    assert_eq!(
        fs::read_to_string(repo.path().join("src").join("allowed.txt")).unwrap(),
        "initial allowed\n"
    );
}

#[tokio::test]
async fn older_client_without_boundary_fields_and_retry_after_interrupted_admission_31() {
    let (repo, base_sha) = init_disposable_decapod_repo();
    let cache = TempDir::new().unwrap();
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-31-compat"));

    // Turn 1: older client (omits expected_base & path_scope) completes normally.
    // Turn 2: bounded intent gets paused before completion, then main advances -> resume fails closed with BASE_MISMATCH.
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Legacy client reply".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["Bounded turn 1 before pause".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["Should not run after base moved".to_string()],
            tool_calls: vec![],
        },
    ]));

    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path()),
        "pincher-31-compat",
    );

    // 1. Older client omitting expected_base/path_scope/intent_confirmed over HTTP.
    let token = "pincher-31-legacy-token";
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
        serve_on_listener(listener, state, async move {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "intent": "Legacy client intent without boundary fields",
            "synchronous": true,
            "run_project_tests": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let legacy_detail: RunDetail = resp.json().await.unwrap();
    assert!(legacy_detail.summary.expected_base_sha.is_none());
    assert!(legacy_detail.summary.path_scope.is_empty());
    assert!(legacy_detail.summary.todo_id.is_some());

    // 2. Bounded intent admitted at base_sha, paused/interrupted, then main advances -> resume rejects stale base!
    let mut bounded_opts = StartIntentOptions::new(repo.path(), "Interruptible bounded work");
    bounded_opts.expected_base = Some(base_sha.clone());
    bounded_opts.path_scope = vec!["src/allowed.txt".to_string()];
    bounded_opts.run_project_tests = false;
    let bounded_detail = runtime.run_intent(bounded_opts).await.unwrap();
    assert_eq!(bounded_detail.summary.boundary_verified, Some(true));

    // Advance main while the run is paused/interrupted.
    let _ = commit_new_file_on_main(repo.path(), "external_advance.txt", "moved\n");
    let resume_err = runtime
        .resume_run(repo.path(), &bounded_detail.summary.run_id, None)
        .await
        .expect_err("resume must fail closed when accepted base advanced past expected_base");
    assert!(
        resume_err.to_string().contains("BASE_MISMATCH"),
        "unexpected resume error: {resume_err}"
    );

    let _ = tx.send(());
    let _ = srv.await;
}

#[test]
fn process_decapod_adapter_carries_and_verifies_bounded_scope_when_cli_available_31() {
    if !Command::new("decapod")
        .arg("--help")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }

    let (repo, base_sha) = init_disposable_decapod_repo();
    let adapter = ProcessDecapodAdapter::new("pincher-31-cli");
    let scope = vec!["src/allowed.txt".to_string()];
    let task = adapter
        .create_and_claim_task_with_scope(
            repo.path(),
            "pincher-31-cli",
            "CLI scoped task",
            "Verify CLI adapter task scope propagation",
            &scope,
        )
        .expect("CLI create_and_claim_task_with_scope");
    let readback = adapter
        .read_task_scope(repo.path(), &task.task_id)
        .expect("CLI read_task_scope");
    assert_eq!(readback.as_deref(), Some("src/allowed.txt"));

    let wt = adapter
        .ensure_isolated_worktree_with_scope(
            repo.path(),
            "pincher-31-cli",
            &task.task_id,
            "cli-scoped",
            &scope,
        )
        .expect("CLI ensure_isolated_worktree_with_scope");
    let verified = adapter
        .verify_admitted_boundary(
            repo.path(),
            &wt.worktree_path,
            &task.task_id,
            Some(&base_sha),
            &scope,
        )
        .expect("CLI verify_admitted_boundary");
    assert!(verified.verified);
    assert_eq!(verified.resolved_base_sha, base_sha);
    assert_eq!(
        verified.admitted_task_scope.as_deref(),
        Some("src/allowed.txt")
    );
}

#[tokio::test]
async fn origin_main_ahead_of_local_main_worktree_and_http_intents_succeed() {
    let (repo, local_main_sha) = init_disposable_decapod_repo();
    let root = repo.path();

    // Provision a local bare `origin` remote and advance `origin/main` ahead of local `refs/heads/main`.
    let origin_bare = TempDir::new().expect("origin bare dir");
    assert!(
        Command::new("git")
            .current_dir(origin_bare.path())
            .args(["init", "--bare", "-b", "main"])
            .status()
            .expect("git init --bare")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(root)
            .args([
                "remote",
                "add",
                "origin",
                origin_bare.path().to_str().unwrap()
            ])
            .status()
            .expect("git remote add origin")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["push", "-u", "origin", "main"])
            .status()
            .expect("git push initial main")
            .success()
    );

    // Advance origin/main with a newer commit from a sibling clone while keeping local `refs/heads/main` behind.
    let pusher = TempDir::new().expect("sibling clone");
    assert!(
        Command::new("git")
            .args([
                "clone",
                "-b",
                "main",
                origin_bare.path().to_str().unwrap(),
                pusher.path().to_str().unwrap(),
            ])
            .status()
            .expect("git clone")
            .success()
    );
    for args in [
        ["config", "user.name", "Origin Pusher"],
        ["config", "user.email", "pusher@example.com"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(pusher.path())
                .args(args)
                .status()
                .expect("git config pusher")
                .success()
        );
    }
    fs::write(
        pusher.path().join("src").join("ahead_on_origin.txt"),
        "origin main is ahead of local main\n",
    )
    .unwrap();
    assert!(
        Command::new("git")
            .current_dir(pusher.path())
            .args(["add", "src/ahead_on_origin.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(pusher.path())
            .args(["commit", "-m", "advance origin/main ahead of local main"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(pusher.path())
            .args(["push", "origin", "main"])
            .status()
            .unwrap()
            .success()
    );

    // Fetch into primary checkout WITHOUT fast-forwarding local `refs/heads/main`.
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["fetch", "origin", "main"])
            .status()
            .unwrap()
            .success()
    );
    let stale_local_sha = git_rev_parse_ref(root, "refs/heads/main").unwrap();
    let origin_main_sha = git_rev_parse_ref(root, "refs/remotes/origin/main").unwrap();
    assert_eq!(stale_local_sha, local_main_sha);
    assert_ne!(
        stale_local_sha, origin_main_sha,
        "test precondition: origin/main must be strictly ahead of local refs/heads/main"
    );

    // 1. Direct kernel adapter: ensure_isolated_worktree_with_scope MUST resolve `origin/main`
    //    and succeed without GOVERNANCE_PR_BASE_MISMATCH.
    let direct_kernel = NativeDecapodAdapter::new("pincher-origin-ahead-direct");
    assert_eq!(resolve_accepted_base_ref(root, "main"), "origin/main");
    let (resolved_branch, resolved_sha) = direct_kernel
        .resolve_accepted_base(root)
        .expect("resolve_accepted_base");
    assert_eq!(resolved_branch, "main");
    assert_eq!(resolved_sha, origin_main_sha);

    let direct_task = direct_kernel
        .create_and_claim_task_with_scope(
            root,
            "pincher-origin-ahead-direct",
            "Direct worktree base ref test",
            "Verify workbranch init uses origin/main when ahead of local main",
            &["src/allowed.txt".to_string()],
        )
        .expect("create_and_claim_task_with_scope");
    let direct_wt = direct_kernel
        .ensure_isolated_worktree_with_scope(
            root,
            "pincher-origin-ahead-direct",
            &direct_task.task_id,
            "origin-ahead",
            &["src/allowed.txt".to_string()],
        )
        .expect(
            "ensure_isolated_worktree_with_scope must not fail with GOVERNANCE_PR_BASE_MISMATCH",
        );
    assert_eq!(
        git_rev_parse_head(&direct_wt.worktree_path).unwrap(),
        origin_main_sha
    );
    assert!(
        direct_wt
            .worktree_path
            .join("src")
            .join("ahead_on_origin.txt")
            .exists(),
        "isolated worktree must start from origin/main"
    );
    let gov_raw = fs::read_to_string(
        direct_wt
            .worktree_path
            .join(".decapod")
            .join("governance.json"),
    )
    .expect("read worktree governance.json");
    let gov_json: serde_json::Value = serde_json::from_str(&gov_raw).unwrap();
    assert_eq!(
        gov_json["change"]["base_commit"].as_str(),
        Some(origin_main_sha.as_str())
    );

    // 2. Full HTTP POST /v1/intents: MUST return 201 Created (never HTTP 500) when
    //    origin/main is ahead of local refs/heads/main.
    let cache = TempDir::new().unwrap();
    let http_kernel = Arc::new(NativeDecapodAdapter::new("pincher-origin-ahead-http"));
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Applying scoped edit on origin/main worktree".to_string()],
            tool_calls: vec![tool_call(
                "tc_origin_ahead",
                "write_file",
                serde_json::json!({
                    "path": "src/allowed.txt",
                    "content": "updated cleanly on origin/main base\n"
                }),
            )],
        },
        ScriptedTurn::Response {
            deltas: vec!["Done on origin/main.".to_string()],
            tool_calls: vec![],
        },
    ]));
    let runtime = PincherRuntime::new(
        Arc::clone(&http_kernel) as Arc<dyn GovernanceKernel>,
        provider,
        RunEventStore::new(cache.path()),
        "pincher-origin-ahead-http",
    );
    let token = "pincher-origin-ahead-token-987654";
    let state = ServerState::new(
        runtime,
        None,
        SecretString::new(token),
        vec![root.to_path_buf()],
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
    let resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "repo": root.to_string_lossy(),
            "intent": "Edit src/allowed.txt with origin/main ahead of local main",
            "synchronous": true,
            "run_project_tests": false,
            "expected_base": origin_main_sha,
            "path_scope": ["src/allowed.txt"],
            "intent_confirmed": true
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.text().await.unwrap();
    assert_eq!(
        status,
        StatusCode::CREATED,
        "POST /v1/intents must succeed (not HTTP 500 GOVERNANCE_PR_BASE_MISMATCH): {body}"
    );
    let detail: RunDetail = serde_json::from_str(&body).unwrap();
    assert_eq!(detail.summary.boundary_verified, Some(true));
    assert_eq!(
        detail.summary.accepted_base_sha.as_deref(),
        Some(origin_main_sha.as_str())
    );
    let wt_path = Path::new(detail.summary.worktree_path.as_deref().unwrap());
    assert_eq!(
        fs::read_to_string(wt_path.join("src").join("allowed.txt")).unwrap(),
        "updated cleanly on origin/main base\n"
    );

    // 3. Native probe on this initialized repository reports managed_compatible.
    let probe = NativeDecapodControlPlane::new(root, "pincher-origin-ahead-probe")
        .probe()
        .expect("native probe");
    assert_eq!(probe.discovery_state, "managed_compatible");
    assert!(probe.compatible);
    assert_eq!(
        probe.provenance.decapod_kernel_version,
        decapod_kernel::library_version()
    );
    assert_eq!(probe.provenance.pincher_version, env!("CARGO_PKG_VERSION"));

    let _ = tx.send(());
    let _ = srv.await;
}
