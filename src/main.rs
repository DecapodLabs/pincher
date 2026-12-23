use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use pincher::{
    GovernanceTransport, HOST_CONTRACT_SCHEMA_VERSION, NativeDecapodControlPlane,
    OpenAiCompatibleProvider, PincherRuntime, ProcessDecapodControlPlane, ProviderUpdateRequest,
    RequestMode, RunEventStore, SecretString, StartIntentOptions, build_governance_kernel,
    server::{ServerState, serve_with_shutdown},
};
use std::io::Read;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::{EnvFilter, fmt};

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
    about = "Intrinsically governed Rust agent runtime powered by Decapod"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Print Pincher version, embedded Decapod kernel version, and protocol info.
    Version {
        #[arg(long)]
        json: bool,
    },
    /// Probe repository discovery, kernel compatibility, and explicit transport provenance.
    Probe {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
        #[arg(long)]
        agent_id: Option<String>,
        /// Optional expected Decapod kernel semver range for native compatibility negotiation.
        #[arg(long)]
        expected_kernel_range: Option<String>,
    },
    /// Execute a governed multi-turn run for an intent against a repository.
    Run {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, alias = "prompt")]
        intent: String,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
        #[arg(long)]
        agent_id: Option<String>,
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
    /// Resume an interrupted or persisted governed run.
    Resume {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        message: Option<String>,
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
    },
    /// Submit a human decision receipt (`approve`, `deny`, or `respond`) and resume.
    Decide {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        decision_id: String,
        #[arg(long)]
        action: String,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long, default_value = "human")]
        actor: String,
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
    },
    /// Cooperatively cancel an active run while preserving Decapod custody.
    Cancel {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        run_id: String,
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
    },
    /// List governed runs for a repository reconciled against Decapod.
    Runs {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        json: bool,
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
    },
    /// Replay recorded `pincher.host.v1` events for a run.
    Events {
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        after_seq: Option<u64>,
    },
    /// Start the authenticated local HTTP + SSE runtime server.
    Serve {
        #[arg(long, default_value = "127.0.0.1:7433")]
        listen: SocketAddr,
        /// Read the bearer authentication token from stdin (never passed via argv).
        #[arg(long)]
        auth_token_stdin: bool,
        /// Optional repeatable repository allowlist enforced on every request.
        #[arg(long = "allowed-repo")]
        allowed_repos: Vec<PathBuf>,
        #[arg(long, value_enum, default_value_t = TransportArg::Native)]
        transport: TransportArg,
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

fn main() -> Result<()> {
    // Support Decapod's supervised in-process kernel worker/init dispatch (#2214, #16):
    // when invoked with `DECAPOD_VALIDATE_WORKER=1`, `DECAPOD_KERNEL_SUBCOMMAND=1`,
    // or `__project-check-worker`, delegate directly to the linked `decapod_kernel::run()`.
    let is_kernel_dispatch = std::env::var("DECAPOD_VALIDATE_WORKER").as_deref() == Ok("1")
        || std::env::var("DECAPOD_KERNEL_SUBCOMMAND").as_deref() == Ok("1")
        || std::env::args()
            .nth(1)
            .is_some_and(|a| a == "__project-check-worker" || a == "__validate-worker");
    if is_kernel_dispatch {
        return decapod_kernel::run().map_err(|e| anyhow!("{e}"));
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to build Tokio runtime")?
        .block_on(async_main())
}

async fn async_main() -> Result<()> {
    fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Version { json } => {
            let payload = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "decapod_kernel_version": decapod_kernel::library_version(),
                "protocol": HOST_CONTRACT_SCHEMA_VERSION,
                "supported_transports": [
                    GovernanceTransport::NativeLibrary.as_str(),
                    GovernanceTransport::ProcessCliRpc.as_str(),
                ],
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else {
                println!(
                    "pincher {} (decapod-kernel {}, protocol {})",
                    env!("CARGO_PKG_VERSION"),
                    decapod_kernel::library_version(),
                    HOST_CONTRACT_SCHEMA_VERSION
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
            } else if runs.is_empty() {
                println!("No runs recorded for {}", repo.display());
            } else {
                for run in runs {
                    let target_label = run
                        .active_target
                        .as_ref()
                        .map(|t| t.compact_label.as_str())
                        .unwrap_or("[unknown] target:unavailable");
                    println!(
                        "{}  {}  state={:?}  auth={}  intent={}",
                        run.run_id, target_label, run.state, run.authoritative, run.intent
                    );
                }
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
                    "--auth-token-stdin is required; bearer tokens are never accepted on argv"
                ));
            }
            let mut raw_token = String::new();
            std::io::stdin()
                .read_to_string(&mut raw_token)
                .context("failed to read bearer token from stdin")?;
            let token = raw_token.trim().to_string();
            if token.is_empty() {
                return Err(anyhow!("bearer token read from stdin must not be empty"));
            }

            let (runtime, provider) = build_runtime(transport.into(), None, agent_id)?;
            let state = ServerState::new(
                runtime,
                Some(provider),
                SecretString::new(token),
                allowed_repos,
            );

            tracing::info!("Pincher HTTP/SSE server listening on http://{listen}");
            serve_with_shutdown(listen, state, shutdown_signal()).await
        }
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            let _ = sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}
