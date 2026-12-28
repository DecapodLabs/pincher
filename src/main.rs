mod cli_fmt;

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use cli_fmt::{ServeSummary, StyleMode};
use pincher::{
    GovernanceTransport, HOST_CONTRACT_SCHEMA_VERSION, NativeDecapodControlPlane,
    OpenAiCompatibleProvider, PincherRuntime, ProcessDecapodControlPlane, ProviderUpdateRequest,
    RequestMode, RunEventStore, SecretString, StartIntentOptions, build_governance_kernel,
    server::{ServerState, serve_on_listener},
};
use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing_subscriber::{EnvFilter, fmt};

const CLI_LONG_ABOUT: &str = "\
◆ pincher — Governed Rust agent runtime powered by Decapod

Pincher executes human intent through an audited, multi-turn agent loop
while embedding Decapod beneath the runtime for prompt admission, worktree
isolation, mediated writes, validation, and proof custody.

Decapod and Memoria operate under the hood for the coding agent; humans
interface directly with Pincher or through Amnion and Darkmatter.";

const CLI_AFTER_HELP: &str = "\
Examples:
  Inspect runtime and embedded Decapod kernel provenance
    pincher version
    pincher probe --repo .

  Execute a governed run or inspect repository run history
    pincher run --repo . --intent \"Add unit tests for parser edge cases\"
    pincher runs --repo .

  Start the authenticated loopback host server for Amnion or Darkmatter
    printf '%s' \"$PINCHER_TOKEN\" | pincher serve --listen 127.0.0.1:7433 --auth-token-stdin";

const PROBE_AFTER_HELP: &str = "\
Examples:
  pincher probe --repo .
  pincher probe --repo . --transport process";

const RUN_AFTER_HELP: &str = "\
Examples:
  pincher run --repo . --intent \"Fix empty config table parsing\"
  pincher run --repo . --intent \"Explain the auth middleware\" --read-only
  pincher run --repo . --intent \"Complete task\" --todo-id feat_01example --events-jsonl";

const RUNS_AFTER_HELP: &str = "\
Examples:
  pincher runs --repo .
  pincher runs --repo . --json";

const SERVE_AFTER_HELP: &str = "\
Examples:
  printf '%s' \"$PINCHER_TOKEN\" | pincher serve --listen 127.0.0.1:7433 --auth-token-stdin
  printf '%s' \"$PINCHER_TOKEN\" | pincher serve --auth-token-stdin --allowed-repo /path/to/repo";

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TransportArg {
    Native,
    Process,
}

