use axum::http::StatusCode;
use decapod_kernel::core::todo::{self, TodoCommand};
use futures_util::StreamExt;
use pincher::host_contract::RunEventStore;
use pincher::kernel_adapter::{
    GovernanceKernel, NativeDecapodAdapter, ProcessDecapodAdapter, TodoBindingError,
    validate_decapod_todo_id,
};
use pincher::provider::{ScriptedProvider, ScriptedTurn, SecretString};
use pincher::runtime::PincherRuntime;
use pincher::server::{ServerState, serve_on_listener};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn make_initialized_local_repo() -> TempDir {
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

    fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
    let adapter = NativeDecapodAdapter::new("pincher-37-init");
    adapter
        .ensure_local_repo_initialized(root, true)
        .expect("init local decapod repo");
    fs::write(
        root.join(".decapod/config.toml"),
        "schema_version = \"1.0.0\"\n[custody]\nisolation = \"worktree\"\n[repo]\nbackend = \"local\"\nbase_branch = \"main\"\nmode = \"local\"\n",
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
            .args(["commit", "-m", "initial commit"])
            .status()
            .unwrap()
            .success()
    );
    let store_root = root.join(".decapod").join("data");
    todo::initialize_todo_db(&store_root).expect("init todo db");
    dir
}

fn make_remote_configured_repo(backend: &str) -> TempDir {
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
    fs::write(
        root.join(".decapod").join("config.toml"),
        format!("schema_version = \"1.0.0\"\n\n[repo]\nbackend = \"{backend}\"\n"),
    )
    .unwrap();
    fs::write(root.join("README.md"), "# Remote Repo\n").unwrap();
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
            .args(["commit", "-m", "init remote"])
            .status()
            .unwrap()
            .success()
    );
    dir
}

