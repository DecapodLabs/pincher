use pincher::host_contract::{
    CompositionSessionState, CompositionTargetBinding, DISPATCH_RECEIPT_SCHEMA_VERSION,
    DISPATCH_TARGET_SCHEMA_VERSION, DispatchReceipt, DispatchTargetIdentity, DispatchTargetState,
    RequestMode, RunEventStore,
};
use pincher::kernel_adapter::{GovernanceKernel, NativeDecapodAdapter};
use pincher::orchestration::{
    AuthorizedRepoEntry, EstateRoutingDisposition, EstateRoutingRequest, HarnessRoute,
    IntentScopeKind, ORCHESTRATION_ENVELOPE_SCHEMA_V1, OrchestrationEnvelope, OrchestratorPolicy,
    PromptSource, RouteSource, resolve_estate_routing,
};
use pincher::provider::{OpenAiCompatibleProvider, ScriptedProvider, ScriptedTurn, SecretString};
use pincher::runtime::PincherRuntime;
use pincher::server::{ServerState, serve_on_listener};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn init_git_repo_at(root: &Path, product_name: &str, routing_toml: &str) {
    fs::create_dir_all(root).expect("create repo dir");
    Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(root)
        .output()
        .expect("git init");
    Command::new("git")
        .args(["config", "user.email", "test@pincher.local"])
        .current_dir(root)
        .output()
        .expect("git email");
    Command::new("git")
        .args(["config", "user.name", "Pincher Test"])
        .current_dir(root)
        .output()
        .expect("git name");
    Command::new("git")
        .args(["config", "commit.gpgsign", "false"])
        .current_dir(root)
        .output()
        .expect("git gpgsign");
    fs::write(root.join("README.md"), format!("# {product_name}\n")).expect("write README");
    fs::create_dir_all(root.join(".decapod")).expect("mkdir .decapod");
    let config = format!(
        r#"schema_version = "1.0.0"

[repo]
product_name = "{product_name}"
backend = "local"

[workspace]
min_free_bytes = 0

{routing_toml}
"#
    );
    fs::write(root.join(".decapod/config.toml"), config).expect("write config.toml");
    Command::new("git")
        .args(["add", "."])
        .current_dir(root)
        .output()
        .expect("git add");
    Command::new("git")
        .args(["commit", "-m", "initial commit"])
        .current_dir(root)
        .output()
        .expect("git commit");
}

fn primary_secondary_routing_toml() -> &'static str {
    r#"[agent.routing]
orchestrator_policy = "primary_first"

[agent.routing.primary]
harness = "antigravity"
model = "gemini-2.5-pro"

[agent.routing.secondary]
harness = "claude"
model = "claude-sonnet-4-5"

[agent.routing.tertiary]
harness = "pincher"
model = "meta/llama-3.3-70b-instruct""#
}

async fn start_test_server_with_store(
    provider: Arc<ScriptedProvider>,
    store: RunEventStore,
    allowed_repos: Vec<PathBuf>,
    default_agent: &str,
) -> (String, String, oneshot::Sender<()>) {
    let kernel: Arc<dyn GovernanceKernel> = Arc::new(NativeDecapodAdapter::new(default_agent));
    let runtime = PincherRuntime::new(kernel, provider, store, default_agent);
    let token = "test-dispatch-target-token-58".to_string();
    let state = ServerState::new(
        runtime,
        None::<Arc<OpenAiCompatibleProvider>>,
        SecretString::new(token.clone()),
        allowed_repos,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve_on_listener(listener, state, async move {
            let _ = rx.await;
        })
        .await;
    });
    (format!("http://{addr}"), token, tx)
}

