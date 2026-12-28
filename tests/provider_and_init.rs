use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use pincher::host_contract::{
    EgressScope, HostFreshness, HostRunState, INIT_REPO_RECEIPT_SCHEMA_VERSION, InitRepoReceipt,
    MODEL_CATALOG_SCHEMA_VERSION, ModelCatalogSnapshot, ModelDescriptor, ProviderErrorKind,
    ReasoningMode, RepoDirectoryState, RequestMode, RunEventStore, event_types,
};
use pincher::kernel_adapter::{
    ALLOWED_SUBPROCESS_ENV_VARS, NativeDecapodAdapter, init_local_repository,
};
use pincher::provider::{
    ChatMessage, CompletionOptions, ModelProvider, ModelToolCall, OpenAiCompatibleProvider,
    ProviderCallError, ProviderConfig, ProviderUpdateRequest, ScriptedProvider, ScriptedTurn,
    SecretString, apply_reasoning_to_payload, classify_http_error,
};
use pincher::runtime::{PincherRuntime, StartIntentOptions, detect_natural_language_init_repo};
use pincher::server::{ServerState, serve_on_listener};
use pincher::tools::execute_run_command;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn init_temp_git_repo_bare_files(with_failing_proof: bool) -> TempDir {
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
        let s = Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("git config");
        assert!(s.success());
    }

    fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
    if with_failing_proof {
        fs::write(
            root.join("check.sh"),
            "#!/bin/sh\necho 'FAIL_SYNTHETIC_CHECK' >&2\nexit 1\n",
        )
        .unwrap();
    }

    let add = Command::new("git")
        .current_dir(root)
        .args(["add", "-A"])
        .status()
        .unwrap();
    assert!(add.success());
    let commit = Command::new("git")
        .current_dir(root)
        .args(["commit", "-m", "initial commit"])
        .status()
        .unwrap();
    assert!(commit.success());

    dir
}

fn native_kernel_with_worker(agent_id: &str) -> Arc<NativeDecapodAdapter> {
    Arc::new(NativeDecapodAdapter::new(agent_id).with_worker_binary(env!("CARGO_BIN_EXE_pincher")))
}

#[tokio::test]
async fn explicit_profile_wins_over_ambient_provider_keys() {
    // Child environments keep the rest of the suite independent of this selection.
    const PROBE: &str = "PINCHER_TEST_EXPECTED_PROVIDER";
    if let Ok(expected) = std::env::var(PROBE) {
        let got = ProviderConfig::from_env()
            .map(|c| c.provider_name)
            .unwrap_or_default();
        assert_eq!(got, expected);
        return;
    }
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("profile.json");
    let check = |expected: &str, profile: bool, provider: &str| {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "explicit_profile_wins_over_ambient_provider_keys",
            ])
            .env_clear()
            .env(PROBE, expected)
            .env("HOME", dir.path())
            .env("PINCHER_PROVIDER", provider)
            .env("NVIDIA_API_KEY", "synthetic-only");
        if profile {
            command.env("PINCHER_PROVIDER_CONFIG", &path);
        }
        assert!(command.status().unwrap().success());
    };
    check("ollama", false, "ollama");
    check("", true, "");
    fs::write(
        &path,
        r#"{"provider_name":"ollama","base_url":"http://localhost:11434/v1","model":"local"}"#,
    )
    .unwrap();
    check("ollama", true, "");
    check("", true, "nvidia");
}

