mod cli_fmt;

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand, ValueEnum};
use cli_fmt::{ServeSummary, StyleMode};
use pincher::{
    CanonicalHarness, EgressScope, GovernanceTransport, HOST_CONTRACT_SCHEMA_VERSION,
    HarnessDiscoveryOptions, HarnessRoute, LaunchSelectionRequest, NativeDecapodControlPlane,
    OpenAiCompatibleProvider, OrchestratorPolicy, PincherRuntime, ProcessDecapodControlPlane,
    ProviderConfig, ProviderUpdateRequest, RequestMode, ResolvedRoute, RunEventStore, SecretString,
    StartIntentOptions, UsageBudgetPosture, build_governance_kernel, discover_local_harnesses,
    load_repo_agent_routing, parse_authorized_account_declarations,
    server::{ServerState, serve_on_listener},
    verify_launch_binding,
};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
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
  Inspect runtime, local harnesses, and embedded Decapod kernel provenance
    pincher version
    pincher harnesses --human
    pincher probe --repo .

  Execute a governed run or inspect repository run history
    pincher run --repo . --intent \"Add unit tests for parser edge cases\"
    pincher runs --repo .

  Start the authenticated loopback host server for Amnion or Darkmatter
    printf '%s' \"$PINCHER_TOKEN\" | pincher serve --listen 127.0.0.1:7433 --auth-token-stdin";