/// 1. Two repositories with identical basenames, relative paths, product_names,
///    and identical task titles must be unmistakably disambiguated and never
///    silently misrouted; displayed bindings must match independent dispatch receipts.
#[tokio::test]
async fn two_repos_with_identical_names_and_task_titles_are_disambiguated_and_verified() {
    let workspace = TempDir::new().expect("tempdir");
    let repo_a = workspace.path().join("org-a").join("service");
    let repo_b = workspace.path().join("org-b").join("service");
    init_git_repo_at(&repo_a, "service", primary_secondary_routing_toml());
    init_git_repo_at(&repo_b, "service", primary_secondary_routing_toml());

    let store_dir = TempDir::new().expect("store dir");
    let store = RunEventStore::new(store_dir.path());
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["Completed in org-a/service.".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["Completed in org-b/service.".to_string()],
            tool_calls: vec![],
        },
    ]));
    let (base_url, token, shutdown) = start_test_server_with_store(
        provider.clone(),
        store.clone(),
        vec![repo_a.clone(), repo_b.clone()],
        "agent-main",
    )
    .await;
    let client = reqwest::Client::new();

    // Estate GET /v1/routing surfaces `unresolved` target and distinct canonical identities.
    let routing_resp: serde_json::Value = client
        .get(format!("{base_url}/v1/routing"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("get routing")
        .json()
        .await
        .expect("json");
    assert_eq!(
        routing_resp["selected_target"]["binding_state"],
        "unresolved"
    );
    let ids = routing_resp["repo_identities"]
        .as_array()
        .expect("repo_identities");
    assert_eq!(ids.len(), 2);
    let id_a = ids[0]["repo_identity"].as_str().unwrap().to_string();
    let id_b = ids[1]["repo_identity"].as_str().unwrap().to_string();
    let fp_a = ids[0]["repo_fingerprint"].as_str().unwrap().to_string();
    let fp_b = ids[1]["repo_fingerprint"].as_str().unwrap().to_string();
    assert_ne!(
        id_a, id_b,
        "identical-name repos must have distinct repo_identity"
    );
    assert_ne!(
        fp_a, fp_b,
        "identical-name repos must have distinct repo_fingerprint"
    );
    assert!(id_a.starts_with("service@"));
    assert!(id_b.starts_with("service@"));

    // Ambiguous hint `service` must return ClarificationRequired (NEVER silently pick repo A).
    let ambiguous_resp: serde_json::Value = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "intent": "Fix retry backoff",
            "candidate_repos": ["service"],
            "synchronous": true,
            "run_project_tests": false
        }))
        .send()
        .await
        .expect("ambiguous post")
        .json()
        .await
        .expect("json");
    assert_eq!(ambiguous_resp["state"], "question");
    assert_eq!(
        ambiguous_resp["estate_routing"]["disposition"],
        "clarification_required"
    );
    assert_eq!(provider.call_count(), 0);

    // Dispatch identical task title to repo A and repo B using their exact canonical paths.
    let mut dispatches = Vec::new();
    for (idx, (repo_path, expected_id, expected_fp)) in
        [(&repo_a, &id_a, &fp_a), (&repo_b, &id_b, &fp_b)]
            .into_iter()
            .enumerate()
    {
        let idem_key = format!("idem-identical-title-{idx}");
        let resp = client
            .post(format!("{base_url}/v1/intents"))
            .bearer_auth(&token)
            .json(&serde_json::json!({
                "repo": repo_path.to_string_lossy(),
                "intent": "Fix retry backoff",
                "mode": "read_only",
                "synchronous": true,
                "run_project_tests": false,
                "idempotency_key": idem_key,
                "composition_binding": {
                    "draft_id": format!("draft-{idx}"),
                    "expected_repo_identity": expected_id,
                    "expected_repo_fingerprint": expected_fp
                }
            }))
            .send()
            .await
            .expect("dispatch");
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
        let body: serde_json::Value = resp.json().await.expect("json");
        let displayed: DispatchTargetIdentity =
            serde_json::from_value(body["active_target"].clone()).expect("active_target");
        let receipt_from_resp: DispatchReceipt =
            serde_json::from_value(body["dispatch_receipt"].clone()).expect("dispatch_receipt");
        // Independently read the persisted DispatchReceipt from RunEventStore.
        let independent_receipt = store
            .load_dispatch_receipt(&idem_key)
            .expect("load receipt")
            .expect("receipt persisted");
        assert_eq!(
            receipt_from_resp.receipt_sha256,
            independent_receipt.receipt_sha256
        );
        assert!(independent_receipt.verify_integrity());
        assert!(independent_receipt.matches_displayed_target(&displayed));
        assert_eq!(
            displayed.repo_identity.as_deref(),
            Some(expected_id.as_str())
        );
        assert_eq!(
            displayed.repo_fingerprint.as_deref(),
            Some(expected_fp.as_str())
        );
        assert!(displayed.compact_label.contains(expected_id));
        dispatches.push((displayed, independent_receipt));
    }

    assert_ne!(
        dispatches[0].0.binding_fingerprint,
        dispatches[1].0.binding_fingerprint
    );
    assert_ne!(
        dispatches[0].1.receipt_sha256,
        dispatches[1].1.receipt_sha256
    );
    let _ = shutdown.send(());
}

