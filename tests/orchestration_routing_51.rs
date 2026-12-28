use pincher::RunEventStore;
use pincher::host_contract::RunDetail;
use pincher::kernel_adapter::{GovernanceKernel, NativeDecapodAdapter};
use pincher::orchestration::{
    AvailableHarness, BudgetSteeringAction, CANONICAL_HARNESS_IDS, CONCISE_LIFECYCLE_SCHEMA_V1,
    CanonicalHarness, ConciseLifecycleState, HarnessRoute, ORCHESTRATION_ENVELOPE_SCHEMA_V1,
    OrchestrationEnvelope, OrchestratorPolicy, PromptSource, QuotaPressure, RecentIntentRef,
    RouteSource, RoutingConfigError, UsageBudgetPosture, canonical_available_harnesses,
    is_canonical_harness, load_repo_agent_routing, parse_agent_routing_toml,
    resolve_route_with_failover,
};
use pincher::provider::{
    ModelToolCall, OpenAiCompatibleProvider, ScriptedProvider, ScriptedTurn, SecretString,
};
use pincher::runtime::PincherRuntime;
use pincher::server::{ServerState, serve_on_listener};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn init_git_repo_with_routing(routing_toml: &str) -> TempDir {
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
    fs::write(root.join("app.txt"), "value=ok\n").expect("write app.txt");
    fs::create_dir_all(root.join(".decapod")).expect("mkdir .decapod");
    fs::write(root.join(".decapod/config.toml"), routing_toml).expect("write config.toml");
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

fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ModelToolCall {
    ModelToolCall {
        id: id.to_string(),
        name: name.to_string(),
        arguments_json: args.to_string(),
    }
}

fn full_routing_toml() -> &'static str {
    r#"
schema_version = "1.0.0"

[repo]
product_name = "demo-repo"
backend = "local"

[workspace]
min_free_bytes = 0

[agent.routing]
orchestrator_policy = "primary_first"

[agent.routing.primary]
harness = "antigravity"
model = "gemini-2.5-pro"

[agent.routing.secondary]
harness = "claude"
model = "claude-sonnet-4-5"

[agent.routing.tertiary]
harness = "pincher"
model = "nvidia/nemotron-3-ultra-550b-a55b"
"#
}