const HARNESSES_AFTER_HELP: &str = "\
Examples:
  pincher harnesses --human
  pincher harnesses --json
  pincher harnesses --repo . --verify-launch --json
  pincher harnesses --check-login --human";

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
    /// Discover local harnesses offline without running agents or reading credentials.
    #[command(after_help = HARNESSES_AFTER_HELP)]
    Harnesses {
        /// Ask installed CLIs about the active login. Only the exit status is used.
        #[arg(long)]
        check_login: bool,
        /// Read one bounded provider report from `agy usage --json` on stdin.
        #[arg(long)]
        agy_usage_stdin: bool,
        /// Emit machine-readable JSON (`pincher.harness_discovery.v1`).
        #[arg(long, conflicts_with = "human")]
        json: bool,
        /// Emit human-readable Celestial Atelier text output.
        #[arg(long, alias = "text", conflicts_with = "json")]
        human: bool,
        /// Optional repository path whose `.decapod/config.toml` `[agent.routing]` is inspected.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Optional explicit harness selection (`antigravity`, `claude`, `codex`, `pincher`).
        #[arg(long)]
        harness: Option<String>,
        /// Optional explicit model selection.
        #[arg(long)]
        model: Option<String>,
        /// Optional explicit non-secret account label selection.
        #[arg(long)]
        account: Option<String>,
        /// Require strict `local_only` egress (forbids remote harnesses or hosted endpoints).
        #[arg(long)]
        local_only: bool,
        /// Optional repeatable authorized non-secret account listing (`HARNESS=ACCOUNT`).
        #[arg(long = "available-account")]
        available_accounts: Vec<String>,
        /// Expected launch binding fingerprint captured at discovery time (detects selection drift).
        #[arg(long)]
        expected_binding: Option<String>,
        /// Perform fail-closed launch-time binding re-check (exits non-zero when denied).
        #[arg(long)]
        verify_launch: bool,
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
        /// Explicit canonical harness selection (`antigravity`, `claude`, `codex`, `pincher`).
        #[arg(long)]
        harness: Option<String>,
        /// Explicit non-secret account label selection (never a credential value).
        #[arg(long)]
        account: Option<String>,
        /// Require strict `local_only` egress (never moves local input to a remote service).
        #[arg(long)]
        local_only: bool,
        /// Expected launch binding fingerprint captured at discovery time (fail closed if changed).
        #[arg(long)]
        expected_binding: Option<String>,
        /// Ask installed CLIs about active login during launch re-check (exit status only).
        #[arg(long)]
        check_login: bool,
        /// Optional repeatable authorized non-secret account listing (`HARNESS=ACCOUNT`).
        #[arg(long = "available-account")]
        available_accounts: Vec<String>,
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
        /// Optional expected harness (fail closed if different from the running session's binding).
        #[arg(long)]
        harness: Option<String>,
        /// Optional expected model (fail closed if different from the running session's binding).
        #[arg(long)]
        model: Option<String>,
        /// Optional expected account label (fail closed if different from the running session's binding).
        #[arg(long)]
        account: Option<String>,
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

async fn login_status(harness: CanonicalHarness) -> Option<bool> {
    use CanonicalHarness::*;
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
            json,
            human,
            repo,
            harness,
            model,
            account,
            local_only,
            available_accounts,
            expected_binding,
            verify_launch,
        } => {
            let buckets = agy_usage_stdin
                .then(|| agy_quota_buckets(std::io::stdin()))
                .transpose()?;
            let declared_accounts = parse_authorized_account_declarations(&available_accounts)
                .map_err(|e| anyhow!("{e}"))?;
            let mut login_probes = BTreeMap::new();
            if check_login {
                for h in CanonicalHarness::all() {
                    login_probes.insert(h, login_status(h).await);
                }
            }
            let mut opts = HarnessDiscoveryOptions::passive_from_env();
            opts.login_probes = login_probes;
            opts.declared_accounts = declared_accounts;
            if let Some(ref b) = buckets {
                opts.quota_buckets = Some(b.clone());
                opts.usage_source = Some("agy_usage_stdin".to_string());
                opts.usage_observed_at = Some(opts.observed_at);
            }
            let mut report = discover_local_harnesses(&opts);

            let should_check_selection = verify_launch
                || repo.is_some()
                || harness.is_some()
                || model.is_some()
                || account.is_some()
                || local_only
                || expected_binding.is_some();
            if should_check_selection {
                let repo_routing = match repo.as_deref() {
                    Some(path) => load_repo_agent_routing(path).map_err(|e| anyhow!("{e}"))?,
                    None => None,
                };
                let pincher_egress = std::env::var("PINCHER_PROVIDER")
                    .ok()
                    .filter(|p| p.trim().eq_ignore_ascii_case("ollama"))
                    .map(|_| EgressScope::LocalOnly)
                    .or_else(|| {
                        std::env::var("PINCHER_PROVIDER_URL")
                            .ok()
                            .filter(|u| !u.trim().is_empty())
                            .map(|u| pincher::derive_egress_scope("custom", &u))
                    });
                let pincher_model = std::env::var("PINCHER_MODEL")
                    .ok()
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty());
                let check = verify_launch_binding(
                    &LaunchSelectionRequest {
                        repo_routing,
                        explicit_harness: harness,
                        explicit_model: model,
                        explicit_account: account,
                        required_egress_scope: local_only.then_some(EgressScope::LocalOnly),
                        pincher_provider_egress: pincher_egress,
                        pincher_configured_model: pincher_model,
                        expected_binding_fingerprint: expected_binding,
                        expected_route: None,
                        active_session_binding: None,
                    },
                    &report,
                );
                report.selection_check = Some(check);
            }

            let emit_human = if human {
                true
            } else if json || agy_usage_stdin {
                false
            } else {
                std::io::stdout().is_terminal()
            };

            if emit_human {
                println!(
                    "{}",
                    cli_fmt::render_harnesses(&report, StyleMode::detect_stdout())
                );
            } else {
                println!("{}", serde_json::to_string_pretty(&report)?);
            }

            if verify_launch
                && let Some(ref check) = report.selection_check
                && !check.allowed
                && let Some(ref denial) = check.denial
            {
                return Err(anyhow!("{}: {}", denial.code.as_str(), denial.message));
            }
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
            harness,
            account,
            local_only,
            expected_binding,
            check_login,
            available_accounts,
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
            let repo_routing = load_repo_agent_routing(&repo).map_err(|e| anyhow!("{e}"))?;
            let has_explicit_selection = harness.is_some()
                || account.is_some()
                || expected_binding.is_some()
                || local_only
                || check_login
                || !available_accounts.is_empty()
                || repo_routing.is_some();

            let mut verified_launch_binding = None;
            let mut resolved_route = None;
            let mut effective_model_for_provider = model.clone();
            let mut effective_account = account.clone();

            if has_explicit_selection {
                let declared_accounts = parse_authorized_account_declarations(&available_accounts)
                    .map_err(|e| anyhow!("{e}"))?;
                let mut login_probes = BTreeMap::new();
                if check_login {
                    for h in CanonicalHarness::all() {
                        login_probes.insert(h, login_status(h).await);
                    }
                }
                let effective_harness_hint = harness
                    .as_deref()
                    .or_else(|| {
                        repo_routing
                            .as_ref()
                            .and_then(|r| r.primary.as_ref())
                            .map(|p| p.harness.as_str())
                    })
                    .unwrap_or("pincher");
                let (pincher_egress, pincher_model) = if effective_harness_hint
                    .trim()
                    .eq_ignore_ascii_case("pincher")
                {
                    let cfg = ProviderConfig::from_env();
                    (
                        cfg.as_ref().map(|c| c.egress_scope),
                        cfg.as_ref().map(|c| c.model.clone()),
                    )
                } else {
                    (None, None)
                };
                let mut disc_opts = HarnessDiscoveryOptions::passive_from_env();
                disc_opts.login_probes = login_probes;
                disc_opts.declared_accounts = declared_accounts;
                disc_opts.pincher_configured_model = pincher_model.clone();
                let discovery = discover_local_harnesses(&disc_opts);

                let check = verify_launch_binding(
                    &LaunchSelectionRequest {
                        repo_routing: repo_routing.clone(),
                        explicit_harness: harness,
                        explicit_model: model.clone(),
                        explicit_account: account,
                        required_egress_scope: local_only.then_some(EgressScope::LocalOnly),
                        pincher_provider_egress: pincher_egress,
                        pincher_configured_model: pincher_model,
                        expected_binding_fingerprint: expected_binding,
                        expected_route: None,
                        active_session_binding: None,
                    },
                    &discovery,
                );
                if !check.allowed {
                    let denial = check
                        .denial
                        .expect("denied LaunchBindingCheck must carry denial detail");
                    return Err(anyhow!("{}: {}", denial.code.as_str(), denial.message));
                }
                if let Some(binding) = check.binding {
                    let mut route = HarnessRoute::new(&binding.harness, &binding.model);
                    route.account = binding.account.clone();
                    effective_account = binding.account.clone();
                    if binding.harness == "pincher" && effective_model_for_provider.is_none() {
                        effective_model_for_provider = Some(binding.model.clone());
                    }
                    resolved_route = Some(ResolvedRoute {
                        selected: route,
                        route_source: binding.route_source,
                        orchestrator_policy: repo_routing
                            .as_ref()
                            .map(|r| r.orchestrator_policy)
                            .unwrap_or(OrchestratorPolicy::ExplicitOnly),
                        failed_over: false,
                        failover_attempts: Vec::new(),
                        remaining_fallback_chain: Vec::new(),
                        usage_posture: UsageBudgetPosture::default(),
                        launch_binding: Some(binding.clone()),
                    });
                    verified_launch_binding = Some(binding);
                }
            }

            let (runtime, _) = build_runtime(
                transport.into(),
                effective_model_for_provider,
                agent_id.clone(),
            )?;
            let mut opts = StartIntentOptions::new(&repo, intent);
            opts.agent_id = agent_id;
            opts.todo_id = todo_id;
            opts.account = effective_account;
            opts.resolved_route = resolved_route;
            opts.launch_binding = verified_launch_binding;
            if local_only {
                opts.required_egress_scope = Some(EgressScope::LocalOnly);
            }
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
            harness,
            model,
            account,
            transport,
        } => {
            let (runtime, _) = build_runtime(transport.into(), None, None)?;
            if harness.is_some() || model.is_some() || account.is_some() {
                let existing = runtime
                    .get_run_detail(&repo, &run_id)?
                    .ok_or_else(|| anyhow!("run `{run_id}` not found"))?;
                let active_route = existing
                    .orchestration_route
                    .as_ref()
                    .and_then(|r| r.launch_binding.as_ref())
                    .map(|b| {
                        let mut r = HarnessRoute::new(&b.harness, &b.model);
                        r.account = b.account.clone();
                        r
                    })
                    .or_else(|| {
                        existing
                            .orchestration_route
                            .as_ref()
                            .map(|r| r.selected.clone())
                    })
                    .or_else(|| {
                        existing.summary.inference_binding.as_ref().map(|b| {
                            let h = CanonicalHarness::parse(&b.provider)
                                .map(|c| c.as_str())
                                .unwrap_or("pincher");
                            let mut r = HarnessRoute::new(h, &b.model);
                            r.account = b.account.clone();
                            r
                        })
                    });
                if let Some(active) = active_route {
                    let discovery =
                        discover_local_harnesses(&HarnessDiscoveryOptions::passive_from_env());
                    let check = verify_launch_binding(
                        &LaunchSelectionRequest {
                            repo_routing: None,
                            explicit_harness: harness.or_else(|| Some(active.harness.clone())),
                            explicit_model: model.or_else(|| Some(active.model.clone())),
                            explicit_account: account.or_else(|| active.account.clone()),
                            required_egress_scope: None,
                            pincher_provider_egress: None,
                            pincher_configured_model: Some(active.model.clone()),
                            expected_binding_fingerprint: None,
                            expected_route: None,
                            active_session_binding: Some(active),
                        },
                        &discovery,
                    );
                    if !check.allowed
                        && let Some(denial) = check.denial
                    {
                        return Err(anyhow!("{}: {}", denial.code.as_str(), denial.message));
                    }
                }
            }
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