/// 2. Multiple agents in a single repository: distinct agent identities and
///    wrong-agent negative control.
#[tokio::test]
async fn multiple_agents_in_single_repo_have_distinct_targets_and_reject_cross_agent_binding() {
    let workspace = TempDir::new().expect("tempdir");
    let repo = workspace.path().join("mono-repo");
    init_git_repo_at(&repo, "mono-repo", primary_secondary_routing_toml());

    let store_dir = TempDir::new().expect("store dir");
    let store = RunEventStore::new(store_dir.path());
    let provider_a = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["Agent alpha response.".to_string()],
        tool_calls: vec![],
    }]));
    let provider_b = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["Agent beta response.".to_string()],
        tool_calls: vec![],
    }]));
    let (base_url_a, token_a, shutdown_a) = start_test_server_with_store(
        provider_a.clone(),
        store.clone(),
        vec![repo.clone()],
        "agent-alpha",
    )
    .await;
    let (base_url_b, token_b, shutdown_b) = start_test_server_with_store(
        provider_b.clone(),
        store.clone(),
        vec![repo.clone()],
        "agent-beta",
    )
    .await;
    let client = reqwest::Client::new();

    let resp_a: serde_json::Value = client
        .post(format!("{base_url_a}/v1/intents"))
        .bearer_auth(&token_a)
        .json(&serde_json::json!({
            "repo": repo.to_string_lossy(),
            "intent": "Audit module A",
            "agent_id": "agent-alpha",
            "mode": "read_only",
            "synchronous": true,
            "run_project_tests": false,
            "idempotency_key": "idem-multi-agent-alpha"
        }))
        .send()
        .await
        .expect("agent alpha")
        .json()
        .await
        .expect("json");

    let resp_b: serde_json::Value = client
        .post(format!("{base_url_b}/v1/intents"))
        .bearer_auth(&token_b)
        .json(&serde_json::json!({
            "repo": repo.to_string_lossy(),
            "intent": "Audit module B",
            "agent_id": "agent-beta",
            "mode": "read_only",
            "synchronous": true,
            "run_project_tests": false,
            "idempotency_key": "idem-multi-agent-beta"
        }))
        .send()
        .await
        .expect("agent beta")
        .json()
        .await
        .expect("json");

    let target_a: DispatchTargetIdentity =
        serde_json::from_value(resp_a["active_target"].clone()).unwrap();
    let target_b: DispatchTargetIdentity =
        serde_json::from_value(resp_b["active_target"].clone()).unwrap();
    assert_eq!(target_a.agent_id.as_deref(), Some("agent-alpha"));
    assert_eq!(target_b.agent_id.as_deref(), Some("agent-beta"));
    assert_ne!(target_a.binding_fingerprint, target_b.binding_fingerprint);
    assert!(target_a.compact_label.contains("agent-alpha"));
    assert!(target_b.compact_label.contains("agent-beta"));

    // Verify both match independent receipts.
    let rcpt_a = store
        .load_dispatch_receipt("idem-multi-agent-alpha")
        .unwrap()
        .unwrap();
    let rcpt_b = store
        .load_dispatch_receipt("idem-multi-agent-beta")
        .unwrap()
        .unwrap();
    assert!(rcpt_a.matches_displayed_target(&target_a));
    assert!(rcpt_b.matches_displayed_target(&target_b));

    // Negative control: prompt bound to agent-alpha sent to agent-beta's run fails closed!
    let calls_before = provider_b.call_count();
    let run_b_id = target_b.run_id.clone().unwrap();
    let wrong_agent_resp = client
        .post(format!("{base_url_b}/v1/runs/{run_b_id}/message"))
        .bearer_auth(&token_b)
        .json(&serde_json::json!({
            "repo": repo.to_string_lossy(),
            "message": "Intended for agent-alpha only",
            "composition_binding": CompositionTargetBinding::from_target(
                &target_a,
                Some("draft-alpha-only".to_string()),
                false
            )
        }))
        .send()
        .await
        .expect("wrong agent message");
    assert_eq!(wrong_agent_resp.status(), reqwest::StatusCode::CONFLICT);
    let err_body: serde_json::Value = wrong_agent_resp.json().await.unwrap();
    assert_eq!(err_body["code"], "TARGET_BINDING_MISMATCH");
    assert_eq!(err_body["draft_preserved"], true);
    assert_eq!(err_body["draft_id"], "draft-alpha-only");
    assert_eq!(
        provider_b.call_count(),
        calls_before,
        "wrong-agent target must incur zero provider calls"
    );
    let _ = shutdown_a.send(());
    let _ = shutdown_b.send(());
}