impl From<TransportArg> for GovernanceTransport {
    fn from(value: TransportArg) -> Self {
        match value {
            TransportArg::Native => GovernanceTransport::NativeLibrary,
            TransportArg::Process => GovernanceTransport::ProcessCliRpc,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "pincher",
    version,
    about = "Governed Rust agent runtime powered by Decapod",
    long_about = CLI_LONG_ABOUT,
    after_help = CLI_AFTER_HELP,
    styles = cli_fmt::clap_styles(),
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Discover local harnesses without running agents or reading their credentials.
    Harnesses {
        /// Ask installed CLIs about the active login. Only the exit status is used.
        #[arg(long)]
        check_login: bool,
        /// Read one bounded provider report from `agy usage --json` on stdin.
        #[arg(long)]
        agy_usage_stdin: bool,
    },
    /// Show Pincher version, embedded Decapod kernel version, and host protocol.
    Version {
        /// Emit machine-readable JSON metadata instead of a human summary.
        #[arg(long)]
        json: bool,
    },
    /// Inspect repository discovery, kernel compatibility, and transport provenance.
    #[command(after_help = PROBE_AFTER_HELP)]
    Probe {
        /// Path to the target Git repository.
        #[arg(long)]
        repo: PathBuf,
        /// Decapod control-plane transport (embedded native kernel or external process RPC).
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
        /// Override the agent identifier recorded in custody receipts.
        #[arg(long)]
        agent_id: Option<String>,
        /// Optional expected Decapod kernel semver range for native compatibility negotiation.
        #[arg(long)]
        expected_kernel_range: Option<String>,
    },
    /// Execute a governed multi-turn run for an intent against a repository.
    #[command(after_help = RUN_AFTER_HELP)]
    Run {
        /// Path to the target Git repository.
        #[arg(long)]
        repo: PathBuf,
        /// Natural-language engineering intent to execute.
        #[arg(long, alias = "prompt")]
        intent: String,
        /// Override the configured model identifier for this run.
        #[arg(long)]
        model: Option<String>,
        /// Decapod control-plane transport.
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
        /// Override the agent identifier for task custody.
        #[arg(long)]
        agent_id: Option<String>,
        /// Stream recorded `pincher.host.v1` events as newline-delimited JSON.
        #[arg(long)]
        events_jsonl: bool,
        /// Run in strict read-only inquiry mode (refuses all mutating tool calls at admission).
        #[arg(long)]
        read_only: bool,
        /// Optional existing Decapod todo ID to verify and bind instead of creating a duplicate task.
        #[arg(long)]
        todo_id: Option<String>,
        /// Emit structured JSON output (default for `pincher run`; accepted for CLI parity).
        #[arg(long)]
        json: bool,
    },
    /// Resume an interrupted or persisted governed run from fresh Decapod custody.
    Resume {
        /// Path to the target Git repository.
        #[arg(long)]
        repo: PathBuf,
        /// Run identifier to resume.
        #[arg(long)]
        run_id: String,
        /// Optional follow-up guidance for the resumed turn.
        #[arg(long)]
        message: Option<String>,
        /// Decapod control-plane transport.
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
    },
    /// Record a human decision receipt (`approve`, `deny`, or `respond`) and resume.
    Decide {
        /// Path to the target Git repository.
        #[arg(long)]
        repo: PathBuf,
        /// Run identifier awaiting a decision.
        #[arg(long)]
        run_id: String,
        /// Pending decision identifier.
        #[arg(long)]
        decision_id: String,
        /// Decision action (`approve`, `deny`, or `respond`).
        #[arg(long)]
        action: String,
        /// Optional human rationale recorded on the decision receipt.
        #[arg(long)]
        comment: Option<String>,
        /// Actor identity recorded on the decision receipt.
        #[arg(long, default_value = "human")]
        actor: String,
        /// Decapod control-plane transport.
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
    },
    /// Cooperatively cancel an active run while preserving Decapod custody.
    Cancel {
        /// Path to the target Git repository.
        #[arg(long)]
        repo: PathBuf,
        /// Run identifier to cancel.
        #[arg(long)]
        run_id: String,
        /// Decapod control-plane transport.
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
    },
    /// List governed runs for a repository, reconciled against Decapod.
    #[command(after_help = RUNS_AFTER_HELP)]
    Runs {
        /// Path to the target Git repository.
        #[arg(long)]
        repo: PathBuf,
        /// Emit machine-readable JSON array of `RunSummary` records.
        #[arg(long)]
        json: bool,
        /// Decapod control-plane transport.
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
    },
    /// Replay recorded `pincher.host.v1` events for a run as JSONL.
    Events {
        /// Path to the target Git repository.
        #[arg(long)]
        repo: PathBuf,
        /// Run identifier whose event log should be replayed.
        #[arg(long)]
        run_id: String,
        /// Emit only events with sequence numbers strictly greater than this value.
        #[arg(long)]
        after_seq: Option<u64>,
    },
    /// Start the authenticated loopback HTTP + SSE runtime server.
    #[command(after_help = SERVE_AFTER_HELP)]
    Serve {
        /// Loopback socket address to bind.
        #[arg(long, default_value = "127.0.0.1:7433")]
        listen: SocketAddr,
        /// Read the bearer authentication token from stdin (never passed via argv).
        #[arg(long)]
        auth_token_stdin: bool,
        /// Optional repeatable repository allowlist enforced on every request.
        #[arg(long = "allowed-repo")]
        allowed_repos: Vec<PathBuf>,
        /// Decapod control-plane transport.
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
        /// Default agent identifier for runs without an explicit caller identity.
        #[arg(long)]
        agent_id: Option<String>,
    },
}

fn default_agent_id() -> String {
    std::env::var("DECAPOD_AGENT_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "pincher-runtime".to_string())
}

fn build_runtime(
    transport: GovernanceTransport,
    model_override: Option<String>,
    agent_id: Option<String>,
) -> Result<(PincherRuntime, Arc<OpenAiCompatibleProvider>)> {
    let agent = agent_id.unwrap_or_else(default_agent_id);
    let kernel = build_governance_kernel(transport, &agent);
    let provider = Arc::new(OpenAiCompatibleProvider::from_env_or_unconfigured()?);
    if let Some(model) = model_override {
        provider.update_config(ProviderUpdateRequest {
            provider_name: None,
            base_url: None,
            model: Some(model),
            api_key: None,
            reasoning_effort: None,
            egress_scope: None,
            persist: false,
        })?;
    }
    let store = RunEventStore::from_env();
    let runtime = PincherRuntime::new(kernel, provider.clone(), store, agent);
    Ok((runtime, provider))
}

fn main() -> ExitCode {
    // Support Decapod's supervised in-process kernel worker/init dispatch (#2214, #16):
    // when invoked with `DECAPOD_VALIDATE_WORKER=1`, `DECAPOD_KERNEL_SUBCOMMAND=1`,
    // or `__project-check-worker`, delegate directly to the linked `decapod_kernel::run()`.
    let is_kernel_dispatch = std::env::var("DECAPOD_VALIDATE_WORKER").as_deref() == Ok("1")
        || std::env::var("DECAPOD_KERNEL_SUBCOMMAND").as_deref() == Ok("1")
        || std::env::args()
            .nth(1)
            .is_some_and(|a| a == "__project-check-worker" || a == "__validate-worker");
    if is_kernel_dispatch {
        return match decapod_kernel::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }

    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build Tokio runtime")
        .and_then(|rt| rt.block_on(async_main()));

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!(
                "{}",
                cli_fmt::render_error(&err, StyleMode::detect_stderr())
            );
            ExitCode::FAILURE
        }
    }
}

// Drop all free text and unrelated fields. Different quota windows are
// independent, so no percentage is inferred for an entire harness.
fn agy_quota_buckets(input: impl Read) -> Result<Vec<serde_json::Value>> {
    const LIMIT: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    input.take(LIMIT + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= LIMIT as usize, "usage report exceeds 64 KiB");
    let report: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("invalid usage report"))?;
    anyhow::ensure!(
        report["status"] == "SUCCESS" && report["command"]["name"] == "usage",
        "expected successful agy usage report"
    );
    let groups = report["command"]["data"]["groups"]
        .as_array()
        .context("missing usage groups")?;
    let mut buckets = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for group in groups {
        for bucket in group["buckets"]
            .as_array()
            .context("missing quota buckets")?
        {
            let id = bucket["id"].as_str().context("missing bucket ID")?;
            anyhow::ensure!(
                (1..=64).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
                    && seen.insert(id),
                "invalid or duplicate bucket ID"
            );
            let remaining = &bucket["remaining_fraction"];
            anyhow::ensure!(
                remaining.is_null() || remaining.as_f64().is_some_and(|v| (0.0..=1.0).contains(&v)),
                "invalid quota fraction"
            );
            let reset = &bucket["reset_time"];
            anyhow::ensure!(
                reset.is_null()
                    || reset
                        .as_str()
                        .is_some_and(|v| chrono::DateTime::parse_from_rfc3339(v).is_ok()),
                "invalid quota reset"
            );
            buckets.push(serde_json::json!({
                "harness": "antigravity", "id": id, "remaining_fraction": remaining, "reset_time": reset,
            }));
        }
    }
    anyhow::ensure!(!buckets.is_empty(), "empty usage report");
    Ok(buckets)
}

