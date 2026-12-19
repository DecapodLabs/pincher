use pincher::RunEventStore;
use pincher::kernel_adapter::{GovernanceKernel, NativeDecapodAdapter};
use pincher::orchestration::{
    ActiveWorkstreamRef, AuthorizedRepoEntry, ESTATE_ROUTING_SCHEMA_V1, EstateRoutingDisposition,
    EstateRoutingRequest, HarnessRoute, IntentScopeKind, ORCHESTRATION_ENVELOPE_SCHEMA_V1,
    OrchestrationEnvelope, OrchestratorPolicy, PromptSource, RecentIntentRef, RouteSource,
    RoutingConfigError, THREAD_ZERO_ID, parse_agent_routing_toml, recheck_estate_admission,
    resolve_estate_routing,
};
use pincher::provider::{OpenAiCompatibleProvider, ScriptedProvider, ScriptedTurn, SecretString};
use pincher::runtime::PincherRuntime;
use pincher::server::{ServerState, serve_on_listener};
use std::collections::BTreeMap;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn init_git_repo(product_name: &str, routing_toml: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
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
    dir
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

async fn start_test_server(
    provider: Arc<ScriptedProvider>,
    allowed_repos: Vec<std::path::PathBuf>,
) -> (String, String, oneshot::Sender<()>) {
    let kernel: Arc<dyn GovernanceKernel> =
        Arc::new(NativeDecapodAdapter::new("pincher-estate-test"));
    let store = RunEventStore::new(TempDir::new().unwrap().keep());
    let runtime = PincherRuntime::new(kernel, provider, store, "pincher-estate-test");
    let token = "test-estate-token-53".to_string();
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

/// (a) Unambiguous estate-level task without preselected repo (`repo == None`).
#[tokio::test]
async fn unambiguous_estate_level_task_routes_without_preselected_repo_and_is_idempotent() {
    let repo_dir = init_git_repo("alpha-service", primary_secondary_routing_toml());
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["Audited alpha-service cleanly without preselected repo.".to_string()],
        tool_calls: vec![],
    }]));
    let (base_url, token, shutdown) =
        start_test_server(provider.clone(), vec![repo_dir.path().to_path_buf()]).await;

    let client = reqwest::Client::new();

    // GET /v1/routing without ?repo=... returns estate inventory + Thread 0 metadata.
    let routing_resp = client
        .get(format!("{base_url}/v1/routing"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("GET /v1/routing");
    assert_eq!(routing_resp.status(), reqwest::StatusCode::OK);
    let routing_json: serde_json::Value = routing_resp.json().await.expect("routing json");
    assert_eq!(routing_json["schema_version"], ESTATE_ROUTING_SCHEMA_V1);
    assert_eq!(routing_json["scope"], "estate");
    assert_eq!(routing_json["orchestration_thread"], THREAD_ZERO_ID);
    assert_eq!(
        routing_json["authorized_inventory"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // POST /v1/intents with NO `repo` field (repo == None), read-only to avoid needing full git/decapod init.
    let body = serde_json::json!({
        "intent": "Inspect alpha-service configuration and report health",
        "request_mode": "read_only",
        "synchronous": true,
        "correlation_id": "corr_estate_a_001",
        "idempotency_key": "idem_estate_a_001"
    });
    let resp = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .expect("POST /v1/intents");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let json: serde_json::Value = resp.json().await.expect("resp json");
    assert_eq!(json["correlation_id"], "corr_estate_a_001");
    assert_eq!(json["idempotency_key"], "idem_estate_a_001");
    assert_eq!(json["estate_routing"]["disposition"], "read_only_inquiry");
    assert_eq!(
        json["estate_routing"]["admitted_before_effect"],
        serde_json::Value::Bool(true)
    );
    assert_eq!(json["effective_route"]["harness"], "antigravity");
    let first_run_id = json["run_id"].as_str().expect("run_id").to_string();

    // Retry with the same idempotency_key (e.g. after network retry or agent replacement):
    // must replay identically with ZERO duplicate execution.
    let retry_resp = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .expect("retry POST /v1/intents");
    assert_eq!(retry_resp.status(), reqwest::StatusCode::OK);
    let retry_json: serde_json::Value = retry_resp.json().await.expect("retry json");
    assert_eq!(
        retry_json["idempotent_replay"],
        serde_json::Value::Bool(true)
    );
    assert_eq!(retry_json["run_id"], first_run_id);
    assert_eq!(retry_json["correlation_id"], "corr_estate_a_001");
    assert_eq!(retry_json["idempotency_key"], "idem_estate_a_001");

    let _ = shutdown.send(());
}

/// (b) Cross-repo task routes via Thread 0 with failover and stable correlation/idempotency.
#[test]
fn cross_repo_task_uses_thread_zero_with_failover_and_stable_correlation() {
    let routing_a = parse_agent_routing_toml(&format!(
        "schema_version = \"1.0.0\"\n{}\n",
        primary_secondary_routing_toml()
    ))
    .unwrap();
    let inventory = vec![
        AuthorizedRepoEntry {
            repo_id: "DecapodLabs/pincher".to_string(),
            repo_path: "/estate/pincher".to_string(),
            aliases: vec!["pincher".to_string()],
            active_todos: vec![ActiveWorkstreamRef {
                repo_id: "DecapodLabs/pincher".to_string(),
                todo_id: "code_01pincher".to_string(),
                run_id: Some("run_p1".to_string()),
                title: "Estate routing".to_string(),
                state: "active".to_string(),
                worktree_path: None,
                correlation_id: None,
            }],
            supports_thread_zero: true,
            routing: routing_a.clone(),
        },
        AuthorizedRepoEntry {
            repo_id: "DecapodLabs/amnion".to_string(),
            repo_path: "/estate/amnion".to_string(),
            aliases: vec!["amnion".to_string()],
            active_todos: vec![ActiveWorkstreamRef {
                repo_id: "DecapodLabs/amnion".to_string(),
                todo_id: "code_01amnion".to_string(),
                run_id: Some("run_a1".to_string()),
                title: "Wire estate client".to_string(),
                state: "active".to_string(),
                worktree_path: None,
                correlation_id: None,
            }],
            supports_thread_zero: true,
            routing: routing_a,
        },
    ];

    let req = EstateRoutingRequest {
        user_prompt: "Coordinate estate routing release across pincher and amnion".to_string(),
        preselected_repo: None,
        candidate_repo_hints: vec![
            "DecapodLabs/pincher".to_string(),
            "DecapodLabs/amnion".to_string(),
        ],
        target_todo_id: None,
        target_run_id: None,
        requested_scope_kind: Some(IntentScopeKind::MultiWorkstreamCoordination),
        read_only: false,
        correlation_id: Some("corr_cross_942".to_string()),
        idempotency_key: Some("idem_cross_942".to_string()),
        thread_zero_supported: true,
    };

    // Primary unavailable -> fails over to secondary (claude) while keeping Thread 0 & stable IDs.
    let mut unavailable = BTreeMap::new();
    unavailable.insert("antigravity".to_string(), "rate_limited".to_string());

    let mut decision =
        resolve_estate_routing(&req, &inventory, None, None, "fallback-model", &unavailable)
            .expect("cross-repo Thread 0 resolution");

    assert_eq!(
        decision.disposition,
        EstateRoutingDisposition::EstateThreadZero
    );
    assert_eq!(
        decision.scope_kind,
        IntentScopeKind::MultiWorkstreamCoordination
    );
    assert_eq!(
        decision.orchestration_thread.as_deref(),
        Some(THREAD_ZERO_ID)
    );
    assert_eq!(decision.resolved_repos.len(), 2);
    assert_eq!(decision.target_workstreams.len(), 2);
    assert_eq!(decision.correlation_id, "corr_cross_942");
    assert_eq!(decision.idempotency_key, "idem_cross_942");
    let route = decision.resolved_route.as_ref().expect("resolved_route");
    assert!(route.failed_over);
    assert_eq!(
        route.selected,
        HarnessRoute::new("claude", "claude-sonnet-4-5")
    );

    // Live admission recheck with secondary ALSO unavailable (agent replacement / failover to tertiary):
    // preserves exact correlation_id and idempotency_key!
    unavailable.insert("claude".to_string(), "agent_replaced".to_string());
    let recheck = recheck_estate_admission(
        &mut decision,
        &inventory,
        None,
        None,
        "fallback-model",
        &unavailable,
    )
    .expect("recheck failover to tertiary");
    assert!(recheck.admitted);
    assert_eq!(recheck.correlation_id, "corr_cross_942");
    assert_eq!(recheck.idempotency_key, "idem_cross_942");
    assert_eq!(
        recheck.effective_route.unwrap().selected,
        HarnessRoute::new("pincher", "meta/llama-3.3-70b-instruct")
    );
    assert!(decision.admitted_before_effect);

    // If Thread 0 is unsupported, fail closed with ThreadZeroUnsupported (never fabricate).
    let mut unsupported_req = req.clone();
    unsupported_req.thread_zero_supported = false;
    let err = resolve_estate_routing(
        &unsupported_req,
        &inventory,
        None,
        None,
        "fallback-model",
        &BTreeMap::new(),
    )
    .expect_err("must fail closed when Thread 0 is unsupported");
    assert!(matches!(
        err,
        RoutingConfigError::ThreadZeroUnsupported { .. }
    ));
}

/// (c) Existing-work steering resolves owning authorized repo & preserves governed todo mapping.
#[test]
fn existing_work_steering_resolves_repo_from_todo_or_recent_intents_without_duplicate() {
    let routing = parse_agent_routing_toml(&format!(
        "schema_version = \"1.0.0\"\n{}\n",
        primary_secondary_routing_toml()
    ))
    .unwrap();
    let inventory = vec![
        AuthorizedRepoEntry {
            repo_id: "DecapodLabs/pincher".to_string(),
            repo_path: "/estate/pincher".to_string(),
            aliases: vec!["pincher".to_string()],
            active_todos: vec![ActiveWorkstreamRef {
                repo_id: "DecapodLabs/pincher".to_string(),
                todo_id: "code_01ma78steer".to_string(),
                run_id: Some("run_steer_1".to_string()),
                title: "Fix release workflow".to_string(),
                state: "active".to_string(),
                worktree_path: Some(".decapod/workspaces/steer".to_string()),
                correlation_id: Some("corr_steer_1".to_string()),
            }],
            supports_thread_zero: true,
            routing: routing.clone(),
        },
        AuthorizedRepoEntry {
            repo_id: "DecapodLabs/darkmatter".to_string(),
            repo_path: "/estate/darkmatter".to_string(),
            aliases: vec!["darkmatter".to_string()],
            active_todos: vec![],
            supports_thread_zero: true,
            routing,
        },
    ];

    // Steer existing governed todo with repo == None.
    let req = EstateRoutingRequest {
        user_prompt: "Check why the tag push failed and add a fail-fast token check".to_string(),
        preselected_repo: None,
        candidate_repo_hints: vec![],
        target_todo_id: Some("code_01ma78steer".to_string()),
        target_run_id: None,
        requested_scope_kind: None,
        read_only: false,
        correlation_id: None,
        idempotency_key: None,
        thread_zero_supported: true,
    };

    let decision = resolve_estate_routing(
        &req,
        &inventory,
        None,
        None,
        "fallback-model",
        &BTreeMap::new(),
    )
    .expect("steer existing workstream");

    assert_eq!(
        decision.disposition,
        EstateRoutingDisposition::SteerExistingWorkstream
    );
    assert_eq!(decision.scope_kind, IntentScopeKind::SteerExistingTodo);
    assert_eq!(decision.resolved_repos.len(), 1);
    assert_eq!(decision.resolved_repos[0].repo_id, "DecapodLabs/pincher");
    assert_eq!(decision.target_workstreams.len(), 1);
    assert_eq!(decision.target_workstreams[0].todo_id, "code_01ma78steer");
    assert_eq!(
        decision.resolved_route.as_ref().unwrap().selected,
        HarnessRoute::new("antigravity", "gemini-2.5-pro")
    );

    // Steering via recent_intents on OrchestrationEnvelope when not in active_todos also works.
    let envelope = OrchestrationEnvelope {
        schema_version: ORCHESTRATION_ENVELOPE_SCHEMA_V1.to_string(),
        user_prompt: "Continue the previous darkmatter workstream".to_string(),
        source: PromptSource::Text,
        repo_id: String::new(),
        orchestrator_policy: OrchestratorPolicy::PrimaryFirst,
        effective_route: None,
        route_source: RouteSource::RepoConfig,
        fallback_chain: vec![],
        available_harnesses: vec![],
        recent_intents: vec![RecentIntentRef {
            prompts_ago: 1,
            id: "int_dm_1".to_string(),
            repo_id: "DecapodLabs/darkmatter".to_string(),
            prompt: "Upgrade pincher dep".to_string(),
            state: "ack".to_string(),
            summary: None,
            run_id: Some("run_dm_99".to_string()),
            todo_id: Some("code_01dm99".to_string()),
            worktree_path: None,
            created_at: None,
        }],
        orchestration_directive: OrchestrationEnvelope::default_directive().to_string(),
        usage_posture: None,
    };
    let steer_via_env = EstateRoutingRequest {
        user_prompt: envelope.user_prompt.clone(),
        preselected_repo: None,
        candidate_repo_hints: vec![],
        target_todo_id: Some("code_01dm99".to_string()),
        target_run_id: None,
        requested_scope_kind: None,
        read_only: false,
        correlation_id: None,
        idempotency_key: None,
        thread_zero_supported: true,
    };
    let env_decision = resolve_estate_routing(
        &steer_via_env,
        &inventory,
        Some(&envelope),
        None,
        "fallback-model",
        &BTreeMap::new(),
    )
    .expect("steer via envelope recent_intents");
    assert_eq!(
        env_decision.disposition,
        EstateRoutingDisposition::SteerExistingWorkstream
    );
    assert_eq!(
        env_decision.resolved_repos[0].repo_id,
        "DecapodLabs/darkmatter"
    );
    assert_eq!(env_decision.target_workstreams[0].todo_id, "code_01dm99");
}

/// (d) Ambiguous target clarification: multiple authorized repos with no disambiguation
/// MUST ask for clarification (state = "question"), NEVER pick an arbitrary default repo,
/// and make ZERO provider calls.
#[tokio::test]
async fn ambiguous_target_requests_clarification_without_arbitrary_default_repo() {
    let repo_a = init_git_repo("alpha-repo", primary_secondary_routing_toml());
    let repo_b = init_git_repo("beta-repo", primary_secondary_routing_toml());

    // ScriptedProvider with ZERO turns: any provider invocation would panic/fail!
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (base_url, token, shutdown) = start_test_server(
        provider,
        vec![repo_a.path().to_path_buf(), repo_b.path().to_path_buf()],
    )
    .await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "intent": "Fix the failing CI workflow",
            "synchronous": true
        }))
        .send()
        .await
        .expect("POST /v1/intents");

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let json: serde_json::Value = resp.json().await.expect("clarification json");
    assert_eq!(json["state"], "question");
    assert_eq!(
        json["estate_routing"]["disposition"],
        "clarification_required"
    );
    assert_eq!(
        json["estate_routing"]["admitted_before_effect"],
        serde_json::Value::Bool(false)
    );
    assert!(json["question"].as_str().unwrap().contains("alpha-repo"));
    assert!(json["question"].as_str().unwrap().contains("beta-repo"));
    let candidates: Vec<&str> = json["candidate_repos"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(candidates, vec!["alpha-repo", "beta-repo"]);

    // Also verify read-only estate inquiry across multiple repos returns honest read-only result
    // without executing or mutating anything.
    let ro_resp = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "intent": "What repositories are in my estate?",
            "request_mode": "read_only",
            "synchronous": true
        }))
        .send()
        .await
        .expect("POST /v1/intents read_only");
    assert_eq!(ro_resp.status(), reqwest::StatusCode::OK);
    let ro_json: serde_json::Value = ro_resp.json().await.expect("read_only json");
    assert_eq!(ro_json["state"], "result");
    assert_eq!(ro_json["read_only"], serde_json::Value::Bool(true));
    assert_eq!(
        ro_json["estate_routing"]["disposition"],
        "read_only_inquiry"
    );

    let _ = shutdown.send(());
}