/// 3. Changed model/harness: strict pin rejects silent switch while explicit
///    `allow_fallback_route: true` succeeds across configured failover and
///    matches independent dispatch receipt.
#[tokio::test]
async fn changed_model_harness_blocks_silent_switch_and_permits_explicit_failover() {
    let workspace = TempDir::new().expect("tempdir");
    let repo = workspace.path().join("route-repo");
    init_git_repo_at(&repo, "route-repo", primary_secondary_routing_toml());

    let store_dir = TempDir::new().expect("store dir");
    let store = RunEventStore::new(store_dir.path());
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["Executed via secondary failover route.".to_string()],
        tool_calls: vec![],
    }]));
    let (base_url, token, shutdown) = start_test_server_with_store(
        provider.clone(),
        store.clone(),
        vec![repo.clone()],
        "agent-route",
    )
    .await;
    let client = reqwest::Client::new();

    let envelope = OrchestrationEnvelope {
        schema_version: ORCHESTRATION_ENVELOPE_SCHEMA_V1.to_string(),
        user_prompt: "Analyze routing behavior".to_string(),
        source: PromptSource::Text,
        repo_id: "route-repo".to_string(),
        orchestrator_policy: OrchestratorPolicy::PrimaryFirst,
        effective_route: Some(HarnessRoute::new("antigravity", "gemini-2.5-pro")),
        route_source: RouteSource::RepoConfig,
        fallback_chain: vec![
            HarnessRoute::new("antigravity", "gemini-2.5-pro"),
            HarnessRoute::new("claude", "claude-sonnet-4-5"),
        ],
        available_harnesses: Vec::new(),
        recent_intents: Vec::new(),
        orchestration_directive: String::new(),
        usage_posture: None,
    };

    // Strict pin (`allow_fallback_route: false`) rejects when primary is unavailable and secondary is selected.
    let strict_resp = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "repo": repo.to_string_lossy(),
            "intent": "Analyze routing behavior",
            "mode": "read_only",
            "synchronous": true,
            "run_project_tests": false,
            "orchestration_envelope": envelope,
            "unavailable_harnesses": { "antigravity": "quota_exhausted" },
            "composition_binding": {
                "draft_id": "draft-strict-model",
                "expected_harness": "antigravity",
                "expected_model": "gemini-2.5-pro",
                "allow_fallback_route": false
            }
        }))
        .send()
        .await
        .expect("strict route post");
    assert_eq!(strict_resp.status(), reqwest::StatusCode::CONFLICT);
    let strict_body: serde_json::Value = strict_resp.json().await.unwrap();
    assert_eq!(strict_body["code"], "TARGET_BINDING_MISMATCH");
    assert_eq!(strict_body["draft_preserved"], true);
    assert_eq!(provider.call_count(), 0);

    // Explicit `allow_fallback_route: true` permits configured failover to secondary route.
    let failover_resp = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "repo": repo.to_string_lossy(),
            "intent": "Analyze routing behavior",
            "mode": "read_only",
            "synchronous": true,
            "run_project_tests": false,
            "idempotency_key": "idem-failover-58",
            "orchestration_envelope": envelope,
            "unavailable_harnesses": { "antigravity": "quota_exhausted" },
            "composition_binding": {
                "draft_id": "draft-strict-model",
                "expected_harness": "antigravity",
                "expected_model": "gemini-2.5-pro",
                "allow_fallback_route": true
            }
        }))
        .send()
        .await
        .expect("failover post");
    let failover_status = failover_resp.status();
    let failover_body: serde_json::Value = failover_resp.json().await.unwrap();
    assert_eq!(
        failover_status,
        reqwest::StatusCode::CREATED,
        "unexpected failover response: {failover_body}"
    );
    let displayed: DispatchTargetIdentity =
        serde_json::from_value(failover_body["active_target"].clone()).unwrap();
    assert_eq!(displayed.harness.as_deref(), Some("claude"));
    assert_eq!(displayed.model.as_deref(), Some("claude-sonnet-4-5"));
    assert!(displayed.compact_label.contains("claude/claude-sonnet-4-5"));

    let rcpt = store
        .load_dispatch_receipt("idem-failover-58")
        .unwrap()
        .unwrap();
    assert!(rcpt.fallback_applied);
    assert_eq!(rcpt.draft_id.as_deref(), Some("draft-strict-model"));
    assert!(rcpt.matches_displayed_target(&displayed));
    let _ = shutdown.send(());
}

/// 4. Concurrent worktrees, never guessing cwd from tool calls, and stale worktree detection.
#[tokio::test]
async fn concurrent_worktrees_never_guess_cwd_and_detect_stale_missing_worktree() {
    let workspace = TempDir::new().expect("tempdir");
    let repo = workspace.path().join("wt-repo");
    init_git_repo_at(&repo, "wt-repo", primary_secondary_routing_toml());

    let wt_a = workspace.path().join("wt-alpha");
    let wt_b = workspace.path().join("wt-beta");
    fs::create_dir_all(&wt_a).unwrap();
    fs::create_dir_all(&wt_b).unwrap();

    // Two concurrent worktrees in the same repo produce distinct bindings.
    let target_wt_a = DispatchTargetIdentity::selected(
        &repo,
        Some("wt-repo"),
        Some(wt_a.to_string_lossy().to_string()),
        Some("agent/a/task-1".to_string()),
        Some("agent-a".to_string()),
        Some("antigravity".to_string()),
        Some("gemini-2.5-pro".to_string()),
        Some("todo_a".to_string()),
        Some("run_a".to_string()),
        RequestMode::GovernedChange,
        vec!["src/a.rs".to_string()],
    );
    let target_wt_b = DispatchTargetIdentity::selected(
        &repo,
        Some("wt-repo"),
        Some(wt_b.to_string_lossy().to_string()),
        Some("agent/b/task-2".to_string()),
        Some("agent-a".to_string()),
        Some("antigravity".to_string()),
        Some("gemini-2.5-pro".to_string()),
        Some("todo_b".to_string()),
        Some("run_b".to_string()),
        RequestMode::GovernedChange,
        vec!["src/b.rs".to_string()],
    );
    assert_ne!(
        target_wt_a.binding_fingerprint,
        target_wt_b.binding_fingerprint
    );
    assert!(target_wt_a.compact_label.contains("wt:wt-alpha"));
    assert!(target_wt_b.compact_label.contains("wt:wt-beta"));

    // Cross-worktree binding fails closed.
    let bind_a =
        CompositionTargetBinding::from_target(&target_wt_a, Some("draft-wt-a".into()), false);
    let err = bind_a.verify_against(&target_wt_b, false).unwrap_err();
    assert_eq!(err.code, "TARGET_BINDING_MISMATCH");
    assert!(err.mismatched_fields.contains(&"worktree_path".to_string()));
    assert!(err.draft_preserved);

    // Unbound worktree (read-only inquiry) MUST remain `None` (`wt:unbound`) — NEVER guessed from tool invocations!
    let store_dir = TempDir::new().expect("store dir");
    let store = RunEventStore::new(store_dir.path());
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["Read-only answer referencing /some/other/dir/file.rs".to_string()],
        tool_calls: vec![],
    }]));
    let (base_url, token, shutdown) = start_test_server_with_store(
        provider.clone(),
        store.clone(),
        vec![repo.clone()],
        "agent-ro",
    )
    .await;
    let client = reqwest::Client::new();
    let ro_resp: serde_json::Value = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "repo": repo.to_string_lossy(),
            "intent": "Explain README without creating a worktree",
            "mode": "read_only",
            "synchronous": true,
            "run_project_tests": false
        }))
        .send()
        .await
        .expect("ro post")
        .json()
        .await
        .unwrap();
    let ro_target: DispatchTargetIdentity =
        serde_json::from_value(ro_resp["active_target"].clone()).unwrap();
    let canon_repo = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert_eq!(
        ro_target.worktree_path.as_deref(),
        Some(canon_repo.as_str()),
        "worktree_path must come strictly from typed host state (canonical repo root), never guessed from tool/transcript paths"
    );
    assert!(
        !ro_target
            .worktree_path
            .as_deref()
            .unwrap_or("")
            .contains("/some/other/dir")
    );
    // And when no worktree is bound on a selected target, it remains `None` (`wt:unbound`).
    let unbound_selected = DispatchTargetIdentity::selected(
        &repo,
        Some("wt-repo"),
        None,
        None,
        Some("agent-ro".into()),
        Some("antigravity".into()),
        Some("gemini-2.5-pro".into()),
        None,
        None,
        RequestMode::ReadOnly,
        Vec::new(),
    );
    assert_eq!(unbound_selected.worktree_path, None);
    assert!(unbound_selected.compact_label.contains("wt:unbound"));

    // Stale selection check: marking a target stale fails closed with STALE_TARGET_BINDING.
    let mut stale_target = target_wt_a.clone();
    stale_target.mark_stale("worktree retired by concurrent session");
    assert_eq!(stale_target.binding_state, DispatchTargetState::Stale);
    assert!(stale_target.compact_label.starts_with("[stale]"));
    let stale_err = bind_a.verify_against(&stale_target, false).unwrap_err();
    assert_eq!(stale_err.code, "STALE_TARGET_BINDING");
    assert!(stale_err.draft_preserved);

    let _ = shutdown.send(());
}