async fn login_status(harness: pincher::CanonicalHarness) -> Option<bool> {
    use pincher::CanonicalHarness::*;
    use std::process::Stdio;
    let args = match harness {
        Antigravity => &["login", "--status"][..],
        Claude => &["auth", "status", "--json"][..],
        Codex => &["login", "status"][..],
        Pincher => return None,
    };
    let mut command = tokio::process::Command::new(harness.executable()?);
    command
        .args(args)
        .current_dir(std::env::temp_dir())
        .env_clear()
        .envs(
            pincher::ALLOWED_SUBPROCESS_ENV_VARS
                .iter()
                .filter_map(|key| std::env::var_os(key).map(|value| (*key, value))),
        )
        .env("DISABLE_TELEMETRY", "1")
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(std::time::Duration::from_secs(8), command.status())
        .await
        .ok()?
        .ok()?;
    match status.code() {
        Some(0) => Some(true),
        Some(1) if harness != Codex => Some(false),
        _ => None,
    }
}

async fn async_main() -> Result<()> {
    fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Harnesses {
            check_login,
            agy_usage_stdin,
        } => {
            let buckets = agy_usage_stdin
                .then(|| agy_quota_buckets(std::io::stdin()))
                .transpose()?;
            let mut signed_in = std::collections::BTreeMap::new();
            if check_login {
                for harness in pincher::CanonicalHarness::all() {
                    signed_in.insert(harness.as_str(), login_status(harness).await);
                }
            }
            println!(
                "{}",
                serde_json::json!({
                    "available_harnesses": pincher::canonical_available_harnesses(),
                    "signed_in": signed_in,
                    "quota_buckets": buckets,
                })
            );
            Ok(())
        }
        Commands::Version { json } => {
            let transports = [
                GovernanceTransport::NativeLibrary.as_str(),
                GovernanceTransport::ProcessCliRpc.as_str(),
            ];
            if json {
                let payload = serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "decapod_kernel_version": decapod_kernel::library_version(),
                    "protocol": HOST_CONTRACT_SCHEMA_VERSION,
                    "supported_transports": transports,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "{}",
                    cli_fmt::render_version(
                        env!("CARGO_PKG_VERSION"),
                        decapod_kernel::library_version(),
                        HOST_CONTRACT_SCHEMA_VERSION,
                        &transports,
                        StyleMode::detect_stdout(),
                    )
                );
            }
            Ok(())
        }
        Commands::Probe {
            repo,
            transport,
            agent_id,
            expected_kernel_range,
        } => {
            let agent = agent_id.unwrap_or_else(default_agent_id);
            let report = match transport {
                TransportArg::Native => {
                    let mut plane = NativeDecapodControlPlane::new(&repo, agent);
                    if let Some(range) = expected_kernel_range {
                        plane = plane.with_expected_kernel_version_range(range);
                    }
                    plane.probe().map_err(|e| anyhow!("{e}"))?
                }
                TransportArg::Process => {
                    let plane = ProcessDecapodControlPlane::new(&repo, agent);
                    plane.probe().map_err(|e| anyhow!("{e}"))?
                }
            };
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.compatible {
                return Err(anyhow!(
                    "compatibility probe refused: {}",
                    report.refusal_reasons.join("; ")
                ));
            }
            Ok(())
        }
        Commands::Run {
            repo,
            intent,
            model,
            transport,
            agent_id,
            events_jsonl,
            read_only,
            todo_id,
            json: _,
        } => {
            if let Some(ref raw_todo) = todo_id {
                pincher::validate_decapod_todo_id(raw_todo)?;
            }
            let (runtime, _) = build_runtime(transport.into(), model, agent_id.clone())?;
            let mut opts = StartIntentOptions::new(&repo, intent);
            opts.agent_id = agent_id;
            opts.todo_id = todo_id;
            if read_only {
                opts.request_mode = RequestMode::ReadOnly;
            }
            let detail = runtime.run_intent(opts).await?;
            if events_jsonl {
                let events = runtime.read_events(&repo, &detail.summary.run_id, None)?;
                for ev in events {
                    println!("{}", serde_json::to_string(&ev)?);
                }
            } else {
                println!("{}", serde_json::to_string_pretty(&detail)?);
            }
            Ok(())
        }
        Commands::Resume {
            repo,
            run_id,
            message,
            transport,
        } => {
            let (runtime, _) = build_runtime(transport.into(), None, None)?;
            let detail = runtime
                .resume_run(&repo, &run_id, message.as_deref())
                .await?;
            println!("{}", serde_json::to_string_pretty(&detail)?);
            Ok(())
        }
        Commands::Decide {
            repo,
            run_id,
            decision_id,
            action,
            comment,
            actor,
            transport,
        } => {
            let (runtime, _) = build_runtime(transport.into(), None, None)?;
            let detail = runtime
                .apply_decision(&repo, &run_id, &decision_id, &action, comment, &actor)
                .await?;
            println!("{}", serde_json::to_string_pretty(&detail)?);
            Ok(())
        }
        Commands::Cancel {
            repo,
            run_id,
            transport,
        } => {
            let (runtime, _) = build_runtime(transport.into(), None, None)?;
            let detail = runtime.cancel_run(&repo, &run_id)?;
            println!("{}", serde_json::to_string_pretty(&detail)?);
            Ok(())
        }
        Commands::Runs {
            repo,
            json,
            transport,
        } => {
            let (runtime, _) = build_runtime(transport.into(), None, None)?;
            let runs = runtime.list_runs(&repo)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&runs)?);
            } else {
                println!(
                    "{}",
                    cli_fmt::render_runs(&repo, &runs, StyleMode::detect_stdout())
                );
            }
            Ok(())
        }
        Commands::Events {
            repo,
            run_id,
            after_seq,
        } => {
            let store = RunEventStore::from_env();
            let events = store.read_events(&repo, &run_id, after_seq)?;
            for ev in events {
                println!("{}", serde_json::to_string(&ev)?);
            }
            Ok(())
        }
        Commands::Serve {
            listen,
            auth_token_stdin,
            allowed_repos,
            transport,
            agent_id,
        } => {
            if !auth_token_stdin {
                return Err(anyhow!(
                    "--auth-token-stdin is required; authentication tokens are never accepted on argv"
                ));
            }
            let mut raw_token = String::new();
            std::io::stdin()
                .read_to_string(&mut raw_token)
                .context("failed to read authentication token from stdin")?;
            let token = raw_token.trim().to_string();
            if token.is_empty() {
                return Err(anyhow!(
                    "authentication token read from stdin must not be empty"
                ));
            }

            let effective_agent = agent_id.unwrap_or_else(default_agent_id);
            let governance_transport: GovernanceTransport = transport.into();
            let (runtime, provider) =
                build_runtime(governance_transport, None, Some(effective_agent.clone()))?;

            let listener = TcpListener::bind(listen)
                .await
                .with_context(|| format!("failed to bind {listen}"))?;
            let bound_addr = listener.local_addr().unwrap_or(listen);

            let banner = cli_fmt::render_serve_ready(
                &ServeSummary {
                    version: env!("CARGO_PKG_VERSION"),
                    listen: bound_addr,
                    protocol: HOST_CONTRACT_SCHEMA_VERSION,
                    transport: governance_transport,
                    kernel_version: decapod_kernel::library_version(),
                    agent_id: &effective_agent,
                    allowed_repos: &allowed_repos,
                },
                StyleMode::detect_stderr(),
            );
            let state = ServerState::new(
                runtime,
                Some(provider),
                SecretString::new(token),
                allowed_repos,
            );

            #[cfg(unix)]
            let terminate_signal =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

            eprintln!("{banner}");
            tracing::info!("Pincher HTTP/SSE server listening on http://{bound_addr}");
            #[cfg(unix)]
            let shutdown = shutdown_signal(terminate_signal);
            #[cfg(not(unix))]
            let shutdown = shutdown_signal();
            serve_on_listener(listener, state, shutdown).await
        }
    }
}

#[cfg(unix)]
async fn shutdown_signal(mut terminate_signal: Option<tokio::signal::unix::Signal>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    let terminate = async {
        if let Some(ref mut sig) = terminate_signal {
            let _ = sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
