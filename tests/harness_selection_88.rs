//! End-to-end and negative-control tests for DecapodLabs/pincher#88:
//! - Separate offline reporting of installed executable, supported capabilities,
//!   account availability (`unknown` preserved when unlisted), and observed freshness
//!   in both Celestial Atelier text output and structured JSON.
//! - Zero credential reads, zero silent sign-ins, zero credential values or raw
//!   user sessions in stdout, stderr, JSON, or persisted run evidence.
//! - Reusing `.decapod/config.toml` `[agent.routing]` for explicit harness, model,
//!   and account selection with launch-time binding re-check across all 5 cases:
//!   1. Real installed CLI (controlled PATH)
//!   2. Missing CLI (restricted PATH)
//!   3. Unsupported model
//!   4. Unavailable account (and secret-shaped account rejection)
//!   5. Changed selection between discovery and launch
//! - Fail-closed refusal with zero dispatch, local-only egress isolation, and
//!   running-session immutability.

use axum::{
    Router,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use pincher::{
    CompositionTargetBinding, DispatchTargetIdentity, HARNESS_DISCOVERY_SCHEMA_V1,
    LAUNCH_BINDING_SCHEMA_V1, RequestMode, RunEventStore,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const SECRET_CANARIES: [&str; 6] = [
    "sk-canary-never-leak-88",
    "nvapi-canary-never-leak-88",
    "sk-ant-canary-never-leak-88",
    "sk-pincher-canary-never-leak-88",
    "sk-run-dispatch-canary-88",
    "eyJhbGciOiJIUzI1NiJ9.rawsessioncanary88.signature",
];

fn assert_no_secret_leak(label: &str, text: &str) {
    for canary in SECRET_CANARIES {
        assert!(
            !text.contains(canary),
            "{label} leaked secret/session canary `{canary}`: {text}"
        );
    }
}

/// Locate a host utility (`git` or `sh`) from current `PATH` or standard POSIX
/// directories and symlink it into a clean controlled bin directory so tests
/// never accidentally discover real host `claude`/`codex`/`agy` installations.
fn symlink_minimal_posix_tools(bin_dir: &Path) {
    for tool in ["git", "sh"] {
        let mut found: Option<PathBuf> = None;
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(tool);
                if candidate.is_file() {
                    found = Some(candidate);
                    break;
                }
            }
        }
        if found.is_none() {
            for fallback in ["/usr/bin", "/bin"] {
                let candidate = Path::new(fallback).join(tool);
                if candidate.is_file() {
                    found = Some(candidate);
                    break;
                }
            }
        }
        if let Some(src) = found {
            #[cfg(unix)]
            {
                let dst = bin_dir.join(tool);
                if !dst.exists() {
                    std::os::unix::fs::symlink(&src, &dst).unwrap();
                }
            }
        }
    }
}

#[cfg(unix)]
fn install_synthetic_cli(bin_dir: &Path, name: &str, script_body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = bin_dir.join(name);
    fs::write(&path, script_body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn init_temp_repo_with_routing(routing_toml: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.name", "Pincher Test"]);
    run_git(&["config", "user.email", "test@decapodlabs.local"]);
    fs::write(
        dir.path().join("README.md"),
        "# Harness Selection #88 Test\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join(".decapod")).unwrap();
    fs::write(dir.path().join(".decapod/config.toml"), routing_toml).unwrap();
    run_git(&["add", "-A"]);
    run_git(&["commit", "-m", "initial commit"]);
    dir
}

fn write_routing_config(repo: &Path, routing_toml: &str) {
    fs::create_dir_all(repo.join(".decapod")).unwrap();
    fs::write(repo.join(".decapod/config.toml"), routing_toml).unwrap();
}

async fn start_mock_openai_server() -> (
    String,
    Arc<AtomicUsize>,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    async fn handle_chat(State(counter): State<Arc<AtomicUsize>>) -> Response {
        counter.fetch_add(1, Ordering::SeqCst);
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-88\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Read-only inspection complete.\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"chatcmpl-88\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":6,\"total_tokens\":18}}\n\n",
            "data: [DONE]\n\n"
        );
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            sse.to_string(),
        )
            .into_response()
    }

    let counter = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/v1/chat/completions", post(handle_chat))
        .with_state(Arc::clone(&counter));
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
    (format!("http://{addr}/v1"), counter, tx, srv)
}

fn collect_store_evidence(store_dir: &Path) -> String {
    let mut combined = String::new();
    let mut stack = vec![store_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(raw) = fs::read_to_string(&p) {
                combined.push_str(&raw);
                combined.push('\n');
            }
        }
    }
    combined
}