/// 5. Tab/worktree switch while composing & cancelled redirect preserve drafts
///    and prevent silent retargeting.
#[test]
fn tab_switch_while_composing_and_cancelled_redirect_preserve_drafts() {
    let workspace = TempDir::new().expect("tempdir");
    let repo_a = workspace.path().join("tab-a");
    let repo_b = workspace.path().join("tab-b");
    init_git_repo_at(&repo_a, "tab-a", "");
    init_git_repo_at(&repo_b, "tab-b", "");

    let target_a = DispatchTargetIdentity::selected(
        &repo_a,
        Some("tab-a"),
        None,
        None,
        Some("agent-1".into()),
        Some("antigravity".into()),
        Some("gemini-2.5-pro".into()),
        None,
        None,
        RequestMode::GovernedChange,
        Vec::new(),
    );
    let target_b = DispatchTargetIdentity::selected(
        &repo_b,
        Some("tab-b"),
        None,
        None,
        Some("agent-2".into()),
        Some("claude".into()),
        Some("claude-sonnet-4-5".into()),
        None,
        None,
        RequestMode::GovernedChange,
        Vec::new(),
    );

    let mut session = CompositionSessionState::new(target_a.clone());
    assert_eq!(
        session.selected_target.binding_state,
        DispatchTargetState::SelectedTarget
    );
    assert!(session.bound_execution.is_none());

    // Operator starts composing draft-1 bound to target_a.
    session.upsert_draft("draft-1", "Refactor retry queue in tab-a");

    // Operator switches tab to target_b while composing.
    session.switch_selected_target(target_b.clone());
    assert_eq!(
        session.selected_target.repo_fingerprint,
        target_b.repo_fingerprint
    );

    // Attempting to dispatch draft-1 while on tab-b MUST fail closed and preserve draft-1!
    let mismatch = session
        .prepare_dispatch("draft-1", false)
        .expect_err("must block silent retargeting");
    assert_eq!(mismatch.code, "TARGET_BINDING_MISMATCH");
    assert!(mismatch.draft_preserved);
    assert_eq!(
        session.drafts.get("draft-1").unwrap().text,
        "Refactor retry queue in tab-a"
    );
    assert_eq!(
        session
            .drafts
            .get("draft-1")
            .unwrap()
            .bound_target
            .repo_fingerprint,
        target_a.repo_fingerprint
    );

    // Operator cancels redirect -> returns to target_a, draft-1 intact, dispatch now permitted!
    assert!(session.cancel_redirect());
    assert_eq!(
        session.selected_target.repo_fingerprint,
        target_a.repo_fingerprint
    );
    let (draft_text, binding) = session
        .prepare_dispatch("draft-1", false)
        .expect("dispatch succeeds after cancelling redirect");
    assert_eq!(draft_text, "Refactor retry queue in tab-a");
    assert_eq!(binding.draft_id.as_deref(), Some("draft-1"));

    // Confirm dispatch records bound_execution separately from selected_target and clears draft.
    let mut bound_exec = target_a.clone();
    bound_exec.binding_state = DispatchTargetState::BoundExecution;
    bound_exec.run_id = Some("run_confirmed_1".into());
    bound_exec.recompute_derived();
    let receipt = DispatchReceipt::new_verified(
        "corr_1".into(),
        "idem_1".into(),
        Some("draft-1".into()),
        "run_confirmed_1".into(),
        None,
        bound_exec.clone(),
        true,
        false,
        false,
    );
    session.confirm_dispatched(&receipt);
    assert_eq!(
        session.bound_execution.as_ref().unwrap().binding_state,
        DispatchTargetState::BoundExecution
    );
    assert!(session.drafts.is_empty());
}