#[tokio::test]
async fn account_changes_are_atomic_and_revoke_previous_run_binding() {
    let live = OpenAiCompatibleProvider::unconfigured().unwrap();
    let change = || ProviderUpdateRequest {
        provider_name: Some("custom".into()),
        base_url: Some("https://example.invalid/v1".into()),
        api_key: Some("synthetic-only".into()),
        ..Default::default()
    };
    let status = live.update_config(change()).unwrap();
    assert!(status.configured);
    assert!(
        live.update_config(ProviderUpdateRequest {
            egress_scope: Some(EgressScope::LocalOnly),
            model: Some("rejected".into()),
            ..Default::default()
        })
        .is_err()
    );
    assert_eq!(live.status(), status);
    let binding = live.snapshot_config().inference_binding();
    let after = live.update_config(change()).unwrap();
    assert_ne!(status.config_revision, after.config_revision);
    let result = live
        .complete_with_options(
            &[],
            &[],
            &AtomicBool::new(false),
            None,
            &CompletionOptions {
                binding: Some(binding),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(result.to_string().contains("RUN_BINDING_MISMATCH"));
    let switched = live
        .update_config(ProviderUpdateRequest {
            base_url: Some("https://other.invalid/v1".into()),
            ..Default::default()
        })
        .unwrap();
    assert!(!switched.configured);
    assert!(live.snapshot_config().api_key.is_none());
}

#[tokio::test]
async fn openai_compatible_catalog_pagination_dedup_and_error_handling() {
    async fn handle_models(
        axum::extract::Query(params): axum::extract::Query<
            std::collections::HashMap<String, String>,
        >,
    ) -> Json<serde_json::Value> {
        if params.get("after").map(String::as_str) == Some("gpt-4.1") {
            Json(serde_json::json!({
                "data": [
                    {
                        "id": "gpt-4.1",
                        "context_length": 128000
                    },
                    {
                        "id": "o3-mini",
                        "context_window": 200000,
                        "max_output_tokens": 65536
                    }
                ],
                "has_more": false
            }))
        } else {
            Json(serde_json::json!({
                "data": [
                    {
                        "id": "gpt-4.1",
                        "context_length": 128000,
                        "max_output_tokens": 16384
                    }
                ],
                "has_more": true
            }))
        }
    }

    async fn handle_models_error() -> (StatusCode, String) {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "upstream catalog outage".to_string(),
        )
    }

    let app = Router::new()
        .route("/v1/models", get(handle_models))
        .route("/err/models", get(handle_models_error));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });

    let provider = OpenAiCompatibleProvider::new(ProviderConfig {
        provider_name: "openai".to_string(),
        base_url: format!("http://{addr}/v1"),
        model: "gpt-4.1".to_string(),
        api_key: Some(SecretString::new("sk-test-1234567890abcdef")),
        key_source: "test".to_string(),
        timeout_secs: 10,
        stream: true,
        reasoning_effort: None,
        egress_scope: EgressScope::Hosted,
    })
    .unwrap();

    let snapshot = provider.discover_catalog().await;
    assert_eq!(snapshot.schema_version, MODEL_CATALOG_SCHEMA_VERSION);
    assert_eq!(snapshot.observed_freshness, HostFreshness::Fresh);
    assert!(snapshot.manual_override_allowed);
    assert!(snapshot.error.is_none());
    // Deduplicated across pages: exactly 2 unique models.
    assert_eq!(snapshot.models.len(), 2);

    let gpt41 = snapshot.models.iter().find(|m| m.id == "gpt-4.1").unwrap();
    assert_eq!(gpt41.reasoning_mode, ReasoningMode::None);
    assert!(gpt41.supported_efforts.is_empty());
    assert_eq!(gpt41.context_window, Some(128000));
    assert_eq!(gpt41.max_output_tokens, Some(16384));

    let o3 = snapshot.models.iter().find(|m| m.id == "o3-mini").unwrap();
    assert_eq!(o3.reasoning_mode, ReasoningMode::EffortLevels);
    assert_eq!(o3.supported_efforts, vec!["low", "medium", "high"]);
    assert_eq!(o3.context_window, Some(200000));

    // HTTP error during discovery MUST NEVER fabricate fake models.
    let err_provider = OpenAiCompatibleProvider::new(ProviderConfig {
        provider_name: "openai".to_string(),
        base_url: format!("http://{addr}/err"),
        model: "gpt-4.1".to_string(),
        api_key: Some(SecretString::new("sk-test-1234567890abcdef")),
        key_source: "test".to_string(),
        timeout_secs: 10,
        stream: true,
        reasoning_effort: None,
        egress_scope: EgressScope::Hosted,
    })
    .unwrap();
    let err_snap = err_provider.discover_catalog().await;
    assert!(err_snap.models.is_empty());
    assert_eq!(err_snap.observed_freshness, HostFreshness::Unavailable);
    let err = err_snap.error.expect("typed discovery error");
    assert_eq!(err.kind, ProviderErrorKind::ModelUnavailable);
    assert!(err.retryable);
    assert_eq!(err.http_status, Some(503));

    let _ = tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
async fn ollama_catalog_filters_cloud_models_probes_show_and_refuses_non_loopback() {
    async fn handle_tags() -> Json<serde_json::Value> {
        Json(serde_json::json!({
            "models": [
                { "name": "qwen3:14b" },
                { "name": "gpt-oss:20b" },
                { "name": "llama3.2:latest" },
                { "name": "deepseek-v3:cloud" },
                { "name": "qwen3-cloud" },
                { "name": "remote-tagged:latest", "remote_model": "upstream/model" },
                { "name": "remote-hosted:latest", "remote_host": "https://ollama.com" }
            ]
        }))
    }

    async fn handle_show(Json(body): Json<serde_json::Value>) -> Json<serde_json::Value> {
        let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("");
        match model {
            "qwen3:14b" => Json(serde_json::json!({
                "capabilities": ["completion", "tools", "thinking"],
                "model_info": { "qwen3.context_length": 40960 }
            })),
            "gpt-oss:20b" => Json(serde_json::json!({
                "capabilities": ["completion", "tools", "thinking"],
                "thinking": { "values": ["low", "medium", "high"] },
                "model_info": { "general.context_length": 131072 }
            })),
            _ => Json(serde_json::json!({
                "capabilities": ["completion"],
                "model_info": { "llama.context_length": 8192 }
            })),
        }
    }

    let app = Router::new()
        .route("/api/tags", get(handle_tags))
        .route("/api/show", post(handle_show));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });

    let provider = OpenAiCompatibleProvider::new(ProviderConfig {
        provider_name: "ollama".to_string(),
        base_url: format!("http://{addr}/v1"),
        model: "qwen3:14b".to_string(),
        api_key: None,
        key_source: "local:ollama".to_string(),
        timeout_secs: 10,
        stream: true,
        reasoning_effort: None,
        egress_scope: EgressScope::LocalOnly,
    })
    .unwrap();

    let snap = provider.discover_catalog().await;
    assert_eq!(snap.egress_scope, EgressScope::LocalOnly);
    assert_eq!(snap.observed_freshness, HostFreshness::Fresh);
    assert!(snap.error.is_none());

    let ids: Vec<&str> = snap.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-oss:20b", "llama3.2:latest", "qwen3:14b"]);

    let qwen = snap.models.iter().find(|m| m.id == "qwen3:14b").unwrap();
    assert_eq!(qwen.reasoning_mode, ReasoningMode::BooleanThinking);
    assert_eq!(qwen.supported_efforts, vec!["off", "on"]);
    assert_eq!(qwen.supports_tools, Some(true));
    assert_eq!(qwen.context_window, Some(40960));

    let gpt_oss = snap.models.iter().find(|m| m.id == "gpt-oss:20b").unwrap();
    assert_eq!(gpt_oss.reasoning_mode, ReasoningMode::EffortLevels);
    assert_eq!(gpt_oss.supported_efforts, vec!["low", "medium", "high"]);

    let llama = snap
        .models
        .iter()
        .find(|m| m.id == "llama3.2:latest")
        .unwrap();
    assert_eq!(llama.reasoning_mode, ReasoningMode::None);
    assert!(llama.supported_efforts.is_empty());
    assert_eq!(llama.supports_tools, Some(false));

    // Non-loopback Ollama endpoint MUST be refused cleanly.
    let remote_ollama = OpenAiCompatibleProvider::new(ProviderConfig {
        provider_name: "ollama".to_string(),
        base_url: "https://remote-ollama.example.com:11434/v1".to_string(),
        model: "qwen3:14b".to_string(),
        api_key: None,
        key_source: "local:ollama".to_string(),
        timeout_secs: 10,
        stream: true,
        reasoning_effort: None,
        egress_scope: EgressScope::LocalOnly,
    })
    .unwrap();
    let refused = remote_ollama.discover_catalog().await;
    assert!(refused.models.is_empty());
    assert_eq!(refused.observed_freshness, HostFreshness::Unavailable);
    let err = refused.error.expect("non-loopback error");
    assert_eq!(err.kind, ProviderErrorKind::CapabilityMismatch);
    assert!(!err.retryable);

    let _ = tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