#[test]
#[cfg(unix)]
fn offline_discovery_separates_four_facets_preserves_unknown_and_never_reads_credentials() {
    use std::os::unix::fs::PermissionsExt;

    let home = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    let marker = home.path().join("claude_should_never_run.marker");

    // Synthetic installed CLI that writes a marker if EVER executed during passive discovery.
    let claude_path = install_synthetic_cli(
        bin_dir.path(),
        "claude",
        &format!(
            "#!/bin/sh\necho executed > \"{}\"\nexit 0\n",
            marker.display()
        ),
    );

    // Place unreadable (000) credential files under HOME to prove passive discovery never reads them.
    let codex_auth_rel = format!(".{}/auth.json", "codex");
    let cred_paths = [
        home.path().join(".config/pincher/provider.json"),
        home.path().join(".claude/credentials.json"),
        home.path().join(&codex_auth_rel),
        home.path().join(".gemini/oauth_creds.json"),
    ];
    for p in &cred_paths {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, format!(r#"{{"api_key":"{}"}}"#, SECRET_CANARIES[0])).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o000)).unwrap();
    }

    let repo = init_temp_repo_with_routing(
        r#"
schema_version = "1.0.0"

[agent.routing]
orchestrator_policy = "explicit_only"

[agent.routing.primary]
harness = "claude"
model = "claude-sonnet-4-5"
"#,
    );

    let run_harnesses = |extra_args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_pincher"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", bin_dir.path())
            .env("OPENAI_API_KEY", SECRET_CANARIES[0])
            .env("NVIDIA_API_KEY", SECRET_CANARIES[1])
            .env("ANTHROPIC_API_KEY", SECRET_CANARIES[2])
            .env("PINCHER_API_KEY", SECRET_CANARIES[3])
            .env("SESSION_COOKIE", SECRET_CANARIES[5])
            .args(extra_args)
            .output()
            .unwrap()
    };

    // 1. Structured JSON output.
    let json_out = run_harnesses(&[
        "harnesses",
        "--json",
        "--repo",
        repo.path().to_str().unwrap(),
    ]);
    assert!(
        json_out.status.success(),
        "harnesses --json failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let stdout_json = String::from_utf8_lossy(&json_out.stdout);
    let stderr_json = String::from_utf8_lossy(&json_out.stderr);
    assert_no_secret_leak("harnesses --json stdout", &stdout_json);
    assert_no_secret_leak("harnesses --json stderr", &stderr_json);

    // Passive discovery MUST NEVER invoke the installed CLI.
    assert!(
        !marker.exists(),
        "passive offline discovery must never invoke installed CLI executables"
    );

    let report: serde_json::Value = serde_json::from_str(&stdout_json).unwrap();
    assert_eq!(report["schema_version"], HARNESS_DISCOVERY_SCHEMA_V1);
    assert_eq!(report["offline"], true);
    assert_eq!(report["credentials_read"], false);
    assert_eq!(report["sign_in_attempted"], false);
    assert_eq!(report["login_probe_performed"], false);

    let entries = report["harnesses"].as_array().unwrap();
    assert_eq!(entries.len(), 4);

    let claude = entries.iter().find(|h| h["id"] == "claude").unwrap();
    assert_eq!(claude["executable"]["installed"], true);
    assert_eq!(claude["executable"]["builtin"], false);
    assert_eq!(claude["executable"]["binary_name"], "claude");
    assert_eq!(
        claude["executable"]["resolved_path"],
        claude_path.display().to_string()
    );
    assert!(
        claude["capabilities"]["supported_models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "claude-sonnet-4-5")
    );
    assert_eq!(
        claude["capabilities"]["supports_authorized_account_listing"],
        false
    );
    assert_eq!(claude["capabilities"]["supports_local_only_egress"], false);
    assert_eq!(claude["account_availability"]["state"], "unknown");
    assert_eq!(claude["account_availability"]["listing_supported"], false);
    assert_eq!(
        claude["account_availability"]["grants_task_authority"],
        false
    );
    assert_eq!(claude["freshness"]["executable_freshness"], "fresh");
    assert_eq!(claude["freshness"]["account_freshness"], "unknown");
    assert_eq!(claude["freshness"]["usage_freshness"], "unknown");
    assert_eq!(claude["freshness"]["discovery_mode"], "offline_passive");

    for absent in ["antigravity", "codex"] {
        let entry = entries.iter().find(|h| h["id"] == absent).unwrap();
        assert_eq!(entry["executable"]["installed"], false);
        assert!(entry["executable"]["resolved_path"].is_null());
        assert_eq!(entry["account_availability"]["state"], "unknown");
    }

    let pincher_entry = entries.iter().find(|h| h["id"] == "pincher").unwrap();
    assert_eq!(pincher_entry["executable"]["installed"], true);
    assert_eq!(pincher_entry["executable"]["builtin"], true);
    assert_eq!(
        pincher_entry["capabilities"]["supports_local_only_egress"],
        true
    );
    assert_eq!(pincher_entry["account_availability"]["state"], "unknown");

    // 2. Human-readable Atelier output (plain when piped, zero ANSI escapes).
    let human_out = run_harnesses(&[
        "harnesses",
        "--human",
        "--repo",
        repo.path().to_str().unwrap(),
    ]);
    assert!(
        human_out.status.success(),
        "harnesses --human failed: {}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let human_text = String::from_utf8_lossy(&human_out.stdout);
    let human_err = String::from_utf8_lossy(&human_out.stderr);
    assert_no_secret_leak("harnesses --human stdout", &human_text);
    assert_no_secret_leak("harnesses --human stderr", &human_err);
    assert!(
        !human_text.contains('\x1b'),
        "piped human output must emit zero ANSI escape sequences: {human_text}"
    );
    for expected in [
        "pincher harnesses",
        "executable",
        "capabilities",
        "account",
        "freshness",
        "installed",
        "missing",
        "unknown",
        "launch selection binding check",
    ] {
        assert!(
            human_text.contains(expected),
            "human output missing `{expected}`:\n{human_text}"
        );
    }

    // Restore permissions so TempDir cleanup succeeds cleanly.
    for p in &cred_paths {
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o600));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(unix)]
async fn case_1_real_installed_cli_binds_exact_route_and_executes_allowed_run() {
    let home = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    symlink_minimal_posix_tools(bin_dir.path());

    let cli_exec_marker = home.path().join("claude_unexpected_exec.marker");
    let claude_path = install_synthetic_cli(
        bin_dir.path(),
        "claude",
        &format!(
            "#!/bin/sh\nif [ \"$1\" = \"auth\" ] && [ \"$2\" = \"status\" ]; then\n  exit 0\nfi\necho \"$*\" > \"{}\"\nexit 0\n",
            cli_exec_marker.display()
        ),
    );

    let repo = init_temp_repo_with_routing(
        r#"
schema_version = "1.0.0"

[agent.routing]
orchestrator_policy = "explicit_only"

[agent.routing.primary]
harness = "claude"
model = "claude-sonnet-4-5"
account = "work"
"#,
    );

    // Step 1: Discovery captures exact launch binding fingerprint without reading credentials.
    let disc = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .args([
            "harnesses",
            "--json",
            "--repo",
            repo.path().to_str().unwrap(),
            "--available-account",
            "claude=work",
        ])
        .output()
        .unwrap();
    assert!(
        disc.status.success(),
        "discovery failed: {}",
        String::from_utf8_lossy(&disc.stderr)
    );
    let disc_json: serde_json::Value = serde_json::from_slice(&disc.stdout).unwrap();
    let check = &disc_json["selection_check"];
    assert_eq!(check["schema_version"], LAUNCH_BINDING_SCHEMA_V1);
    assert_eq!(check["allowed"], true);
    assert_eq!(check["grants_task_authority"], false);
    let binding = &check["binding"];
    assert_eq!(binding["harness"], "claude");
    assert_eq!(binding["model"], "claude-sonnet-4-5");
    assert_eq!(binding["account"], "work");
    assert_eq!(
        binding["executable_path"],
        claude_path.display().to_string()
    );
    let expected_fp = binding["binding_fingerprint"].as_str().unwrap().to_string();
    assert!(expected_fp.starts_with("lb_"));

    // Step 2: Explicit `--verify-launch` re-check passes with identical binding.
    let verify = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .args([
            "harnesses",
            "--json",
            "--repo",
            repo.path().to_str().unwrap(),
            "--available-account",
            "claude=work",
            "--expected-binding",
            &expected_fp,
            "--verify-launch",
        ])
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "verify-launch failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );

    // Step 3: Real `pincher run` re-checks binding at launch and persists exact bound target.
    let (mock_url, hits, shutdown_tx, srv) = start_mock_openai_server().await;
    let run_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .env("PINCHER_API_KEY", SECRET_CANARIES[4])
        .env("PINCHER_MODEL", "claude-sonnet-4-5")
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Inspect README.md without mutating files",
            "--read-only",
            "--available-account",
            "claude=work",
            "--expected-binding",
            &expected_fp,
        ])
        .output()
        .await
        .unwrap();
    let stdout_str = String::from_utf8_lossy(&run_out.stdout);
    let stderr_str = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        run_out.status.success(),
        "allowed pincher run failed:\nstdout={stdout_str}\nstderr={stderr_str}"
    );
    assert!(
        hits.load(Ordering::SeqCst) >= 1,
        "expected allowed launch to dispatch"
    );
    assert!(!cli_exec_marker.exists());

    let detail: serde_json::Value = serde_json::from_str(&stdout_str).unwrap();
    let launch_binding = &detail["orchestration_route"]["launch_binding"];
    assert_eq!(launch_binding["harness"], "claude");
    assert_eq!(launch_binding["model"], "claude-sonnet-4-5");
    assert_eq!(launch_binding["account"], "work");
    assert_eq!(
        launch_binding["executable_path"],
        claude_path.display().to_string()
    );
    assert_eq!(launch_binding["binding_fingerprint"], expected_fp);
    assert_eq!(launch_binding["grants_task_authority"], false);
    assert_eq!(detail["summary"]["active_target"]["harness"], "claude");
    assert_eq!(
        detail["summary"]["active_target"]["model"],
        "claude-sonnet-4-5"
    );
    assert_eq!(detail["summary"]["active_target"]["account"], "work");
    assert!(
        detail["summary"]["active_target"]["compact_label"]
            .as_str()
            .unwrap()
            .contains("claude/claude-sonnet-4-5@work")
    );

    assert_no_secret_leak("allowed run stdout", &stdout_str);
    assert_no_secret_leak("allowed run stderr", &stderr_str);
    let persisted = collect_store_evidence(store_dir.path());
    assert_no_secret_leak("persisted run evidence", &persisted);

    let _ = shutdown_tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn case_2_missing_cli_fails_closed_with_zero_dispatch() {
    let home = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let restricted_bin = TempDir::new().unwrap();
    symlink_minimal_posix_tools(restricted_bin.path());

    let repo = init_temp_repo_with_routing(
        r#"
schema_version = "1.0.0"

[agent.routing]
orchestrator_policy = "explicit_only"

[agent.routing.primary]
harness = "claude"
model = "claude-sonnet-4-5"
"#,
    );

    let (mock_url, hits, shutdown_tx, srv) = start_mock_openai_server().await;

    // 1. `--verify-launch` fails closed with HARNESS_CLI_MISSING.
    let verify = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", restricted_bin.path())
        .args([
            "harnesses",
            "--json",
            "--repo",
            repo.path().to_str().unwrap(),
            "--verify-launch",
        ])
        .output()
        .unwrap();
    assert!(!verify.status.success());
    let verify_json: serde_json::Value = serde_json::from_slice(&verify.stdout).unwrap();
    assert_eq!(verify_json["selection_check"]["allowed"], false);
    assert_eq!(
        verify_json["selection_check"]["denial"]["code"],
        "HARNESS_CLI_MISSING"
    );

    // 2. `pincher run` fails closed BEFORE any dispatch or run creation.
    let run_out = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", restricted_bin.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .env("PINCHER_API_KEY", SECRET_CANARIES[4])
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Should refuse missing CLI",
            "--read-only",
        ])
        .output()
        .unwrap();
    assert!(!run_out.status.success());
    let stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        stderr.contains("HARNESS_CLI_MISSING") && stderr.contains("claude"),
        "expected actionable HARNESS_CLI_MISSING diagnostic, got: {stderr}"
    );
    assert_no_secret_leak("missing cli stderr", &stderr);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "denied missing-CLI launch must perform zero provider dispatch"
    );
    let store = RunEventStore::new(store_dir.path());
    assert!(
        store.list_run_ids(repo.path()).unwrap().is_empty(),
        "denied missing-CLI launch must create zero persisted runs"
    );

    let _ = shutdown_tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn case_3_unsupported_model_fails_closed_with_zero_dispatch() {
    let home = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    symlink_minimal_posix_tools(bin_dir.path());
    let cli_marker = home.path().join("claude_unsupported_model.marker");
    install_synthetic_cli(
        bin_dir.path(),
        "claude",
        &format!(
            "#!/bin/sh\necho ran > \"{}\"\nexit 0\n",
            cli_marker.display()
        ),
    );

    let repo = init_temp_repo_with_routing("schema_version = \"1.0.0\"\n");
    let (mock_url, hits, shutdown_tx, srv) = start_mock_openai_server().await;

    for (harness, bad_model) in [
        ("claude", "gpt-5-codex"),
        ("pincher", "nonexistent/unsupported-model-88"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_pincher"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", bin_dir.path())
            .env("PINCHER_STORE_DIR", store_dir.path())
            .env("PINCHER_PROVIDER_URL", &mock_url)
            .env("PINCHER_API_KEY", SECRET_CANARIES[4])
            .args([
                "run",
                "--repo",
                repo.path().to_str().unwrap(),
                "--intent",
                "Should refuse unsupported model",
                "--read-only",
                "--harness",
                harness,
                "--model",
                bad_model,
            ])
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "expected unsupported model {harness}/{bad_model} to fail closed"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("UNSUPPORTED_MODEL") && stderr.contains(bad_model),
            "expected actionable UNSUPPORTED_MODEL diagnostic, got: {stderr}"
        );
        assert_no_secret_leak("unsupported model stderr", &stderr);
    }

    assert!(!cli_marker.exists(), "denied launch must never invoke CLI");
    assert_eq!(hits.load(Ordering::SeqCst), 0, "zero provider dispatch");
    let store = RunEventStore::new(store_dir.path());
    assert!(store.list_run_ids(repo.path()).unwrap().is_empty());

    let _ = shutdown_tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn case_4_unavailable_account_and_secret_labels_fail_closed_never_switch_zero_dispatch() {
    let home = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    symlink_minimal_posix_tools(bin_dir.path());

    // Synthetic installed `claude` whose login check exits 1 (installed but unconfigured/signed out).
    install_synthetic_cli(
        bin_dir.path(),
        "claude",
        "#!/bin/sh\nif [ \"$1\" = \"auth\" ] && [ \"$2\" = \"status\" ]; then\n  exit 1\nfi\nexit 0\n",
    );

    let repo = init_temp_repo_with_routing(
        r#"
schema_version = "1.0.0"

[agent.routing]
orchestrator_policy = "explicit_only"

[agent.routing.primary]
harness = "claude"
model = "claude-sonnet-4-5"
account = "work"
"#,
    );

    let (mock_url, hits, shutdown_tx, srv) = start_mock_openai_server().await;

    // 4a. Harness offers no authorized account listing (`unknown`) -> explicit account `work` fails closed.
    let no_listing = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .env("PINCHER_API_KEY", SECRET_CANARIES[4])
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Refuse unlisted account",
            "--read-only",
        ])
        .output()
        .unwrap();
    assert!(!no_listing.status.success());
    let stderr_a = String::from_utf8_lossy(&no_listing.stderr);
    assert!(
        stderr_a.contains("ACCOUNT_UNAVAILABLE") && stderr_a.contains("unknown"),
        "expected ACCOUNT_UNAVAILABLE for unlisted unknown harness, got: {stderr_a}"
    );

    // 4b. Only `personal` is available -> explicit `work` fails closed and NEVER silently switches to `personal`.
    let wrong_account = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .env("PINCHER_API_KEY", SECRET_CANARIES[4])
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Refuse wrong account without silent switch",
            "--read-only",
            "--available-account",
            "claude=personal",
        ])
        .output()
        .unwrap();
    assert!(!wrong_account.status.success());
    let stderr_b = String::from_utf8_lossy(&wrong_account.stderr);
    assert!(
        stderr_b.contains("ACCOUNT_UNAVAILABLE")
            && stderr_b.contains("refusing to silently switch"),
        "expected ACCOUNT_UNAVAILABLE without silent switch, got: {stderr_b}"
    );

    // 4c. Installed CLI signed out under `--check-login` -> discovery shows `unconfigured`, launch fails closed.
    let login_disc = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .args(["harnesses", "--json", "--check-login"])
        .output()
        .unwrap();
    assert!(login_disc.status.success());
    let disc_json: serde_json::Value = serde_json::from_slice(&login_disc.stdout).unwrap();
    let claude = disc_json["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["id"] == "claude")
        .unwrap();
    assert_eq!(claude["executable"]["installed"], true);
    assert_eq!(claude["account_availability"]["state"], "unconfigured");
    assert_eq!(claude["freshness"]["account_freshness"], "fresh");

    let signed_out_run = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .env("PINCHER_API_KEY", SECRET_CANARIES[4])
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Refuse signed-out CLI",
            "--read-only",
            "--harness",
            "claude",
            "--model",
            "claude-sonnet-4-5",
            "--check-login",
        ])
        .output()
        .unwrap();
    assert!(!signed_out_run.status.success());
    let stderr_c = String::from_utf8_lossy(&signed_out_run.stderr);
    assert!(
        stderr_c.contains("ACCOUNT_UNAVAILABLE"),
        "expected ACCOUNT_UNAVAILABLE on signed-out login check, got: {stderr_c}"
    );

    // 4d. Credential value or raw JWT passed as account label is rejected and NEVER echoed.
    for secret_label in [SECRET_CANARIES[0], SECRET_CANARIES[5]] {
        let out = Command::new(env!("CARGO_BIN_EXE_pincher"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", bin_dir.path())
            .env("PINCHER_STORE_DIR", store_dir.path())
            .env("PINCHER_PROVIDER_URL", &mock_url)
            .args([
                "run",
                "--repo",
                repo.path().to_str().unwrap(),
                "--intent",
                "Reject secret account label",
                "--read-only",
                "--harness",
                "claude",
                "--model",
                "claude-sonnet-4-5",
                "--account",
                secret_label,
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let stdout_s = String::from_utf8_lossy(&out.stdout);
        let stderr_s = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr_s.contains("INVALID_ACCOUNT_LABEL"),
            "expected INVALID_ACCOUNT_LABEL, got: {stderr_s}"
        );
        assert_no_secret_leak("secret account stdout", &stdout_s);
        assert_no_secret_leak("secret account stderr", &stderr_s);
    }

    assert_eq!(hits.load(Ordering::SeqCst), 0, "zero provider dispatch");
    let store = RunEventStore::new(store_dir.path());
    assert!(store.list_run_ids(repo.path()).unwrap().is_empty());

    let _ = shutdown_tx.send(());
    srv.await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn case_5_changed_selection_between_discovery_and_launch_fails_closed_zero_dispatch() {
    let home = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    symlink_minimal_posix_tools(bin_dir.path());
    let claude_path = install_synthetic_cli(bin_dir.path(), "claude", "#!/bin/sh\nexit 0\n");

    let repo = init_temp_repo_with_routing(
        r#"
schema_version = "1.0.0"

[agent.routing]
orchestrator_policy = "explicit_only"

[agent.routing.primary]
harness = "claude"
model = "claude-sonnet-4-5"
account = "work"
"#,
    );

    // Step A: Discover and capture binding fingerprint for `claude/claude-sonnet-4-5@work`.
    let disc = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .args([
            "harnesses",
            "--json",
            "--repo",
            repo.path().to_str().unwrap(),
            "--available-account",
            "claude=work",
            "--available-account",
            "claude=personal",
        ])
        .output()
        .unwrap();
    assert!(disc.status.success());
    let disc_json: serde_json::Value = serde_json::from_slice(&disc.stdout).unwrap();
    let fp_work = disc_json["selection_check"]["binding"]["binding_fingerprint"]
        .as_str()
        .unwrap()
        .to_string();

    let (mock_url, hits, shutdown_tx, srv) = start_mock_openai_server().await;

    // Step B: Route account changes in `.decapod/config.toml` (`work` -> `personal`) before launch.
    write_routing_config(
        repo.path(),
        r#"
schema_version = "1.0.0"

[agent.routing]
orchestrator_policy = "explicit_only"

[agent.routing.primary]
harness = "claude"
model = "claude-sonnet-4-5"
account = "personal"
"#,
    );
    let acct_drift = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .env("PINCHER_API_KEY", SECRET_CANARIES[4])
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Launch after account changed in config",
            "--read-only",
            "--available-account",
            "claude=work",
            "--available-account",
            "claude=personal",
            "--expected-binding",
            &fp_work,
        ])
        .output()
        .unwrap();
    assert!(!acct_drift.status.success());
    let stderr_acct = String::from_utf8_lossy(&acct_drift.stderr);
    assert!(
        stderr_acct.contains("SELECTION_CHANGED_BEFORE_LAUNCH"),
        "expected SELECTION_CHANGED_BEFORE_LAUNCH on account drift, got: {stderr_acct}"
    );

    // Step C: Model changes before launch (`claude-sonnet-4-5` -> `claude-opus-4-1`).
    let model_drift = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .env("PINCHER_API_KEY", SECRET_CANARIES[4])
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Launch after model changed",
            "--read-only",
            "--harness",
            "claude",
            "--model",
            "claude-opus-4-1",
            "--account",
            "work",
            "--available-account",
            "claude=work",
            "--expected-binding",
            &fp_work,
        ])
        .output()
        .unwrap();
    assert!(!model_drift.status.success());
    let stderr_model = String::from_utf8_lossy(&model_drift.stderr);
    assert!(
        stderr_model.contains("SELECTION_CHANGED_BEFORE_LAUNCH"),
        "expected SELECTION_CHANGED_BEFORE_LAUNCH on model drift, got: {stderr_model}"
    );

    // Step D: CLI disappears from PATH between discovery and launch -> re-check catches it live.
    fs::remove_file(&claude_path).unwrap();
    let cli_gone = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .env("PINCHER_API_KEY", SECRET_CANARIES[4])
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Launch after CLI disappeared",
            "--read-only",
            "--harness",
            "claude",
            "--model",
            "claude-sonnet-4-5",
            "--account",
            "work",
            "--available-account",
            "claude=work",
            "--expected-binding",
            &fp_work,
        ])
        .output()
        .unwrap();
    assert!(!cli_gone.status.success());
    let stderr_gone = String::from_utf8_lossy(&cli_gone.stderr);
    assert!(
        stderr_gone.contains("HARNESS_CLI_MISSING"),
        "expected HARNESS_CLI_MISSING after CLI removal, got: {stderr_gone}"
    );

    assert_eq!(hits.load(Ordering::SeqCst), 0, "zero provider dispatch");
    let store = RunEventStore::new(store_dir.path());
    assert!(store.list_run_ids(repo.path()).unwrap().is_empty());

    let _ = shutdown_tx.send(());
    srv.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(unix)]