/// 6. Cold resume, interrupted acknowledgement, and agent replacement preserve
///    exactly-once dispatch and reject wrong-target replay.
#[tokio::test]
async fn cold_resume_and_interrupted_ack_preserve_exactly_once_dispatch_and_reject_wrong_target() {
    let workspace = TempDir::new().expect("tempdir");
    let repo_a = workspace.path().join("cold-a");
    let repo_b = workspace.path().join("cold-b");
    init_git_repo_at(&repo_a, "cold-a", primary_secondary_routing_toml());
    init_git_repo_at(&repo_b, "cold-b", primary_secondary_routing_toml());

    let store_dir = TempDir::new().expect("store dir");
    let store = RunEventStore::new(store_dir.path());

    // Server #1 accepts the dispatch and persists the receipt; simulate client
    // losing the HTTP response (interrupted acknowledgement) and server restarting.
    let provider_1 = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["First and only execution.".to_string()],
        tool_calls: vec![],
    }]));
    let (base_url_1, token_1, shutdown_1) = start_test_server_with_store(
        provider_1.clone(),
        store.clone(),
        vec![repo_a.clone(), repo_b.clone()],
        "agent-primary",
    )
    .await;
    let client = reqwest::Client::new();

    let first_resp: serde_json::Value = client
        .post(format!("{base_url_1}/v1/intents"))
        .bearer_auth(&token_1)
        .json(&serde_json::json!({
            "repo": repo_a.to_string_lossy(),
            "intent": "Exactly-once task",
            "mode": "read_only",
            "synchronous": true,
            "run_project_tests": false,
            "correlation_id": "corr-cold-58",
            "idempotency_key": "idem-cold-58"
        }))
        .send()
        .await
        .expect("initial dispatch")
        .json()
        .await
        .unwrap();
    let original_run_id = first_resp["run_id"].as_str().unwrap().to_string();
    let original_target: DispatchTargetIdentity =
        serde_json::from_value(first_resp["active_target"].clone()).unwrap();
    let original_receipt: DispatchReceipt =
        serde_json::from_value(first_resp["dispatch_receipt"].clone()).unwrap();
    assert_eq!(provider_1.call_count(), 1);
    let _ = shutdown_1.send(());

    // Server #2 starts cold (fresh ServerState, empty in-memory cache, replacement agent)
    // backed by the same persisted RunEventStore.
    let provider_2 = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["MUST NEVER EXECUTE DUPLICATE".to_string()],
        tool_calls: vec![],
    }]));
    let (base_url_2, token_2, shutdown_2) = start_test_server_with_store(
        provider_2.clone(),
        store.clone(),
        vec![repo_a.clone(), repo_b.clone()],
        "agent-replacement",
    )
    .await;

    // Retry with same idempotency_key after cold restart replays the exact persisted
    // receipt & run_id with ZERO provider calls.
    let replay_resp = client
        .post(format!("{base_url_2}/v1/intents"))
        .bearer_auth(&token_2)
        .json(&serde_json::json!({
            "repo": repo_a.to_string_lossy(),
            "intent": "Exactly-once task",
            "mode": "read_only",
            "synchronous": true,
            "run_project_tests": false,
            "correlation_id": "corr-cold-58",
            "idempotency_key": "idem-cold-58"
        }))
        .send()
        .await
        .expect("cold replay");
    assert_eq!(replay_resp.status(), reqwest::StatusCode::OK);
    let replay_body: serde_json::Value = replay_resp.json().await.unwrap();
    assert_eq!(replay_body["idempotent_replay"], true);
    assert_eq!(replay_body["run_id"], original_run_id);
    assert_eq!(replay_body["correlation_id"], "corr-cold-58");
    assert_eq!(
        provider_2.call_count(),
        0,
        "cold-resume replay must execute zero duplicate turns"
    );
    let replayed_target: DispatchTargetIdentity =
        serde_json::from_value(replay_body["active_target"].clone()).unwrap();
    let replayed_receipt: DispatchReceipt =
        serde_json::from_value(replay_body["dispatch_receipt"].clone()).unwrap();
    assert!(replayed_receipt.replayed);
    assert!(replayed_receipt.verify_integrity());
    assert_eq!(
        replayed_receipt.receipt_sha256,
        original_receipt.receipt_sha256
    );
    assert!(replayed_receipt.matches_displayed_target(&original_target));
    assert!(replayed_receipt.matches_displayed_target(&replayed_target));

    // Wrong-target negative control: replaying with a composition_binding pinned to
    // repo_b must fail closed with 409 TARGET_BINDING_MISMATCH!
    let (id_b, fp_b) = DispatchTargetIdentity::canonical_repo_identity(&repo_b, Some("cold-b"));
    let wrong_replay = client
        .post(format!("{base_url_2}/v1/intents"))
        .bearer_auth(&token_2)
        .json(&serde_json::json!({
            "repo": repo_a.to_string_lossy(),
            "intent": "Exactly-once task",
            "mode": "read_only",
            "synchronous": true,
            "run_project_tests": false,
            "idempotency_key": "idem-cold-58",
            "composition_binding": {
                "draft_id": "draft-wrong-repo",
                "expected_repo_identity": id_b,
                "expected_repo_fingerprint": fp_b
            }
        }))
        .send()
        .await
        .expect("wrong target replay");
    assert_eq!(wrong_replay.status(), reqwest::StatusCode::CONFLICT);
    let wrong_body: serde_json::Value = wrong_replay.json().await.unwrap();
    assert_eq!(wrong_body["code"], "TARGET_BINDING_MISMATCH");
    assert_eq!(wrong_body["draft_preserved"], true);
    assert_eq!(provider_2.call_count(), 0);

    let _ = shutdown_2.send(());
}