/// (e) Unauthorized scope fails closed (403 UNAUTHORIZED_REPO_SCOPE) both at routing
/// and upon live authorization revocation before effect.
#[tokio::test]
async fn unauthorized_scope_fails_closed_at_routing_and_admission_recheck() {
    let allowed_repo = init_git_repo("allowed-repo", primary_secondary_routing_toml());
    let unauthorized_repo = init_git_repo("secret-repo", primary_secondary_routing_toml());

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let (base_url, token, shutdown) =
        start_test_server(provider, vec![allowed_repo.path().to_path_buf()]).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "intent": "Modify secret-repo",
            "candidate_repos": [unauthorized_repo.path().to_string_lossy()],
            "synchronous": true
        }))
        .send()
        .await
        .expect("POST /v1/intents unauthorized");

    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    let json: serde_json::Value = resp.json().await.expect("error json");
    assert_eq!(json["code"], "UNAUTHORIZED_REPO_SCOPE");

    // Also test live revocation between routing and pre-effect admission recheck:
    let entry = AuthorizedRepoEntry {
        repo_id: "allowed-repo".to_string(),
        repo_path: allowed_repo.path().to_string_lossy().to_string(),
        aliases: vec!["allowed-repo".to_string()],
        active_todos: vec![],
        supports_thread_zero: true,
        routing: None,
    };
    let req = EstateRoutingRequest {
        user_prompt: "Run maintenance".to_string(),
        preselected_repo: None,
        candidate_repo_hints: vec!["allowed-repo".to_string()],
        ..Default::default()
    };
    let mut decision = resolve_estate_routing(
        &req,
        std::slice::from_ref(&entry),
        None,
        None,
        "fallback",
        &BTreeMap::new(),
    )
    .expect("initial routing succeeds");
    assert!(!decision.admitted_before_effect);

    // Revoke authorization before effect -> recheck_estate_admission MUST fail closed!
    let err = recheck_estate_admission(
        &mut decision,
        &[], // revoked!
        None,
        None,
        "fallback",
        &BTreeMap::new(),
    )
    .expect_err("revoked repo must fail closed at admission recheck");
    assert!(matches!(err, RoutingConfigError::UnauthorizedScope { .. }));
    assert_eq!(
        decision.disposition,
        EstateRoutingDisposition::DeniedUnauthorizedScope
    );
    assert!(!decision.admitted_before_effect);

    let _ = shutdown.send(());
}