async fn reasoning_controls_translate_per_provider_strip_thinking_and_reject_mismatches() {
    // 1. Unit checks for all provider wire translations.
    let now = chrono::Utc::now();

    // Ollama effort levels
    let ollama_effort_desc = ModelDescriptor {
        id: "gpt-oss:20b".to_string(),
        display_label: "gpt-oss:20b".to_string(),
        provider: "ollama".to_string(),
        egress_scope: EgressScope::LocalOnly,
        reasoning_mode: ReasoningMode::EffortLevels,
        supported_efforts: vec!["low".into(), "medium".into(), "high".into()],
        supports_tools: Some(true),
        supports_streaming: Some(true),
        context_window: None,
        max_output_tokens: None,
        availability: pincher::host_contract::ModelAvailability::Available,
        observed_at: now,
    };
    let mut ollama_body = serde_json::json!({ "model": "gpt-oss:20b" });
    apply_reasoning_to_payload(
        "ollama",
        "gpt-oss:20b",
        Some("high"),
        Some(&ollama_effort_desc),
        &mut ollama_body,
    )
    .unwrap();
    assert_eq!(ollama_body["think"], serde_json::json!("high"));

    // Ollama boolean thinking
    let ollama_bool_desc = ModelDescriptor {
        reasoning_mode: ReasoningMode::BooleanThinking,
        supported_efforts: vec!["off".into(), "on".into()],
        ..ollama_effort_desc.clone()
    };
    let mut ollama_bool_body = serde_json::json!({});
    apply_reasoning_to_payload(
        "ollama",
        "qwen3:14b",
        Some("on"),
        Some(&ollama_bool_desc),
        &mut ollama_bool_body,
    )
    .unwrap();
    assert_eq!(ollama_bool_body["think"], serde_json::json!(true));

    // NVIDIA NIM boolean thinking
    let mut nim_body = serde_json::json!({});
    apply_reasoning_to_payload("nvidia", "z-ai/glm4.7", Some("on"), None, &mut nim_body).unwrap();
    assert_eq!(
        nim_body["chat_template_kwargs"],
        serde_json::json!({ "enable_thinking": true })
    );

    let mut nim_off = serde_json::json!({});
    apply_reasoning_to_payload("nvidia", "z-ai/glm4.7", Some("off"), None, &mut nim_off).unwrap();
    assert_eq!(
        nim_off["chat_template_kwargs"],
        serde_json::json!({ "enable_thinking": false })
    );

    // OpenAI effort levels
    let mut openai_body = serde_json::json!({});
    apply_reasoning_to_payload("openai", "o3-mini", Some("medium"), None, &mut openai_body)
        .unwrap();
    assert_eq!(openai_body["reasoning_effort"], serde_json::json!("medium"));

    // Omitted when None
    let mut clean_body = serde_json::json!({});
    apply_reasoning_to_payload("openai", "gpt-4.1", None, None, &mut clean_body).unwrap();
    assert!(clean_body.get("reasoning_effort").is_none());
    assert!(clean_body.get("think").is_none());
    assert!(clean_body.get("chat_template_kwargs").is_none());

    // Explicit unsupported effort -> typed CapabilityMismatch error!
    let mut mismatch_body = serde_json::json!({});
    let err =
        apply_reasoning_to_payload("openai", "gpt-4.1", Some("high"), None, &mut mismatch_body)
            .unwrap_err();
    assert_eq!(err.detail.kind, ProviderErrorKind::CapabilityMismatch);
    assert!(!err.detail.retryable);

    // 2. Wire-level test: verify Ollama `think` payload AND `message.thinking` stripping on tool-call replay!
    let captured_requests = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
    let captured_for_handler = Arc::clone(&captured_requests);

    async fn handle_chat(
        State(captured): State<Arc<Mutex<Vec<serde_json::Value>>>>,
        Json(body): Json<serde_json::Value>,
    ) -> Json<serde_json::Value> {
        captured.lock().unwrap().push(body);
        Json(serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Done.",
                    "thinking": "internal chain of thought"
                },
                "finish_reason": "stop"
            }]
        }))
    }

    let app = Router::new()
        .route("/v1/chat/completions", post(handle_chat))
        .with_state(captured_for_handler);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await
            .unwrap();
    });

    let provider = OpenAiCompatibleProvider::new(ProviderConfig {
        provider_name: "ollama".to_string(),
        base_url: format!("http://{addr}/v1"),
        model: "qwen3:14b".to_string(),
        api_key: None,
        key_source: "local:ollama".to_string(),
        timeout_secs: 10,
        stream: false,
        reasoning_effort: Some("on".to_string()),
        egress_scope: EgressScope::LocalOnly,
    })
    .unwrap();

    // Include an assistant turn with `thinking` + tool_call to verify `thinking` is stripped on wire!
    let mut prior_assistant = ChatMessage::assistant(
        None,
        vec![ModelToolCall {
            id: "call_1".to_string(),
            name: "read_file".to_string(),
            arguments_json: "{\"path\":\"README.md\"}".to_string(),
        }],
    );
    prior_assistant.thinking = Some("SECRET_THOUGHT_MUST_BE_STRIPPED".to_string());

    let messages = vec![
        ChatMessage::user("inspect README"),
        prior_assistant,
        ChatMessage::tool_result("call_1", "read_file", "{\"ok\":true}"),
    ];
    let cancel = AtomicBool::new(false);
    let opts = CompletionOptions {
        binding: Some(provider.snapshot_config().inference_binding()),
        required_egress_scope: Some(EgressScope::LocalOnly),
        known_model: Some(ollama_bool_desc),
    };
    let res = provider
        .complete_with_options(&messages, &[], &cancel, None, &opts)
        .await
        .unwrap();
    assert_eq!(res.content, "Done.");

    {
        let reqs = captured_requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0]["think"], serde_json::json!(true));
        let wire_str = reqs[0].to_string();
        assert!(
            !wire_str.contains("SECRET_THOUGHT_MUST_BE_STRIPPED"),
            "assistant thinking leaked into re-appended wire turn: {wire_str}"
        );
        assert!(reqs[0]["messages"][1].get("thinking").is_none());
    }

    let _ = tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