/// 7. Verify all 6 DispatchTargetState variants and estate-level canonical
///    disambiguation for identical-name AuthorizedRepoEntry items.
#[test]
fn all_target_states_are_distinct_and_estate_router_disambiguates_identical_repo_names() {
    let workspace = TempDir::new().expect("tempdir");
    let repo_1 = workspace.path().join("east").join("payments");
    let repo_2 = workspace.path().join("west").join("payments");
    init_git_repo_at(&repo_1, "payments", "");
    init_git_repo_at(&repo_2, "payments", "");

    let entry_1 = AuthorizedRepoEntry {
        repo_id: "payments".to_string(),
        repo_path: repo_1.to_string_lossy().to_string(),
        aliases: vec!["payments".to_string()],
        active_todos: Vec::new(),
        supports_thread_zero: true,
        routing: None,
    };
    let entry_2 = AuthorizedRepoEntry {
        repo_id: "payments".to_string(),
        repo_path: repo_2.to_string_lossy().to_string(),
        aliases: vec!["payments".to_string()],
        active_todos: Vec::new(),
        supports_thread_zero: true,
        routing: None,
    };
    let inventory = vec![entry_1.clone(), entry_2.clone()];

    // Ambiguous preselected name `payments` returns ClarificationRequired with canonical identities.
    let ambig = resolve_estate_routing(
        &EstateRoutingRequest {
            user_prompt: "Check webhook retries".to_string(),
            preselected_repo: Some("payments".to_string()),
            requested_scope_kind: Some(IntentScopeKind::NewGovernedTodo),
            ..Default::default()
        },
        &inventory,
        None,
        None,
        "meta/llama-3.3-70b-instruct",
        &BTreeMap::new(),
    )
    .expect("resolve ambiguous");
    assert_eq!(
        ambig.disposition,
        EstateRoutingDisposition::ClarificationRequired
    );
    assert_eq!(ambig.candidate_repos.len(), 2);
    assert!(
        ambig
            .candidate_repos
            .contains(&entry_1.canonical_repo_identity())
    );
    assert!(
        ambig
            .candidate_repos
            .contains(&entry_2.canonical_repo_identity())
    );

    // Disambiguated canonical_repo_identity resolves uniquely to repo_2!
    let resolved = resolve_estate_routing(
        &EstateRoutingRequest {
            user_prompt: "Check webhook retries".to_string(),
            preselected_repo: Some(entry_2.canonical_repo_identity()),
            requested_scope_kind: Some(IntentScopeKind::NewGovernedTodo),
            ..Default::default()
        },
        &inventory,
        None,
        None,
        "meta/llama-3.3-70b-instruct",
        &BTreeMap::new(),
    )
    .expect("resolve unique");
    assert_eq!(
        resolved.disposition,
        EstateRoutingDisposition::ResolvedSingleRepo
    );
    assert_eq!(resolved.resolved_repos.len(), 1);
    assert_eq!(resolved.resolved_repos[0].repo_path, entry_2.repo_path);

    // Verify all 6 states produce distinct tags and valid schema versions.
    let selected = DispatchTargetIdentity::selected(
        &repo_1,
        Some("payments"),
        None,
        None,
        Some("agent-1".into()),
        Some("antigravity".into()),
        Some("gemini-2.5-pro".into()),
        None,
        None,
        RequestMode::GovernedChange,
        Vec::new(),
    );
    let mut bound = selected.clone();
    bound.binding_state = DispatchTargetState::BoundExecution;
    bound.recompute_derived();
    let mut idle = selected.clone();
    idle.binding_state = DispatchTargetState::Idle;
    idle.recompute_derived();
    let mut stale = selected.clone();
    stale.mark_stale("custody expired");
    let unresolved = DispatchTargetIdentity::unresolved("estate", "2 repos match");
    let unknown = DispatchTargetIdentity::unknown("host state unavailable");

    assert_eq!(selected.schema_version, DISPATCH_TARGET_SCHEMA_VERSION);
    assert!(selected.compact_label.starts_with("[selected]"));
    assert!(bound.compact_label.starts_with("[bound]"));
    assert!(idle.compact_label.starts_with("[idle]"));
    assert!(stale.compact_label.starts_with("[stale]"));
    assert!(unresolved.compact_label.starts_with("[unresolved]"));
    assert!(unknown.compact_label.starts_with("[unknown]"));
    assert_eq!(
        DISPATCH_RECEIPT_SCHEMA_VERSION,
        "pincher.dispatch_receipt.v1"
    );
}