fn add_local_todo(repo_root: &Path, title: &str) -> String {
    let store_root = repo_root.join(".decapod").join("data");
    let cmd = TodoCommand::Add {
        title: title.to_string(),
        description: "Externally authored Decapod todo".to_string(),
        priority: "high".to_string(),
        tags: "external".to_string(),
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
    let added = todo::add_task(&store_root, &cmd).expect("add local todo");
    added
        .get("id")
        .and_then(Value::as_str)
        .expect("task id")
        .to_string()
}

fn list_local_todo_ids(repo_root: &Path) -> Vec<String> {
    let store_root = repo_root.join(".decapod").join("data");
    todo::list_tasks(&store_root, None, None, None, None, None)
        .expect("list tasks")
        .into_iter()
        .map(|t| t.id)
        .collect()
}

fn write_executable(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("write script");
    let mut perms = fs::metadata(&path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).expect("chmod");
    path
}

#[test]
fn validate_decapod_todo_id_enforces_strict_format() {
    assert_eq!(
        validate_decapod_todo_id("feat_01m9akby7za5whkq").unwrap(),
        "feat_01m9akby7za5whkq"
    );
    assert_eq!(
        validate_decapod_todo_id("code_01m937xzqcn9s80k").unwrap(),
        "code_01m937xzqcn9s80k"
    );
    assert_eq!(validate_decapod_todo_id("task-123").unwrap(), "task-123");

    for bad in [
        "",
        "   ",
        "ab",
        "-flag",
        "--help",
        "_leading",
        ".dot",
        "feat 123",
        " feat_01m9",
        "feat_01m9 ",
        "../secret",
        "feat/sub",
        "feat_1;rm",
        "feat_1\nid",
    ] {
        assert!(
            matches!(
                validate_decapod_todo_id(bad),
                Err(TodoBindingError::InvalidFormat(_))
            ),
            "expected `{bad}` to be rejected"
        );
    }
    let too_long = "a".repeat(129);
    assert!(matches!(
        validate_decapod_todo_id(&too_long),
        Err(TodoBindingError::InvalidFormat(_))
    ));
}

#[tokio::test]
async fn http_submit_intent_binds_existing_todo_surfaces_everywhere_and_rejects_invalid_37() {
    let repo = make_initialized_local_repo();
    let existing_todo_id = add_local_todo(repo.path(), "Fix parser edge case");
    assert_eq!(
        list_local_todo_ids(repo.path()),
        vec![existing_todo_id.clone()]
    );

    let cache = TempDir::new().unwrap();
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-37-http"));
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Completed analysis for bound Decapod todo.".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["Completed analysis for default auto-created todo.".to_string()],
            tool_calls: vec![],
        },
    ]));
    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path()),
        "pincher-37-http",
    );
    let token = "pincher-37-token-0123456789";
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
    let auth = format!("Bearer {token}");

    // 1. Malformed / flag-like / whitespace todo_id -> fail-closed 400 INVALID_TODO_ID.
    for bad in ["", "   ", "--flag", "feat 123", "../escape"] {
        let resp = client
            .post(format!("http://{addr}/v1/intents"))
            .header("Authorization", &auth)
            .json(&json!({
                "repo": repo.path().to_string_lossy(),
                "intent": "Work on task",
                "todo_id": bad,
                "synchronous": true,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "bad id={bad:?}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["code"], "INVALID_TODO_ID");
    }

    // 2. Non-existent todo_id -> fail-closed 404 TODO_NOT_FOUND with zero duplicate task.
    let missing_resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", &auth)
        .json(&json!({
            "repo": repo.path().to_string_lossy(),
            "intent": "Work on missing task",
            "todo_id": "feat_01m9missing00001",
            "synchronous": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    let missing_body: Value = missing_resp.json().await.unwrap();
    assert_eq!(missing_body["code"], "TODO_NOT_FOUND");
    assert_eq!(
        list_local_todo_ids(repo.path()),
        vec![existing_todo_id.clone()],
        "missing todo_id must never create a duplicate todo"
    );

    // 3. Valid existing todo_id -> binds run without creating a duplicate todo.
    let bound_resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", &auth)
        .json(&json!({
            "repo": repo.path().to_string_lossy(),
            "intent": "Implement the requested fix for existing todo",
            "todo_id": existing_todo_id,
            "synchronous": true,
            "run_project_tests": false,
        }))
        .send()
        .await
        .unwrap();
    let bound_status = bound_resp.status();
    let bound_text = bound_resp.text().await.unwrap();
    assert_eq!(
        bound_status,
        StatusCode::CREATED,
        "unexpected bound_resp body: {bound_text}"
    );
    let bound_detail: Value = serde_json::from_str(&bound_text).unwrap();
    let bound_run_id = bound_detail["summary"]["run_id"]
        .as_str()
        .expect("run_id")
        .to_string();
    assert_eq!(bound_detail["summary"]["todo_id"], existing_todo_id);
    assert_eq!(
        bound_detail["summary"]["work_unit_id"],
        format!("wu_{existing_todo_id}")
    );
    // Crucial: zero duplicate todos created!
    assert_eq!(
        list_local_todo_ids(repo.path()),
        vec![existing_todo_id.clone()],
        "binding existing todo_id must not create a duplicate todo"
    );

    // 4. Verify GET /v1/runs and GET /v1/runs/{run_id} surface todo_id consistently.
    let runs_resp: Value = client
        .get(format!(
            "http://{addr}/v1/runs?repo={}",
            urlencoding_minimal(&repo.path().to_string_lossy())
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let matched_run = runs_resp["runs"]
        .as_array()
        .expect("runs array")
        .iter()
        .find(|r| r["run_id"] == bound_run_id)
        .expect("bound run in list");
    assert_eq!(matched_run["todo_id"], existing_todo_id);

    let detail_resp: Value = client
        .get(format!(
            "http://{addr}/v1/runs/{bound_run_id}?repo={}",
            urlencoding_minimal(&repo.path().to_string_lossy())
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail_resp["summary"]["todo_id"], existing_todo_id);

    // 5. Verify SSE stream (/v1/events) surfaces todo_id on EVERY replayed event (including seq=1 intent.created).
    let sse_resp = client
        .get(format!(
            "http://{addr}/v1/events?repo={}&run_id={bound_run_id}",
            urlencoding_minimal(&repo.path().to_string_lossy())
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    let mut sse_stream = sse_resp.bytes_stream();
    let mut sse_buf = String::new();
    let mut parsed_events = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && parsed_events.len() < 3 {
        let next =
            tokio::time::timeout(std::time::Duration::from_millis(500), sse_stream.next()).await;
        match next {
            Ok(Some(Ok(chunk))) => {
                sse_buf.push_str(&String::from_utf8_lossy(&chunk));
                for line in sse_buf.lines() {
                    if let Some(data) = line.strip_prefix("data:")
                        && let Ok(ev) = serde_json::from_str::<Value>(data.trim())
                        && !parsed_events
                            .iter()
                            .any(|e: &Value| e["event_id"] == ev["event_id"])
                    {
                        parsed_events.push(ev);
                    }
                }
            }
            _ => break,
        }
    }
    drop(sse_stream);
    assert!(
        !parsed_events.is_empty(),
        "expected SSE events for bound run"
    );
    for ev in &parsed_events {
        assert_eq!(
            ev["todo_id"], existing_todo_id,
            "SSE event {} must carry bound todo_id",
            ev["event_type"]
        );
    }

    // 6. Verify inbox (GET /v1/inbox) surfaces todo_id on items linked to a bound run.
    let blocked_todo_id = add_local_todo(repo.path(), "Blocked inbox todo");
    let blocked_resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", &auth)
        .json(&json!({
            "repo": repo.path().to_string_lossy(),
            "intent": "Check inbox surfacing on unconfirmed intent",
            "todo_id": blocked_todo_id,
            "intent_confirmed": false,
            "synchronous": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_resp.status(), StatusCode::CREATED);
    let inbox_resp: Value = client
        .get(format!(
            "http://{addr}/v1/inbox?repo={}",
            urlencoding_minimal(&repo.path().to_string_lossy())
        ))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let inbox_items = inbox_resp["items"].as_array().expect("inbox items");
    assert!(
        inbox_items
            .iter()
            .any(|item| item["todo_id"] == blocked_todo_id),
        "GET /v1/inbox must surface bound todo_id; got: {inbox_resp}"
    );

    // 7. Default omitted-todo_id behavior preserved unchanged: creates a fresh Decapod todo.
    let before_count = list_local_todo_ids(repo.path()).len();
    let default_resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", &auth)
        .json(&json!({
            "repo": repo.path().to_string_lossy(),
            "intent": "Default run without todo_id",
            "synchronous": true,
            "run_project_tests": false,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(default_resp.status(), StatusCode::CREATED);
    let default_detail: Value = default_resp.json().await.unwrap();
    let created_id = default_detail["summary"]["todo_id"]
        .as_str()
        .expect("default run creates a todo_id")
        .to_string();
    assert_ne!(created_id, existing_todo_id);
    assert_eq!(list_local_todo_ids(repo.path()).len(), before_count + 1);

    let _ = tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn remote_backend_todo_binding_fails_closed_without_sqlite_fallback_37() {
    let remote_repo = make_remote_configured_repo("cloud");
    assert!(!remote_repo.path().join(".decapod/data/decapod.db").exists());

    // 1. Native (local-only) adapter refuses remote-configured repo fail-closed with zero SQLite fallback.
    let native = Arc::new(NativeDecapodAdapter::new("pincher-37-remote-native"));
    let cache_native = TempDir::new().unwrap();
    let runtime_native = PincherRuntime::new(
        native,
        Arc::new(ScriptedProvider::new(vec![])),
        RunEventStore::new(cache_native.path()),
        "pincher-37-remote-native",
    );
    let token = "pincher-37-remote-token-0123456";
    let state_native = ServerState::new(
        runtime_native,
        None,
        SecretString::new(token),
        vec![remote_repo.path().to_path_buf()],
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        serve_on_listener(listener, state_native, async move {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({
            "repo": remote_repo.path().to_string_lossy(),
            "intent": "Bind remote todo",
            "todo_id": "feat_01m9remote00001",
            "synchronous": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "BACKEND_CONFIGURATION_MISMATCH");
    assert!(
        !remote_repo.path().join(".decapod/data/decapod.db").exists(),
        "remote backend mismatch must never fall back to local SQLite"
    );
    let _ = tx.send(());
    let _ = srv.await;

    // 2. Process adapter against an unreachable remote backend fails closed with 503 and preserves operation_id.
    let bin_dir = TempDir::new().unwrap();
    let fake_decapod = write_executable(
        bin_dir.path(),
        "fake-decapod-remote",
        r#"#!/bin/sh
echo '{"status":"error","code":"REMOTE_UNREACHABLE","message":"remote backend timed out","operation_id":"op_01m9remote77"}' >&2
exit 1
"#,
    );
    let proc_adapter =
        Arc::new(ProcessDecapodAdapter::new("pincher-37-remote-proc").with_binary(&fake_decapod));
    let cache_proc = TempDir::new().unwrap();
    let runtime_proc = PincherRuntime::new(
        proc_adapter,
        Arc::new(ScriptedProvider::new(vec![])),
        RunEventStore::new(cache_proc.path()),
        "pincher-37-remote-proc",
    );
    let state_proc = ServerState::new(
        runtime_proc,
        None,
        SecretString::new(token),
        vec![remote_repo.path().to_path_buf()],
    );
    let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let (tx2, rx2) = oneshot::channel::<()>();
    let srv2 = tokio::spawn(async move {
        serve_on_listener(listener2, state_proc, async move {
            let _ = rx2.await;
        })
        .await
        .unwrap();
    });

    let resp2 = client
        .post(format!("http://{addr2}/v1/intents"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({
            "repo": remote_repo.path().to_string_lossy(),
            "intent": "Bind remote todo via CLI",
            "todo_id": "feat_01m9remote00001",
            "synchronous": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body2: Value = resp2.json().await.unwrap();
    assert_eq!(body2["code"], "TODO_BACKEND_UNAVAILABLE");
    assert!(
        body2["error"]
            .as_str()
            .unwrap_or_default()
            .contains("op_01m9remote77"),
        "remote failure must preserve operation_id; got: {body2}"
    );
    assert!(
        !remote_repo.path().join(".decapod/data/decapod.db").exists(),
        "remote CLI failure must never fall back to local SQLite"
    );

    let _ = tx2.send(());
    let _ = srv2.await;
}

#[tokio::test]
async fn closed_and_foreign_claimed_todos_fail_closed_without_duplicate_creation_37() {
    let repo = make_initialized_local_repo();
    let closed_todo_id = add_local_todo(repo.path(), "Already completed task");
    let claimed_todo_id = add_local_todo(repo.path(), "Claimed by peer agent");
    let store_root = repo.path().join(".decapod").join("data");

    // Mark first task closed/done and second task claimed by another agent.
    let closed_task = todo::get_task(&store_root, &closed_todo_id)
        .expect("get closed task")
        .expect("closed task exists");
    let store = decapod_kernel::core::store::Store {
        kind: decapod_kernel::core::store::StoreKind::Repo,
        root: store_root.clone(),
    };
    todo::update_status(
        &store,
        &closed_todo_id,
        closed_task.revision,
        &closed_task.status,
        "done",
        "task.done",
        json!({}),
    )
    .expect("complete closed_todo");
    todo::claim_task_with_lease(
        &store_root,
        &claimed_todo_id,
        "other-agent-owner",
        todo::ClaimMode::Exclusive,
        Some(3600),
        None,
    )
    .expect("claim by peer agent");
    let initial_ids = list_local_todo_ids(repo.path());

    let cache = TempDir::new().unwrap();
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-37-conflicts"));
    let runtime = PincherRuntime::new(
        kernel,
        Arc::new(ScriptedProvider::new(vec![])),
        RunEventStore::new(cache.path()),
        "pincher-37-conflicts",
    );
    let token = "pincher-37-conflict-token-01234";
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
    let auth = format!("Bearer {token}");

    // 1. Closed todo -> 409 TODO_NOT_OPEN.
    let closed_resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", &auth)
        .json(&json!({
            "repo": repo.path().to_string_lossy(),
            "intent": "Try to bind closed todo",
            "todo_id": closed_todo_id,
            "synchronous": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(closed_resp.status(), StatusCode::CONFLICT);
    let closed_body: Value = closed_resp.json().await.unwrap();
    assert_eq!(closed_body["code"], "TODO_NOT_OPEN");

    // 2. Foreign-claimed todo -> 409 TODO_ALREADY_CLAIMED.
    let claimed_resp = client
        .post(format!("http://{addr}/v1/intents"))
        .header("Authorization", &auth)
        .json(&json!({
            "repo": repo.path().to_string_lossy(),
            "intent": "Try to bind foreign-claimed todo",
            "todo_id": claimed_todo_id,
            "synchronous": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(claimed_resp.status(), StatusCode::CONFLICT);
    let claimed_body: Value = claimed_resp.json().await.unwrap();
    assert_eq!(claimed_body["code"], "TODO_ALREADY_CLAIMED");

    // Zero duplicate todos created.
    assert_eq!(list_local_todo_ids(repo.path()), initial_ids);

    let _ = tx.send(());
    let _ = srv.await;
}

#[tokio::test]
async fn process_adapter_not_found_envelope_returns_404_and_cli_rejects_bad_todo_id_37() {
    let remote_repo = make_remote_configured_repo("cloud");
    let bin_dir = TempDir::new().unwrap();
    let fake_decapod_not_found = write_executable(
        bin_dir.path(),
        "fake-decapod-not-found",
        r#"#!/bin/sh
echo '{"cmd":"todo.get","item":null,"status":"not_found"}'
exit 0
"#,
    );
    let proc_adapter = Arc::new(
        ProcessDecapodAdapter::new("pincher-37-proc-nf").with_binary(&fake_decapod_not_found),
    );
    let err = proc_adapter
        .verify_existing_task(remote_repo.path(), "feat_01m9absent00001")
        .expect_err("not_found status must fail closed");
    let binding = err
        .downcast_ref::<TodoBindingError>()
        .expect("typed TodoBindingError");
    assert!(matches!(binding, TodoBindingError::NotFound { .. }));
    assert!(
        !remote_repo.path().join(".decapod/data/decapod.db").exists(),
        "process adapter not_found must never touch local SQLite"
    );

    // CLI entrypoint rejects malformed/flag-like --todo-id fail-closed before running.
    let pincher_bin = env!("CARGO_BIN_EXE_pincher");
    let out = Command::new(pincher_bin)
        .args([
            "run",
            "--repo",
            &remote_repo.path().to_string_lossy(),
            "--intent",
            "Test invalid todo_id CLI rejection",
            "--todo-id=--bad-flag",
        ])
        .output()
        .expect("run pincher binary");
    assert!(
        !out.status.success(),
        "malformed --todo-id must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("INVALID_TODO_ID"),
        "expected INVALID_TODO_ID on stderr; got: {stderr}"
    );
}

fn urlencoding_minimal(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            other => {
                out.push_str(&format!("%{other:02X}"));
            }
        }
    }
    out
}

#[test]
fn native_successor_reuses_a_local_sidecar_task_without_initializing_legacy_storage() {
    let sandbox = TempDir::new().unwrap();
    let root = sandbox.path().join("project");
    fs::create_dir_all(root.join(".decapod/data")).unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.name", "Pincher Test"]);
    git(&["config", "user.email", "pincher-test@example.com"]);
    fs::write(
        root.join(".decapod/config.toml"),
        "schema_version = \"1.0.0\"\n[custody]\nisolation = \"worktree\"\n[repo]\nbackend = \"local\"\nbase_branch = \"main\"\nmode = \"local\"\n[state]\nbackend = \"sidecar\"\nremote_provisioning = \"manual\"\n",
    )
    .unwrap();
    git(&["add", ".decapod/config.toml"]);
    git(&["commit", "-m", "Local sidecar project"]);
    let target = decapod_kernel::core::state_runtime::resolve_target_for_project(&root).unwrap();
    let legacy = root.join(".decapod/data/decapod.db");
    let actor = "pincher-successor";
    let adapter = NativeDecapodAdapter::new(actor);

    let missing = adapter
        .verify_existing_task(&root, "feat_01m9absent00001")
        .unwrap_err();
    assert!(matches!(
        missing.downcast_ref::<TodoBindingError>(),
        Some(TodoBindingError::NotFound { .. })
    ));
    assert!(!target.local_state_dir.exists());
    assert!(!legacy.exists());

    let task_id = add_local_todo(&root, "Complete original work");
    assert!(target.local_state_dir.is_dir());
    let first = adapter
        .bind_existing_task(&root, actor, &task_id, "Inspect project")
        .unwrap();
    assert_eq!(first.task_id, task_id);
    let original = adapter
        .ensure_isolated_worktree(&root, actor, &task_id, "original")
        .unwrap();
    let draft = original.worktree_path.join("pending.txt");
    fs::write(&draft, "Preserved draft\n").unwrap();
    let replacement = NativeDecapodAdapter::new(actor);
    let rebound = replacement
        .bind_existing_task(&root, actor, &task_id, "Continue after correction")
        .unwrap();
    assert_eq!(rebound.task_id, task_id);
    assert_eq!(rebound.owner, actor);
    let successor = replacement
        .ensure_isolated_worktree(&root, actor, &task_id, "continuation")
        .unwrap();
    assert_eq!(successor, original);
    assert_eq!(fs::read_to_string(draft).unwrap(), "Preserved draft\n");
    let store = root.join(".decapod/data");
    todo::check_authoring(&store, &successor.worktree_path, actor, false)
        .expect("renewed binding must admit existing checkout without a second refresh");
    let binding = todo::lookup_authoring_binding(&store, &successor.worktree_path)
        .unwrap()
        .unwrap();
    assert_eq!(binding.task_id, task_id);
    assert_eq!(binding.agent_id, actor);
    assert_eq!(
        replacement.current_task_lease_generation(&root, &task_id),
        Some(u64::try_from(binding.lease_generation).unwrap())
    );
    let other = NativeDecapodAdapter::new("unrelated-agent");
    let denied = other
        .bind_existing_task(&root, "unrelated-agent", &task_id, "Continue")
        .unwrap_err();
    assert!(matches!(
        denied.downcast_ref::<TodoBindingError>(),
        Some(TodoBindingError::AlreadyClaimed { .. })
    ));
    assert_eq!(list_local_todo_ids(&root), vec![task_id]);
    assert!(!legacy.exists());
}