async fn egress_guard_binding_mismatch_and_typed_error_taxonomy_with_secret_redaction() {
    // 1. Typed HTTP error taxonomy & secret redaction.
    let secret = "nvapi-secretCanaryToken99887766";
    let e401 = classify_http_error(401, &format!("invalid key {secret}"), &[secret]);
    assert_eq!(e401.detail.kind, ProviderErrorKind::AuthRequired);
    assert!(!e401.detail.retryable);
    assert!(!e401.detail.message.contains(secret));

    let e429_rate = classify_http_error(429, "rate limit exceeded", &[]);
    assert_eq!(e429_rate.detail.kind, ProviderErrorKind::RateLimited);
    assert!(e429_rate.detail.retryable);

    let e429_quota = classify_http_error(429, "insufficient_quota billing exhausted", &[]);
    assert_eq!(e429_quota.detail.kind, ProviderErrorKind::QuotaExhausted);
    assert!(!e429_quota.detail.retryable);

    let e503 = classify_http_error(503, "temporarily unavailable", &[]);
    assert_eq!(e503.detail.kind, ProviderErrorKind::ModelUnavailable);
    assert!(e503.detail.retryable);

    let e404 = classify_http_error(404, "model not found", &[]);
    assert_eq!(e404.detail.kind, ProviderErrorKind::ModelUnavailable);
    assert!(!e404.detail.retryable);

    assert!(!ProviderErrorKind::UncertainEffect.retryable());

    // 2. Mid-run provider switch MUST be refused when binding.config_revision mismatches!
    let live = OpenAiCompatibleProvider::new(ProviderConfig {
        provider_name: "openai".to_string(),
        base_url: "http://127.0.0.1:9/v1".to_string(),
        model: "gpt-4.1".to_string(),
        api_key: Some(SecretString::new(secret)),
        key_source: "test".to_string(),
        timeout_secs: 5,
        stream: false,
        reasoning_effort: None,
        egress_scope: EgressScope::Hosted,
    })
    .unwrap();
    let initial_binding = live.snapshot_config().inference_binding();
    live.update_config(ProviderUpdateRequest {
        provider_name: Some("nvidia".to_string()),
        ..Default::default()
    })
    .unwrap();

    let cancel = AtomicBool::new(false);
    let switch_err = live
        .complete_with_options(
            &[ChatMessage::user("hello")],
            &[],
            &cancel,
            None,
            &CompletionOptions {
                binding: Some(initial_binding),
                required_egress_scope: None,
                known_model: None,
            },
        )
        .await
        .unwrap_err();
    let call_err = switch_err
        .downcast_ref::<ProviderCallError>()
        .expect("typed ProviderCallError");
    assert_eq!(call_err.detail.kind, ProviderErrorKind::CapabilityMismatch);
    assert!(call_err.detail.message.contains("RUN_BINDING_MISMATCH"));

    // 3. Runtime-level LocalOnly egress guard blocks Hosted provider BEFORE inference!
    let repo = init_temp_git_repo_bare_files(false);
    let cache = TempDir::new().unwrap();
    let kernel = native_kernel_with_worker("pincher-egress-test");
    let provider = Arc::new(
        ScriptedProvider::new(vec![ScriptedTurn::Response {
            deltas: vec!["SHOULD_NEVER_RUN".to_string()],
            tool_calls: vec![],
        }])
        .with_egress_scope(EgressScope::Hosted),
    );
    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path()),
        "pincher-egress-test",
    );

    let mut opts = StartIntentOptions::new(repo.path(), "Summarize README.md");
    opts.required_egress_scope = Some(EgressScope::LocalOnly);
    let detail = runtime.run_intent(opts).await.unwrap();
    assert_eq!(detail.summary.state, HostRunState::Blocked);
    assert_eq!(
        detail.summary.disposition.as_deref(),
        Some("egress_violation")
    );
    assert!(
        detail
            .denied_actions
            .iter()
            .any(|d| d.code == "LOCAL_ONLY_EGRESS_VIOLATION")
    );
    assert!(detail.summary.inference_binding.is_some());
    assert!(detail.last_assistant_message.is_none());

    let events = runtime
        .read_events(repo.path(), &detail.summary.run_id, None)
        .unwrap();
    assert!(
        events.iter().all(|e| e.inference_binding.is_some()),
        "every run event must carry run-bound inference_binding"
    );
}