#[test]
fn cli_inventory_is_passive_and_preserves_provider_windows() {
    use std::io::Write;
    use std::process::Stdio;
    let dir = TempDir::new().unwrap();
    fs::create_dir(dir.path().join("claude")).unwrap();
    fs::write(dir.path().join("codex"), "not executable").unwrap();
    let probe = |body: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pincher"))
            .env_clear()
            .env("PATH", dir.path())
            .args(["harnesses", "--agy-usage-stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let report = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"description":"omit_me","buckets":[{"id":"daily","remaining_fraction":0,"reset_time":"2027-01-01T00:00:00Z"},{"id":"weekly"}]}]}}}"#;
    let out = probe(report);
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("omit_me"));
    let observed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(observed["quota_buckets"][0]["remaining_fraction"], 0);
    assert_eq!(
        observed["quota_buckets"][0]["reset_time"],
        "2027-01-01T00:00:00Z"
    );
    assert!(observed["quota_buckets"][1]["remaining_fraction"].is_null());
    assert!(observed["signed_in"].as_object().unwrap().is_empty());
    for h in observed["available_harnesses"].as_array().unwrap() {
        assert_eq!(h["available"], h["id"] == "pincher");
        assert!(h["quota_remaining_pct"].is_null());
    }
    for bad in [
        report.replace(":0,", ":2,"),
        report.replace("weekly", "daily"),
        report.replace("2027-01-01T00:00:00Z", "invalid"),
    ] {
        let out = probe(&bad);
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn canonical_harness_lineup_accepts_four_and_rejects_bloat() {
    assert_eq!(
        CANONICAL_HARNESS_IDS,
        ["antigravity", "claude", "codex", "pincher"]
    );
    for id in [
        "antigravity",
        "claude",
        "codex",
        "pincher",
        "Antigravity",
        "PINCHER",
    ] {
        assert!(is_canonical_harness(id), "expected canonical: {id}");
    }
    for bloat in ["opencode", "pi", "amp", "aider", "cline", ""] {
        assert!(!is_canonical_harness(bloat), "must reject bloat: {bloat}");
    }
    let catalog = canonical_available_harnesses();
    assert_eq!(catalog.len(), 4);
    for external_id in ["antigravity", "claude", "codex"] {
        let entry = catalog
            .iter()
            .find(|h| h.id == external_id)
            .expect(external_id);
        assert_eq!(entry.models, vec!["latest".to_string()]);
    }
    let pincher_entry = catalog.iter().find(|h| h.id == "pincher").expect("pincher");
    assert!(pincher_entry.label.contains("NVIDIA NIM"));
    assert_eq!(
        pincher_entry.models,
        vec![
            "nvidia/nemotron-3-ultra-550b-a55b".to_string(),
            "mistralai/mistral-large-4-1t-a52b".to_string(),
            "qwen/qwen4-35b-a3b".to_string(),
        ]
    );
    let default_resolved =
        resolve_route_with_failover(None, None, None, "", &BTreeMap::new()).expect("default route");
    assert_eq!(
        default_resolved.selected,
        HarnessRoute::new("pincher", "nvidia/nemotron-3-ultra-550b-a55b")
    );
    assert_eq!(
        CanonicalHarness::parse("codex"),
        Some(CanonicalHarness::Codex)
    );
}

#[test]
fn parses_repo_agent_routing_and_rejects_non_canonical_bloat() {
    let parsed = parse_agent_routing_toml(full_routing_toml())
        .expect("parse valid routing")
        .expect("routing section present");
    assert_eq!(parsed.orchestrator_policy, OrchestratorPolicy::PrimaryFirst);
    assert_eq!(
        parsed.fallback_chain(),
        vec![
            HarnessRoute::new("antigravity", "gemini-2.5-pro"),
            HarnessRoute::new("claude", "claude-sonnet-4-5"),
            HarnessRoute::new("pincher", "nvidia/nemotron-3-ultra-550b-a55b"),
        ]
    );

    // Reject opencode / pi / amp bloat in .decapod/config.toml
    for bloat in ["opencode", "pi", "amp"] {
        let bad_toml = format!(
            r#"
[agent.routing]
orchestrator_policy = "primary_first"
[agent.routing.primary]
harness = "{bloat}"
model = "some-model"
"#
        );
        let err = parse_agent_routing_toml(&bad_toml).expect_err("must reject bloat harness");
        assert!(
            matches!(err, RoutingConfigError::UnsupportedHarness { .. }),
            "expected UnsupportedHarness for {bloat}, got {err:?}"
        );
    }

    // Absent [agent.routing] returns Ok(None) cleanly.
    let no_routing = parse_agent_routing_toml("schema_version = \"1.0.0\"\n").unwrap();
    assert!(no_routing.is_none());
}

#[test]
fn automatic_failover_walks_primary_secondary_tertiary_and_tracks_usage_steering() {
    let repo_routing = parse_agent_routing_toml(full_routing_toml())
        .unwrap()
        .unwrap();

    // Primary unavailable + secondary quota exhausted -> fails over cleanly to tertiary (pincher/NIM).
    let envelope = OrchestrationEnvelope {
        schema_version: ORCHESTRATION_ENVELOPE_SCHEMA_V1.to_string(),
        user_prompt: "following up on 3 prompts ago, run with antigravity if possible".to_string(),
        source: PromptSource::Voice,
        repo_id: "DecapodLabs/demo".to_string(),
        orchestrator_policy: OrchestratorPolicy::PrimaryFirst,
        effective_route: Some(HarnessRoute::new("antigravity", "gemini-2.5-pro")),
        route_source: RouteSource::RepoConfig,
        fallback_chain: repo_routing.fallback_chain(),
        available_harnesses: vec![
            AvailableHarness {
                id: "antigravity".to_string(),
                label: "Antigravity".to_string(),
                models: vec!["gemini-2.5-pro".to_string()],
                available: false,
                unavailable_reason: Some("rate_limited".to_string()),
                quota_remaining_pct: Some(50),
            },
            AvailableHarness {
                id: "claude".to_string(),
                label: "Claude".to_string(),
                models: vec!["claude-sonnet-4-5".to_string()],
                available: true,
                unavailable_reason: None,
                quota_remaining_pct: Some(0), // exhausted!
            },
            AvailableHarness {
                id: "pincher".to_string(),
                label: "Pincher (NVIDIA NIM / Open-Source)".to_string(),
                models: vec!["nvidia/nemotron-3-ultra-550b-a55b".to_string()],
                available: true,
                unavailable_reason: None,
                quota_remaining_pct: Some(12), // critical -> wrap up & handoff awareness
            },
        ],
        recent_intents: vec![RecentIntentRef {
            prompts_ago: 3,
            id: "int_prior_3".to_string(),
            repo_id: "DecapodLabs/demo".to_string(),
            prompt: "Audit token refresh flow".to_string(),
            state: "result".to_string(),
            summary: Some("Found stale refresh lock".to_string()),
            run_id: Some("run_prior_3".to_string()),
            todo_id: Some("code_01prior".to_string()),
            worktree_path: Some(".decapod/workspaces/prior".to_string()),
            created_at: Some("2026-12-18T20:00:00Z".to_string()),
        }],
        orchestration_directive: OrchestrationEnvelope::default_directive().to_string(),
        usage_posture: None,
    };

    let resolved = resolve_route_with_failover(
        Some(&repo_routing),
        Some(&envelope),
        None,
        "fallback-model",
        &BTreeMap::new(),
    )
    .expect("should fail over to tertiary");

    assert_eq!(
        resolved.selected,
        HarnessRoute::new("pincher", "nvidia/nemotron-3-ultra-550b-a55b")
    );
    assert!(resolved.failed_over);
    assert_eq!(resolved.failover_attempts.len(), 2);
    assert_eq!(resolved.failover_attempts[0].route.harness, "antigravity");
    assert!(
        resolved.failover_attempts[0]
            .reason
            .contains("rate_limited")
    );
    assert_eq!(resolved.failover_attempts[1].route.harness, "claude");
    assert!(resolved.failover_attempts[1].reason.contains("exhausted"));
    assert_eq!(resolved.usage_posture.pressure, QuotaPressure::Critical);
    assert_eq!(
        resolved.usage_posture.steering_action,
        BudgetSteeringAction::WrapUpAndHandoff
    );

    // When primary has 10% local budget remaining and secondary is available, usage_posture points
    // handoff_target to secondary so the orchestrator can wrap up and hand off cleanly.
    let low_quota_posture = UsageBudgetPosture::evaluate(
        Some(80_000),
        Some(10_000),
        None,
        Some(100_000),
        None,
        Some(HarnessRoute::new("claude", "claude-sonnet-4-5")),
    );
    assert_eq!(low_quota_posture.total_tokens, Some(90_000));
    assert_eq!(low_quota_posture.quota_remaining_pct, Some(10));
    let wire = serde_json::to_value(&low_quota_posture).unwrap();
    assert_eq!(wire["quota_remaining_pct"], 10);
    assert_eq!(
        serde_json::from_value::<UsageBudgetPosture>(wire).unwrap(),
        low_quota_posture
    );
    assert!(
        low_quota_posture
            .note
            .as_ref()
            .unwrap()
            .contains("Token budget")
    );
    let measured = UsageBudgetPosture::evaluate(None, None, Some(90), Some(100), Some(75), None);
    assert_eq!(measured.quota_remaining_pct, Some(10));
    assert_eq!(measured.pressure, QuotaPressure::Critical);
    let mut switched = envelope.clone();
    switched.usage_posture = Some(measured);
    switched.available_harnesses[2].quota_remaining_pct = None;
    let route = resolve_route_with_failover(
        Some(&repo_routing),
        Some(&switched),
        None,
        "default",
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(route.usage_posture.quota_remaining_pct, Some(10));
    assert_eq!(switched.available_harnesses[2].quota_remaining_pct, None);
    // A steering value with no source never marks the selected harness exhausted.
    switched.effective_route = Some(route.selected.clone());
    switched.usage_posture = Some(serde_json::from_str(r#"{"quota_remaining_pct":0}"#).unwrap());
    let fresh = resolve_route_with_failover(
        Some(&repo_routing),
        Some(&switched),
        None,
        "default",
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(fresh.selected, route.selected);
    assert_eq!(fresh.usage_posture.quota_remaining_pct, None);
    switched.available_harnesses[2].quota_remaining_pct = Some(101);
    assert!(switched.validate().is_err());
    switched.available_harnesses[2].quota_remaining_pct = None;
    switched
        .available_harnesses
        .push(switched.available_harnesses[2].clone());
    assert!(switched.validate().is_err());
    assert_eq!(low_quota_posture.pressure, QuotaPressure::Critical);
    assert_eq!(
        low_quota_posture.steering_action,
        BudgetSteeringAction::WrapUpAndHandoff
    );
    assert_eq!(
        low_quota_posture.handoff_target,
        Some(HarnessRoute::new("claude", "claude-sonnet-4-5"))
    );

    // Warning posture (25% remaining) surfaces StatusCheck.
    let warn_posture = UsageBudgetPosture::evaluate(
        None,
        None,
        Some(75_000),
        Some(100_000),
        None,
        Some(HarnessRoute::new("codex", "latest")),
    );
    assert_eq!(warn_posture.pressure, QuotaPressure::Warning);
    assert_eq!(
        warn_posture.steering_action,
        BudgetSteeringAction::StatusCheck
    );

    // All routes unavailable -> fail closed with AllRoutesUnavailable.
    let mut all_down = BTreeMap::new();
    all_down.insert("antigravity".to_string(), "offline".to_string());
    all_down.insert("claude".to_string(), "rate_limited".to_string());
    all_down.insert("pincher".to_string(), "timeout".to_string());
    let err = resolve_route_with_failover(Some(&repo_routing), None, None, "fallback", &all_down)
        .expect_err("all unavailable must fail closed");
    assert!(matches!(
        err,
        RoutingConfigError::AllRoutesUnavailable { attempts } if attempts.len() == 3
    ));
}

#[tokio::test]
async fn http_v1_intents_supports_orchestration_envelope_failover_and_concise_lifecycle() {
    let repo = init_git_repo_with_routing(full_routing_toml());
    let state_dir = TempDir::new().expect("state dir");
    let loaded = load_repo_agent_routing(repo.path())
        .expect("load repo routing")
        .expect("routing present");
    assert_eq!(loaded.fallback_chain().len(), 3);

    let kernel: Arc<dyn GovernanceKernel> =
        Arc::new(NativeDecapodAdapter::new("pincher-routing-test"));
    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1 (envelope #1 - synchronous): asks an irreducible human question -> state == "question"
        ScriptedTurn::Response {
            deltas: vec!["Need clarification on target branch".to_string()],
            tool_calls: vec![tool_call(
                "call_q1",
                "request_human_decision",
                serde_json::json!({
                    "title": "Confirm release target",
                    "rationale": "Should this patch target main or release-v2?",
                    "options": [{"id": "main", "label": "main"}]
                }),
            )],
        },
        // Turn 2 (envelope #2 - synchronous read-only): finishes cleanly -> state == "result"
        ScriptedTurn::Response {
            deltas: vec!["Inspected app.txt; value is ok.".to_string()],
            tool_calls: vec![],
        },
        // Turn 3 (background ack): stays active/returns ack immediately
        ScriptedTurn::Response {
            deltas: vec!["Background work complete.".to_string()],
            tool_calls: vec![],
        },
        // Turn 4 (legacy RunDetail caller without orchestration_envelope)
        ScriptedTurn::Response {
            deltas: vec!["Legacy path ok.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let live_provider = Arc::new(OpenAiCompatibleProvider::unconfigured().unwrap());
    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(state_dir.path()),
        "pincher-routing-test",
    );
    let bearer_secret = "pincher-routing-test-token-51";
    let state = ServerState::new(
        runtime,
        Some(live_provider),
        SecretString::new(bearer_secret),
        vec![repo.path().to_path_buf()],
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        serve_on_listener(listener, state, async move {
            let _ = shutdown_rx.await;
        })
        .await
        .unwrap();
    });

    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // 1. GET /v1/routing returns parsed [agent.routing] and canonical 4-harness lineup.
    let routing_resp = client
        .get(format!("{base}/v1/routing"))
        .bearer_auth(bearer_secret)
        .query(&[("repo", repo.path().to_string_lossy().as_ref())])
        .send()
        .await
        .unwrap();
    assert_eq!(routing_resp.status(), reqwest::StatusCode::OK);
    let routing_json: serde_json::Value = routing_resp.json().await.unwrap();
    assert_eq!(
        routing_json["schema_version"],
        ORCHESTRATION_ENVELOPE_SCHEMA_V1
    );
    assert_eq!(
        routing_json["canonical_harnesses"],
        serde_json::json!(["antigravity", "claude", "codex", "pincher"])
    );
    assert_eq!(routing_json["fallback_chain"].as_array().unwrap().len(), 3);

    // 2. POST /v1/intents with orchestration_envelope + unavailable primary -> fails over to secondary,
    //    preserves raw user_prompt untouched (zero keyword heuristics), and returns state == "question".
    let raw_spoken_prompt = "following up on 3 prompts ago, run this with antigravity on app.txt";
    let env_question = OrchestrationEnvelope {
        schema_version: ORCHESTRATION_ENVELOPE_SCHEMA_V1.to_string(),
        user_prompt: raw_spoken_prompt.to_string(),
        source: PromptSource::Voice,
        repo_id: "DecapodLabs/pincher".to_string(),
        orchestrator_policy: OrchestratorPolicy::PrimaryFirst,
        effective_route: Some(HarnessRoute::new("antigravity", "gemini-2.5-pro")),
        route_source: RouteSource::RepoConfig,
        fallback_chain: loaded.fallback_chain(),
        available_harnesses: vec![
            AvailableHarness {
                id: "antigravity".to_string(),
                label: "Antigravity".to_string(),
                models: vec!["gemini-2.5-pro".to_string()],
                available: false,
                unavailable_reason: Some("rate_limited".to_string()),
                quota_remaining_pct: Some(0),
            },
            AvailableHarness {
                id: "claude".to_string(),
                label: "Claude".to_string(),
                models: vec!["claude-sonnet-4-5".to_string()],
                available: true,
                unavailable_reason: None,
                quota_remaining_pct: Some(14),
            },
            AvailableHarness {
                id: "pincher".to_string(),
                label: "Pincher (NVIDIA NIM / Open-Source)".to_string(),
                models: vec!["nvidia/nemotron-3-ultra-550b-a55b".to_string()],
                available: true,
                unavailable_reason: None,
                quota_remaining_pct: Some(90),
            },
        ],
        recent_intents: vec![RecentIntentRef {
            prompts_ago: 3,
            id: "int_prev_3".to_string(),
            repo_id: "DecapodLabs/pincher".to_string(),
            prompt: "Previous workstream".to_string(),
            state: "result".to_string(),
            summary: Some("Finished prior check".to_string()),
            run_id: Some("run_prev_3".to_string()),
            todo_id: None,
            worktree_path: None,
            created_at: None,
        }],
        orchestration_directive: OrchestrationEnvelope::default_directive().to_string(),
        usage_posture: None,
    };

    let q_resp = client
        .post(format!("{base}/v1/intents"))
        .bearer_auth(bearer_secret)
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "synchronous": true,
            "run_project_tests": false,
            "orchestration_envelope": env_question,
        }))
        .send()
        .await
        .unwrap();
    let q_status = q_resp.status();
    let q_text = q_resp.text().await.unwrap();
    assert_eq!(
        q_status,
        reqwest::StatusCode::CREATED,
        "unexpected response: {q_text}"
    );
    let q_json: serde_json::Value = serde_json::from_str(&q_text).unwrap();
    assert_eq!(q_json["schema_version"], CONCISE_LIFECYCLE_SCHEMA_V1);
    assert!(q_json["run_id"].as_str().unwrap().starts_with("run_"));
    assert_eq!(q_json["state"], "question");
    assert!(
        q_json["question"]
            .as_str()
            .unwrap()
            .contains("Confirm release target")
    );
    assert_eq!(q_json["effective_route"]["harness"], "claude");
    assert_eq!(q_json["effective_route"]["model"], "claude-sonnet-4-5");
    assert_eq!(q_json["route_resolution"]["failed_over"], true);
    assert_eq!(q_json["usage_posture"]["pressure"], "critical");
    assert_eq!(
        q_json["usage_posture"]["steering_action"],
        "wrap_up_and_handoff"
    );
    assert_eq!(
        q_json["usage_posture"]["handoff_target"]["harness"],
        "pincher"
    );
    // Raw user_prompt preserved verbatim with zero keyword mutation:
    assert_eq!(q_json["run_detail"]["summary"]["intent"], raw_spoken_prompt);

    // 3. Synchronous read-only orchestration_envelope -> concise state == "result".
    let env_result = OrchestrationEnvelope {
        schema_version: ORCHESTRATION_ENVELOPE_SCHEMA_V1.to_string(),
        user_prompt: "Summarize app.txt".to_string(),
        source: PromptSource::Text,
        repo_id: "DecapodLabs/pincher".to_string(),
        orchestrator_policy: OrchestratorPolicy::PrimaryFirst,
        effective_route: Some(HarnessRoute::new(
            "pincher",
            "nvidia/nemotron-3-ultra-550b-a55b",
        )),
        route_source: RouteSource::LocalOverride,
        fallback_chain: loaded.fallback_chain(),
        available_harnesses: canonical_available_harnesses(),
        recent_intents: vec![],
        orchestration_directive: OrchestrationEnvelope::default_directive().to_string(),
        usage_posture: None,
    };
    let r_resp = client
        .post(format!("{base}/v1/intents"))
        .bearer_auth(bearer_secret)
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "mode": "read_only",
            "synchronous": true,
            "orchestration_envelope": env_result,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_resp.status(), reqwest::StatusCode::CREATED);
    let r_json: serde_json::Value = r_resp.json().await.unwrap();
    assert_eq!(r_json["state"], ConciseLifecycleState::Result.as_str());
    assert!(
        r_json["summary"]
            .as_str()
            .unwrap()
            .contains("Inspected app.txt")
    );
    assert!(r_json.get("question").is_none());

    // 4. Asynchronous orchestration_envelope -> concise state == "ack".
    let ack_resp = client
        .post(format!("{base}/v1/intents"))
        .bearer_auth(bearer_secret)
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "mode": "read_only",
            "synchronous": false,
            "orchestration_envelope": env_result,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ack_resp.status(), reqwest::StatusCode::CREATED);
    let ack_json: serde_json::Value = ack_resp.json().await.unwrap();
    assert_eq!(ack_json["state"], "ack");
    assert!(
        ack_json["summary"]
            .as_str()
            .unwrap()
            .contains("Accepted on")
    );

    // 5. Reject bloat harness (`opencode`) in orchestration_envelope -> 400 UNSUPPORTED_HARNESS.
    let bad_env = serde_json::json!({
        "schema_version": ORCHESTRATION_ENVELOPE_SCHEMA_V1,
        "user_prompt": "Test bloat rejection",
        "effective_route": { "harness": "opencode", "model": "foo" },
    });
    let bad_resp = client
        .post(format!("{base}/v1/intents"))
        .bearer_auth(bearer_secret)
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "orchestration_envelope": bad_env,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let bad_json: serde_json::Value = bad_resp.json().await.unwrap();
    assert_eq!(bad_json["code"], "UNSUPPORTED_HARNESS");

    // 6. All routes unavailable -> 503 ALL_ROUTES_UNAVAILABLE.
    let down_resp = client
        .post(format!("{base}/v1/intents"))
        .bearer_auth(bearer_secret)
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "prompt": "Check failover exhaustion",
            "unavailable_harnesses": {
                "antigravity": "offline",
                "claude": "rate_limited",
                "pincher": "offline"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(down_resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let down_json: serde_json::Value = down_resp.json().await.unwrap();
    assert_eq!(down_json["code"], "ALL_ROUTES_UNAVAILABLE");

    // 7. Backwards-compatible legacy POST /v1/intents without orchestration_envelope still
    //    deserializes cleanly into RunDetail!
    let legacy_resp = client
        .post(format!("{base}/v1/intents"))
        .bearer_auth(bearer_secret)
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "intent": "Legacy check",
            "mode": "read_only",
            "synchronous": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_resp.status(), reqwest::StatusCode::CREATED);
    let legacy_detail: RunDetail = legacy_resp.json().await.unwrap();
    assert!(legacy_detail.concise_lifecycle.is_some());
    assert_eq!(
        legacy_detail.concise_lifecycle.as_ref().unwrap().state,
        ConciseLifecycleState::Result
    );

    let _ = shutdown_tx.send(());
    let _ = server_task.await;
    let _ = Path::new(repo.path());
}