/// (f) Disconnected/failure honesty: when all routes are unavailable, returns 503
/// ALL_ROUTES_UNAVAILABLE, never fabricates an ack, and does NOT poison idempotency cache
/// so a subsequent retry after recovery succeeds with the same correlation/idempotency key.
#[tokio::test]
async fn disconnected_routes_fail_honestly_without_fabricated_ack_and_allow_clean_retry() {
    let repo_dir = init_git_repo("honest-repo", primary_secondary_routing_toml());
    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedTurn::Response {
        deltas: vec!["Recovered cleanly after route restoration.".to_string()],
        tool_calls: vec![],
    }]));
    let (base_url, token, shutdown) =
        start_test_server(provider, vec![repo_dir.path().to_path_buf()]).await;

    let client = reqwest::Client::new();

    // All three configured routes unavailable/disconnected -> 503 ALL_ROUTES_UNAVAILABLE, no fabricated ack.
    let governed_fail_resp = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "intent": "Fix honest-repo bug",
            "synchronous": true,
            "correlation_id": "corr_honest_53",
            "idempotency_key": "idem_honest_53",
            "unavailable_harnesses": {
                "antigravity": "disconnected",
                "claude": "disconnected",
                "pincher": "disconnected"
            }
        }))
        .send()
        .await
        .expect("POST /v1/intents all routes disconnected");

    assert_eq!(
        governed_fail_resp.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    let fail_json: serde_json::Value = governed_fail_resp.json().await.expect("503 json");
    assert_eq!(fail_json["code"], "ALL_ROUTES_UNAVAILABLE");
    assert!(fail_json.get("run_id").is_none());

    // Now retry with the SAME correlation_id and idempotency_key once tertiary is back online:
    // because the failed attempt was NEVER cached as an ack, recovery succeeds cleanly!
    let recovered_resp = client
        .post(format!("{base_url}/v1/intents"))
        .bearer_auth(&token)
        .json(&serde_json::json!({
            "intent": "Audit honest-repo status",
            "request_mode": "read_only",
            "synchronous": true,
            "correlation_id": "corr_honest_53",
            "idempotency_key": "idem_honest_53",
            "unavailable_harnesses": {
                "antigravity": "disconnected",
                "claude": "disconnected"
            }
        }))
        .send()
        .await
        .expect("POST /v1/intents recovered");

    assert_eq!(recovered_resp.status(), reqwest::StatusCode::CREATED);
    let recovered_json: serde_json::Value = recovered_resp.json().await.expect("recovered json");
    assert_eq!(recovered_json["correlation_id"], "corr_honest_53");
    assert_eq!(recovered_json["idempotency_key"], "idem_honest_53");
    assert_eq!(recovered_json["effective_route"]["harness"], "pincher");
    assert_eq!(
        recovered_json["route_resolution"]["failed_over"],
        serde_json::Value::Bool(true)
    );

    let _ = shutdown.send(());
}