async fn local_only_never_moves_to_remote_and_running_session_never_mutates() {
    let home = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let bin_dir = TempDir::new().unwrap();
    symlink_minimal_posix_tools(bin_dir.path());
    install_synthetic_cli(bin_dir.path(), "claude", "#!/bin/sh\nexit 0\n");

    let repo = init_temp_repo_with_routing("schema_version = \"1.0.0\"\n");
    let (mock_url, hits, shutdown_tx, srv) = start_mock_openai_server().await;

    // 1. `--local-only` MUST refuse routing local input to a remote harness (`claude`).
    let remote_refusal = Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Keep private local input strictly local",
            "--read-only",
            "--harness",
            "claude",
            "--model",
            "claude-sonnet-4-5",
            "--local-only",
        ])
        .output()
        .unwrap();
    assert!(!remote_refusal.status.success());
    let stderr_local = String::from_utf8_lossy(&remote_refusal.stderr);
    assert!(
        stderr_local.contains("LOCAL_ONLY_EGRESS_VIOLATION"),
        "expected LOCAL_ONLY_EGRESS_VIOLATION, got: {stderr_local}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // 2. CompositionTargetBinding NEVER silently switches account, even when `allow_fallback_route` is true.
    let target_work = DispatchTargetIdentity::selected(
        repo.path(),
        None,
        None,
        None,
        Some("agent-1".to_string()),
        Some("claude".to_string()),
        Some("claude-sonnet-4-5".to_string()),
        None,
        None,
        RequestMode::ReadOnly,
        Vec::new(),
    )
    .with_account(Some("work".to_string()));
    let target_personal = DispatchTargetIdentity::selected(
        repo.path(),
        None,
        None,
        None,
        Some("agent-1".to_string()),
        Some("claude".to_string()),
        Some("claude-sonnet-4-5".to_string()),
        None,
        None,
        RequestMode::ReadOnly,
        Vec::new(),
    )
    .with_account(Some("personal".to_string()));
    let binding =
        CompositionTargetBinding::from_target(&target_work, Some("draft_88".into()), true);
    let mismatch = binding
        .verify_against(&target_personal, true)
        .expect_err("account change must fail closed even on fallback route");
    assert_eq!(mismatch.code, "TARGET_BINDING_MISMATCH");
    assert!(mismatch.mismatched_fields.contains(&"account".to_string()));
    assert!(mismatch.draft_preserved);

    // 3. Create a bound run on `pincher/nvidia/nemotron-3-ultra-550b-a55b@work`, then attempt
    //    `pincher resume --account personal` -> MUST fail closed with RUNNING_SESSION_SELECTION_IMMUTABLE.
    let initial_run = tokio::process::Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .env("PINCHER_API_KEY", SECRET_CANARIES[4])
        .args([
            "run",
            "--repo",
            repo.path().to_str().unwrap(),
            "--intent",
            "Create bound session on work account",
            "--read-only",
            "--harness",
            "pincher",
            "--model",
            "nvidia/nemotron-3-ultra-550b-a55b",
            "--account",
            "work",
            "--available-account",
            "pincher=work",
            "--local-only",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        initial_run.status.success(),
        "initial local_only pincher run failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&initial_run.stdout),
        String::from_utf8_lossy(&initial_run.stderr)
    );
    let initial_detail: serde_json::Value = serde_json::from_slice(&initial_run.stdout).unwrap();
    let run_id = initial_detail["summary"]["run_id"].as_str().unwrap();
    let hits_before_resume = hits.load(Ordering::SeqCst);

    let mutate_resume = tokio::process::Command::new(env!("CARGO_BIN_EXE_pincher"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", bin_dir.path())
        .env("PINCHER_STORE_DIR", store_dir.path())
        .env("PINCHER_PROVIDER_URL", &mock_url)
        .args([
            "resume",
            "--repo",
            repo.path().to_str().unwrap(),
            "--run-id",
            run_id,
            "--account",
            "personal",
        ])
        .output()
        .await
        .unwrap();
    assert!(!mutate_resume.status.success());
    let stderr_resume = String::from_utf8_lossy(&mutate_resume.stderr);
    assert!(
        stderr_resume.contains("RUNNING_SESSION_SELECTION_IMMUTABLE"),
        "expected RUNNING_SESSION_SELECTION_IMMUTABLE, got: {stderr_resume}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        hits_before_resume,
        "denied session mutation must not dispatch any provider call"
    );

    let _ = shutdown_tx.send(());
    srv.await.unwrap();
}