#[tokio::test]
async fn init_repo_endpoint_and_natural_language_init_enforce_all_safety_and_readback_rules() {
    let kernel = native_kernel_with_worker("pincher-init-test");
    let allowed_repo = init_temp_git_repo_bare_files(false);
    let outside_uninit_git = init_temp_git_repo_bare_files(false);
    let outside_non_git = TempDir::new().unwrap();
    let symlink_parent = TempDir::new().unwrap();
    let symlink_target = init_temp_git_repo_bare_files(false);
    #[cfg(unix)]
    let symlink_path = {
        let p = symlink_parent.path().join("escaped_link");
        std::os::unix::fs::symlink(symlink_target.path(), &p).unwrap();
        p
    };

    let cache = TempDir::new().unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let runtime = PincherRuntime::new(
        kernel.clone(),
        provider,
        RunEventStore::new(cache.path()),
        "pincher-init-test",
    );

    let token = "test-bearer-token-9876543210";
    // Restrict `--allowed-repo` to ONLY `allowed_repo` to verify `POST /v1/init-repo`
    // supports initializing an explicitly user-selected directory outside scan roots!
    let state = ServerState::new(
        runtime.clone(),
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

    // 1. GET /v1/models works with Bearer auth.
    let models_resp = client
        .get(format!("http://{addr}/v1/models"))
        .header("Authorization", &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(models_resp.status(), StatusCode::OK);
    let catalog: ModelCatalogSnapshot = models_resp.json().await.unwrap();
    assert_eq!(catalog.schema_version, MODEL_CATALOG_SCHEMA_VERSION);
    assert!(catalog.manual_override_allowed);

    // 2. POST /v1/init-repo on uninitialized git repo OUTSIDE allowed_repo succeeds with canonical readback!
    let init_resp = client
        .post(format!("http://{addr}/v1/init-repo"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "path": outside_uninit_git.path().to_string_lossy(),
            "create_git_if_missing": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(init_resp.status(), StatusCode::OK);
    let receipt: InitRepoReceipt = init_resp.json().await.unwrap();
    assert_eq!(receipt.schema_version, INIT_REPO_RECEIPT_SCHEMA_VERSION);
    assert_eq!(receipt.prior_state, RepoDirectoryState::UninitializedGit);
    assert_eq!(receipt.status, "initialized");
    assert!(receipt.initialized);
    assert!(receipt.local_only);
    assert!(receipt.config_verified);
    for ep in ["AGENTS.md", "CLAUDE.md", "GEMINI.md", "CODEX.md"] {
        assert!(
            receipt.entrypoints_verified.iter().any(|e| e == ep),
            "missing verified entrypoint {ep}: {:?}",
            receipt.entrypoints_verified
        );
    }
    assert!(
        !receipt.specs_verified.is_empty(),
        "expected living specs to be generated and verified"
    );
    assert!(receipt.external_agent_handoff.bundled_decapod_available);

    // 3. Re-running POST /v1/init-repo on now-managed repo returns `already_managed`.
    let again_resp = client
        .post(format!("http://{addr}/v1/init-repo"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "path": outside_uninit_git.path().to_string_lossy(),
            "create_git_if_missing": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(again_resp.status(), StatusCode::OK);
    let again_receipt: InitRepoReceipt = again_resp.json().await.unwrap();
    assert_eq!(again_receipt.prior_state, RepoDirectoryState::Managed);
    assert_eq!(again_receipt.status, "already_managed");
    assert!(again_receipt.config_verified);

    // 4. Non-git directory with create_git_if_missing=false MUST be refused cleanly without running `git init`!
    let non_git_resp = client
        .post(format!("http://{addr}/v1/init-repo"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "path": outside_non_git.path().to_string_lossy(),
            "create_git_if_missing": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(non_git_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let non_git_receipt: InitRepoReceipt = non_git_resp.json().await.unwrap();
    assert_eq!(
        non_git_receipt.prior_state,
        RepoDirectoryState::NonGitDirectory
    );
    assert_eq!(non_git_receipt.status, "refused");
    assert!(!non_git_receipt.initialized);
    assert!(
        !outside_non_git.path().join(".git").exists(),
        "Pincher must NEVER silently run `git init`"
    );

    // 5. Symlink escape, `..` traversal, and system roots MUST be refused cleanly!
    #[cfg(unix)]
    {
        let sym_receipt =
            init_local_repository(kernel.as_ref(), &symlink_path.to_string_lossy(), false).unwrap();
        assert_eq!(sym_receipt.status, "refused");
        assert!(sym_receipt.message.contains("SYMLINK_ESCAPE_DENIED"));
    }
    let trav_receipt = init_local_repository(
        kernel.as_ref(),
        &format!("{}/../etc", outside_non_git.path().display()),
        false,
    )
    .unwrap();
    assert_eq!(trav_receipt.status, "refused");
    assert!(trav_receipt.message.contains("PATH_TRAVERSAL_DENIED"));

    let sys_receipt = init_local_repository(kernel.as_ref(), "/", false).unwrap();
    assert_eq!(sys_receipt.status, "refused");
    assert!(sys_receipt.message.contains("SYSTEM_ROOT_DENIED"));

    let usr_receipt = init_local_repository(kernel.as_ref(), "/usr", false).unwrap();
    assert_eq!(usr_receipt.status, "refused");
    assert!(usr_receipt.message.contains("SYSTEM_ROOT_DENIED"));

    // 6. Natural-language detection & execution via `PincherRuntime::run_intent`.
    assert_eq!(
        detect_natural_language_init_repo("initialize Decapod in ~/src/my-project"),
        Some("~/src/my-project".to_string())
    );
    assert_eq!(
        detect_natural_language_init_repo("How do I initialize Decapod in /tmp/foo?"),
        None
    );
    assert_eq!(
        detect_natural_language_init_repo("initialize Decapod in production"),
        None
    );

    let nl_target = init_temp_git_repo_bare_files(false);
    let nl_prompt = format!("initialize Decapod in {}", nl_target.path().display());

    // ReadOnly mode MUST refuse NL init without touching the target directory!
    let mut ro_opts = StartIntentOptions::new(allowed_repo.path(), nl_prompt.clone());
    ro_opts.request_mode = RequestMode::ReadOnly;
    let ro_detail = runtime.run_intent(ro_opts).await.unwrap();
    assert_eq!(ro_detail.summary.state, HostRunState::Blocked);
    assert!(
        ro_detail
            .denied_actions
            .iter()
            .any(|d| d.code == "READ_ONLY_INQUIRY_MUTATION_DENIED")
    );
    assert!(!nl_target.path().join(".decapod").exists());

    // GovernedChange mode executes real kernel init and emits REPO_INITIALIZED receipt!
    let gov_opts = StartIntentOptions::new(allowed_repo.path(), nl_prompt);
    let gov_detail = runtime.run_intent(gov_opts).await.unwrap();
    assert_eq!(gov_detail.summary.state, HostRunState::HandedOff);
    assert_eq!(
        gov_detail.summary.disposition.as_deref(),
        Some("initialized")
    );
    assert!(nl_target.path().join(".decapod/config.toml").is_file());
    assert!(nl_target.path().join("AGENTS.md").is_file());

    let events = runtime
        .read_events(allowed_repo.path(), &gov_detail.summary.run_id, None)
        .unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.event_type == event_types::REPO_INITIALIZED)
    );

    let _ = tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
async fn subprocess_env_allowlist_sets_no_telemetry_and_blocks_provider_secrets() {
    // Verify static allowlist contains no secret variable names.
    for var in ALLOWED_SUBPROCESS_ENV_VARS {
        let upper = var.to_ascii_uppercase();
        assert!(!upper.contains("API_KEY"), "secret key in allowlist: {var}");
        assert!(!upper.contains("TOKEN"), "secret token in allowlist: {var}");
        assert!(!upper.contains("PASSWORD"), "password in allowlist: {var}");
    }

    // Verify `execute_run_command` injects DISABLE_TELEMETRY=1 & DO_NOT_TRACK=1
    // and clears non-allowlisted environment variables.
    let dir = TempDir::new().unwrap();
    let out = execute_run_command(
        dir.path(),
        "sh",
        &[
            "-c".to_string(),
            "echo DT=$DISABLE_TELEMETRY DNT=$DO_NOT_TRACK KEY=$NVIDIA_API_KEY OAI=$OPENAI_API_KEY PIN=$PINCHER_API_KEY".to_string(),
        ],
        10,
    )
    .await
    .unwrap();
    assert!(out.success);
    assert!(
        out.stdout.contains("DT=1 DNT=1"),
        "expected telemetry disabled in subprocess env, got: {}",
        out.stdout
    );
    assert!(
        out.stdout.contains("KEY= OAI= PIN="),
        "ambient provider secrets must never leak into child subprocess: {}",
        out.stdout
    );
}

fn configure_failing_proof(repo: &TempDir) {
    let cfg_path = repo.path().join(".decapod/config.toml");
    let raw_cfg = fs::read_to_string(&cfg_path).unwrap();
    let mut doc: toml::Value = raw_cfg.parse().unwrap();
    let tbl = doc.as_table_mut().unwrap();
    let proof_tbl = tbl
        .entry("proof")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .unwrap();
    let mut cmd_def = toml::map::Map::new();
    cmd_def.insert("name".to_string(), toml::Value::String("check".to_string()));
    cmd_def.insert("command".to_string(), toml::Value::String("sh".to_string()));
    cmd_def.insert(
        "args".to_string(),
        toml::Value::Array(vec![toml::Value::String("check.sh".to_string())]),
    );
    cmd_def.insert("required".to_string(), toml::Value::Boolean(true));
    proof_tbl.insert(
        "commands".to_string(),
        toml::Value::Array(vec![toml::Value::Table(cmd_def)]),
    );
    fs::write(&cfg_path, toml::to_string_pretty(&doc).unwrap()).unwrap();
}

#[tokio::test]
async fn validation_repair_loop_halts_cleanly_on_repeated_no_progress() {
    let repo = init_temp_git_repo_bare_files(true);
    let cache = TempDir::new().unwrap();
    let kernel = native_kernel_with_worker("pincher-noprogress-test");

    // Pre-initialize repo with a failing proof command in `.decapod/config.toml`.
    init_local_repository(kernel.as_ref(), &repo.path().to_string_lossy(), false).unwrap();
    configure_failing_proof(&repo);
    let add = Command::new("git")
        .current_dir(repo.path())
        .args(["add", "-A"])
        .status()
        .unwrap();
    assert!(add.success());
    let commit = Command::new("git")
        .current_dir(repo.path())
        .args(["commit", "-m", "configure decapod with failing proof"])
        .status()
        .unwrap();
    assert!(commit.success());

    // Scripted provider calls validate_and_commit 5 times in a row WITHOUT modifying anything!
    let make_validate_turn = |idx: usize| ScriptedTurn::Response {
        deltas: vec![format!("Attempting validation {idx}")],
        tool_calls: vec![ModelToolCall {
            id: format!("call_val_{idx}"),
            name: "validate_and_commit".to_string(),
            arguments_json: serde_json::json!({
                "commit_message": format!("attempt {idx}"),
                "summary": format!("validation attempt {idx}")
            })
            .to_string(),
        }],
    };

    let provider = Arc::new(ScriptedProvider::new(vec![
        make_validate_turn(1),
        make_validate_turn(2),
        make_validate_turn(3),
        make_validate_turn(4),
        make_validate_turn(5),
    ]));

    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(cache.path()),
        "pincher-noprogress-test",
    );

    let mut opts = StartIntentOptions::new(repo.path(), "Fix check.sh and validate");
    opts.max_turns = 8;
    opts.run_project_tests = true;
    opts.plan_approved = true;

    let detail = runtime.run_intent(opts).await.unwrap();
    assert_eq!(detail.summary.state, HostRunState::Blocked);
    assert_eq!(detail.summary.disposition.as_deref(), Some("no_progress"));
    // Must halt on the 2nd identical failure rather than spinning through all 5 turns!
    assert_eq!(
        detail.validations.len(),
        2,
        "expected deterministic halt on 2nd identical failing validation, got {}",
        detail.validations.len()
    );

    let events = runtime
        .read_events(repo.path(), &detail.summary.run_id, None)
        .unwrap();
    let no_prog_ev = events
        .iter()
        .find(|e| e.event_type == event_types::RUN_NO_PROGRESS)
        .expect("expected RUN_NO_PROGRESS event");
    assert_eq!(no_prog_ev.payload["disposition"], "no_progress");
    assert!(
        no_prog_ev.payload["blocker_fingerprint"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
    assert!(
        no_prog_ev.payload["worktree_head"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
}

#[test]
fn kernel_adapters_redact_session_secrets_in_debug_and_isolate_workspace_status_actor() {
    use pincher::kernel_adapter::{GovernanceKernel, ProcessDecapodAdapter};

    let pw_canary = "super_secret_session_pw_99112233";
    let tok_canary = "local_SESSION_TOKEN_CANARY_445566";

    const PROBE: &str = "PINCHER_WORKER_PROBE";
    let actor = "actor-audit-2232";
    if std::env::var_os(PROBE).is_none() {
        for ambient in [None, Some("other-host"), Some(actor)] {
            let home = TempDir::new().unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.env_clear()
                .env("HOME", home.path())
                .env("PATH", std::env::var_os("PATH").unwrap())
                .env(PROBE, "1")
                .args(["--exact", "kernel_adapters_redact_session_secrets_in_debug_and_isolate_workspace_status_actor"]);
            if let Some(host) = ambient {
                child.env("DECAPOD_AGENT_ID", host);
            }
            let result = child.output().unwrap();
            let output = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && output.contains("test result: ok. 1 passed;"),
                "host {ambient:?}: {output}"
            );
        }
        return;
    }
    let ambient = std::env::var_os("DECAPOD_AGENT_ID");
    let native = NativeDecapodAdapter::new(actor)
        .with_session_password(Some(pw_canary.to_string()))
        .with_session_token(Some(tok_canary.to_string()))
        .with_worker_binary(env!("CARGO_BIN_EXE_pincher"));
    let native_dbg = format!("{native:?}");
    assert!(
        !native_dbg.contains(pw_canary),
        "NativeDecapodAdapter Debug leaked session_password: {native_dbg}"
    );
    assert!(
        !native_dbg.contains(tok_canary),
        "NativeDecapodAdapter Debug leaked session_token: {native_dbg}"
    );
    assert!(native_dbg.contains("[REDACTED]"));
    assert_eq!(native.kernel_version(), decapod_kernel::library_version());

    let proc_adapter =
        ProcessDecapodAdapter::new(actor).with_session_password(Some(pw_canary.to_string()));
    let proc_dbg = format!("{proc_adapter:?}");
    assert!(
        !proc_dbg.contains(pw_canary),
        "ProcessDecapodAdapter Debug leaked session_password: {proc_dbg}"
    );
    assert!(proc_dbg.contains("[REDACTED]"));

    let repo = init_temp_git_repo_bare_files(true);
    init_local_repository(&native, &repo.path().to_string_lossy(), false).unwrap();
    configure_failing_proof(&repo);
    let add = Command::new("git")
        .current_dir(repo.path())
        .args(["add", "-A"])
        .status()
        .unwrap();
    assert!(add.success());
    let commit = Command::new("git")
        .current_dir(repo.path())
        .args(["commit", "-m", "init decapod"])
        .status()
        .unwrap();
    assert!(commit.success());

    let task = native
        .create_and_claim_task(repo.path(), actor, "audit 2236", "test actor")
        .unwrap();
    let wt = native
        .ensure_isolated_worktree(repo.path(), actor, &task.task_id, "audit-2236")
        .unwrap();

    let status = |adapter: &NativeDecapodAdapter| {
        adapter.execute_rpc(&wt.worktree_path, "workspace.status", serde_json::json!({}))
    };
    let same_actor = ambient.as_deref() == Some(std::ffi::OsStr::new(actor));
    // The in-process RPC requires a real local session. The canary above only
    // tests Debug redaction. Issue a session inside this disposable HOME.
    let native = if same_actor {
        let session =
            decapod_kernel::acquire_session_library(&wt.worktree_path, actor, None, None).unwrap();
        let direct =
            NativeDecapodAdapter::new(actor).with_session_password(Some(session.session_password));
        assert_eq!(
            status(&direct).unwrap().pointer("/result/can_work"),
            Some(&serde_json::json!(true))
        );
        direct.with_worker_binary(env!("CARGO_BIN_EXE_pincher"))
    } else {
        native
    };
    let check_owner = || {
        assert_eq!(
            status(&native).unwrap().pointer("/result/can_work"),
            Some(&serde_json::json!(true))
        );
        let custody = decapod_kernel::core::todo::capture_execution_custody(
            &repo.path().join(".decapod/data"),
            &task.task_id,
            actor,
        )
        .unwrap();
        assert_eq!(custody["assignee"], actor);
        assert!(
            pincher::kernel_adapter::read_canonical_validation_receipt(&wt.worktree_path)
                .unwrap()
                .is_none()
        );
        assert!(
            !native
                .reconcile_run_authority(
                    repo.path(),
                    Some(&wt.worktree_path),
                    Some(&task.task_id),
                    None,
                    None
                )
                .publication_ready
        );
        assert_eq!(std::env::var_os("DECAPOD_AGENT_ID"), ambient);
        (
            custody["lease_generation"].as_u64().unwrap(),
            custody["lease_expires_at"].clone(),
        )
    };
    let before = check_owner();
    let worker = tempfile::NamedTempFile::new().unwrap();
    let unavailable = native.clone().with_worker_binary(worker.path());
    if same_actor {
        worker.close().unwrap();
        // Matching actors continue to use the in-process status path.
        assert_eq!(
            status(&unavailable).unwrap().pointer("/result/can_work"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(check_owner(), before);
        return;
    }

    let check_refusal = || {
        let error = status(&unavailable).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to spawn actor-isolated workspace.status worker")
        );
        assert_eq!(check_owner(), before);
        let failed = unavailable
            .checkpoint_and_validate(
                repo.path(),
                &wt.worktree_path,
                actor,
                &task.task_id,
                "unavailable worker",
                "check isolated worker failure",
                true,
            )
            .unwrap();
        assert!(!failed.validation.passed && !failed.proof.verified);
        assert!(!failed.validation.publication_ready && !failed.proof.publication_ready);
        assert!(failed.validation.kernel_receipt_sha256.is_none());
        assert!(failed.proof.kernel_receipt_sha256.is_none());
        for cause in [
            "failed to spawn linked validation worker",
            "FAIL_SYNTHETIC_CHECK",
        ] {
            assert!(
                failed
                    .validation
                    .failures
                    .iter()
                    .any(|failure| failure.contains(cause)),
                "missing {cause}: {:?}",
                failed.validation.failures
            );
        }
        assert_eq!(check_owner(), before);
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            worker.as_file().metadata().unwrap().permissions().mode() & 0o111,
            0
        );
        check_refusal();
    }
    worker.close().unwrap();
    check_refusal();
}

// Keep unused imports clean if cfg(unix) toggles.
#[allow(dead_code)]
fn _assert_types_reachable(_: &Path, _: &HeaderMap) {}