#[tokio::test]
async fn design_replay_requires_identical_authorized_work_even_after_restart() {
    use pincher::host_contract::{DesignDispatch, DesignReferences};
    use serde_json::json;
    let workspace = TempDir::new().unwrap();
    let a = workspace.path().join("a");
    let b = workspace.path().join("b");
    for path in [&a, &b] {
        init_git_repo_at(path, "sample", primary_secondary_routing_toml());
    }
    let store_dir = TempDir::new().unwrap();
    let store = RunEventStore::new(store_dir.path());
    let refs = DesignReferences {
        proposal_sha256: "a".repeat(64),
        requirements_sha256: vec!["b".repeat(64)],
    };
    let paths = vec!["src".to_owned()];
    let base = "c".repeat(40);
    let intent = "Export inventory";
    let mut receipt = DispatchReceipt::new_verified(
        "review".into(),
        "replay".into(),
        None,
        "run_example".into(),
        None,
        DispatchTargetIdentity::selected(
            &a,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            RequestMode::GovernedChange,
            paths.clone(),
        ),
        true,
        false,
        false,
    );
    receipt.design = DesignDispatch::bind(refs.clone(), &base, &paths, intent, None);
    assert!(!receipt.verify_integrity());
    receipt.receipt_sha256 = receipt.compute_receipt_sha256();
    assert!(receipt.verify_integrity());
    store.save_dispatch_receipt(&receipt).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (url, token, shutdown) = start_test_server_with_store(
        provider.clone(),
        store.clone(),
        vec![a.clone(), b.clone()],
        "replacement",
    )
    .await;
    let client = reqwest::Client::new();
    let body = json!({"repo": a, "intent": intent, "request_mode": "governed_change", "auto_init_local": false,
        "design": refs, "expected_base":base, "path_scope":paths,"idempotency_key":"replay","correlation_id":"review"});
    let send = |payload| {
        client
            .post(format!("{url}/v1/intents"))
            .bearer_auth(&token)
            .json(&payload)
            .send()
    };
    let response = send(body.clone()).await.unwrap();
    assert_eq!(response.status(), 200);
    let result: serde_json::Value = response.json().await.unwrap();
    assert_eq!(result["idempotent_replay"], true);
    assert_eq!(
        result["dispatch_receipt"]["design"]["references"],
        json!(refs)
    );
    assert!(!result.to_string().contains(intent));
    for (field, value) in [
        ("repo", json!(b)),
        ("expected_base", json!("d".repeat(40))),
        ("path_scope", json!(["tests"])),
        ("intent", json!("replaced")),
        ("design", json!(null)),
        ("correlation_id", json!("different")),
        (
            "design",
            json!({"proposal_sha256":"a".repeat(64),"requirements_sha256":["c".repeat(64)]}),
        ),
    ] {
        let mut changed = body.clone();
        changed[field] = value;
        assert_eq!(send(changed).await.unwrap().status(), 409, "{field}");
    }
    for (field, value) in [
        ("auto_init_local", json!(true)),
        ("expected_base", json!("missing")),
        ("path_scope", json!([])),
    ] {
        let mut changed = body.clone();
        changed[field] = value;
        assert_eq!(send(changed).await.unwrap().status(), 400, "{field}");
    }
    receipt.design.as_mut().unwrap().expected_base = "d".repeat(40);
    store.save_dispatch_receipt(&receipt).unwrap();
    assert_eq!(send(body).await.unwrap().status(), 409);
    assert_eq!(provider.call_count(), 0);
    let _ = shutdown.send(());
}

#[tokio::test]
async fn concurrent_identical_submissions_share_one_receipt() {
    let dir = TempDir::new().unwrap();
    let repo = dir.path().join("deduplication");
    init_git_repo_at(&repo, "concurrent", primary_secondary_routing_toml());
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["once".to_owned()],
        tool_calls: vec![],
    }]));
    let store = RunEventStore::new(dir.path().join("events"));
    let (url, token, shutdown) =
        start_test_server_with_store(provider.clone(), store, vec![repo.clone()], "agent").await;
    let client = reqwest::Client::new();
    let request = || {
        client.post(format!("{url}/v1/intents")).bearer_auth(&token).json(&serde_json::json!({
        "repo": repo,"intent":"inspect inventory","request_mode":"read_only","synchronous":true,"run_project_tests":false,"idempotency_key":"one-key"
    })).send()
    };
    let (a, b) = tokio::join!(request(), request());
    let a: serde_json::Value = a.unwrap().error_for_status().unwrap().json().await.unwrap();
    let b: serde_json::Value = b.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert!(a["run_id"].is_string());
    assert_eq!(a["run_id"], b["run_id"]);
    assert_eq!(a["dispatch_receipt"], b["dispatch_receipt"]);
    assert_ne!(a["idempotent_replay"], b["idempotent_replay"]);
    assert_eq!(provider.call_count(), 1);
    let _ = shutdown.send(());
}
