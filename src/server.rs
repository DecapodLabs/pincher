//! Authenticated local HTTP + SSE runtime server (`pincher serve`).
//!
//! Security boundaries:
//! - Binds loopback addresses (`127.0.0.1` / `[::1]`) by default.
//! - Requires `Authorization: Bearer <token>` verified in constant time on
//!   EVERY endpoint (token read via stdin, never argv).
//! - Enforces canonical repository allowlist when `--allowed-repo` is supplied.
//! - NEVER returns API keys or bearer tokens in any response or error payload.

mod publication;

use crate::governed_run::{CrossRepoPrecondition, ResourceBudgetCap};
use crate::host_contract::{
    ComparisonContext, CompositionTargetBinding, DispatchReceipt, DispatchTargetIdentity,
    EgressScope, HOST_CONTRACT_SCHEMA_VERSION, HostEvent, InitRepoReceipt, ModelCatalogSnapshot,
    RequestMode, SelectionContext, TargetBindingMismatch, redact_secrets,
};
use crate::kernel_adapter::{CloudDecisionEvidence, validate_decapod_todo_id};
use crate::orchestration::{
    ActiveWorkstreamRef, AuthorizedRepoEntry, CANONICAL_HARNESS_IDS, CONCISE_LIFECYCLE_SCHEMA_V1,
    CanonicalHarness, ConciseLifecycleResponse, ESTATE_ROUTING_SCHEMA_V1,
    EstateDispatchIdempotencyCache, EstateDispatchRecord, EstateRoutingDisposition,
    EstateRoutingRequest, HarnessAccountListing, HarnessDiscoveryOptions, HarnessRoute,
    IntentScopeKind, LaunchBindingDenial, LaunchBindingDenialCode, LaunchSelectionRequest,
    ORCHESTRATION_ENVELOPE_SCHEMA_V1, OrchestrationEnvelope, RoutingConfigError, THREAD_ZERO_ID,
    canonical_available_harnesses, derive_stable_correlation_id, derive_stable_idempotency_key,
    discover_local_harnesses, load_repo_agent_routing, recheck_estate_admission,
    resolve_estate_routing, resolve_route_with_failover, validate_account_label,
    verify_launch_binding,
};
use crate::provider::{
    OpenAiCompatibleProvider, ProviderStatus, ProviderUpdateRequest, SecretString,
};
use crate::runtime::{
    ApplyDecisionOptions, ApplyHandoffOptions, PincherRuntime, RuntimeActionError,
    RuntimeActionErrorKind, StartIntentOptions,
};
use crate::session_observation::{SessionObservationProjection, SessionObservationReconciler};
use anyhow::{Context, Result, anyhow};
use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event as SseEvent, KeepAlive, Sse},
    },
    routing::{get, post},
};
use futures_util::stream::Stream;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

#[derive(Clone)]
pub struct ServerState {
    publication: Arc<tokio::sync::Mutex<()>>,
    runtime: PincherRuntime,
    live_provider: Option<Arc<OpenAiCompatibleProvider>>,
    auth_token: SecretString,
    allowed_repos: Vec<PathBuf>,
    estate_idempotency: Arc<Mutex<EstateDispatchIdempotencyCache>>,
    session_observations: Arc<Mutex<SessionObservationReconciler>>,
}

impl ServerState {
    pub fn new(
        runtime: PincherRuntime,
        live_provider: Option<Arc<OpenAiCompatibleProvider>>,
        auth_token: SecretString,
        allowed_repos: Vec<PathBuf>,
    ) -> Self {
        let canonical_allowed = allowed_repos
            .into_iter()
            .map(|p| fs::canonicalize(&p).unwrap_or(p))
            .collect();
        Self {
            publication: Arc::new(tokio::sync::Mutex::new(())),
            runtime,
            live_provider,
            auth_token,
            allowed_repos: canonical_allowed,
            estate_idempotency: Arc::new(Mutex::new(EstateDispatchIdempotencyCache::default())),
            session_observations: Arc::new(Mutex::new(
                SessionObservationReconciler::with_default_limits(),
            )),
        }
    }

    /// Attach a shared local-first [`SessionObservationReconciler`] so existing
    /// Amnion and Darkmatter projection consumers can read `/v1/observations`
    /// without starting any new daemon or database (#60).
    pub fn with_session_observations(
        mut self,
        reconciler: Arc<Mutex<SessionObservationReconciler>>,
    ) -> Self {
        self.session_observations = reconciler;
        self
    }

    pub fn session_observations(&self) -> Arc<Mutex<SessionObservationReconciler>> {
        Arc::clone(&self.session_observations)
    }

    fn verify_bearer(&self, headers: &HeaderMap) -> Result<(), ApiError> {
        let auth = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| ApiError::unauthorized("missing Authorization header"))?;
        let token = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
            .ok_or_else(|| ApiError::unauthorized("invalid Authorization scheme"))?;
        if !constant_time_eq(token.as_bytes(), self.auth_token.expose_secret().as_bytes()) {
            return Err(ApiError::unauthorized("invalid bearer token"));
        }
        Ok(())
    }

    fn verify_repo_allowed(&self, raw_repo: &str) -> Result<PathBuf, ApiError> {
        let trimmed = raw_repo.trim();
        if trimmed.is_empty() {
            return Err(ApiError::bad_request("missing `repo` parameter"));
        }
        let canonical = fs::canonicalize(Path::new(trimmed))
            .map_err(|_| ApiError::forbidden("repository path is not accessible or allowed"))?;

        if !self.allowed_repos.is_empty() && !self.allowed_repos.contains(&canonical) {
            return Err(ApiError::forbidden(
                "repository is not in the server's --allowed-repo allowlist",
            ));
        }

        Ok(canonical)
    }

    fn build_authorized_inventory(&self) -> Result<Vec<AuthorizedRepoEntry>, ApiError> {
        let mut inventory = Vec::with_capacity(self.allowed_repos.len());
        for repo_path in &self.allowed_repos {
            let repo_path_str = repo_path.to_string_lossy().to_string();
            let dir_name = repo_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&repo_path_str)
                .to_string();
            let mut aliases = vec![dir_name.clone()];
            let mut repo_id = dir_name;

            let config_path = repo_path.join(".decapod").join("config.toml");
            if let Ok(raw) = fs::read_to_string(&config_path)
                && let Ok(parsed) = raw.parse::<toml::Value>()
                && let Some(product_name) = parsed
                    .get("repo")
                    .and_then(toml::Value::as_table)
                    .and_then(|t| t.get("product_name"))
                    .and_then(toml::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                repo_id = product_name.to_string();
                if !aliases.iter().any(|a| a.eq_ignore_ascii_case(product_name)) {
                    aliases.push(product_name.to_string());
                }
            }

            let routing =
                load_repo_agent_routing(repo_path).map_err(ApiError::from_routing_error)?;
            let mut active_todos = Vec::new();
            if let Ok(runs) = self.runtime.list_runs(repo_path) {
                for run in runs {
                    if let Some(todo_id) = run.todo_id.clone() {
                        active_todos.push(ActiveWorkstreamRef {
                            repo_id: repo_id.clone(),
                            todo_id,
                            run_id: Some(run.run_id.clone()),
                            title: run.intent.clone(),
                            state: run.state.as_str().to_string(),
                            worktree_path: run.worktree_path.clone(),
                            correlation_id: None,
                        });
                    }
                }
            }

            inventory.push(AuthorizedRepoEntry {
                repo_id,
                repo_path: repo_path_str,
                aliases,
                active_todos,
                supports_thread_zero: true,
                routing,
            });
        }
        Ok(inventory)
    }
}

/// Constant-time byte-slice equality without short-circuiting on content bytes.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff: u8 = if a.len() == b.len() { 0 } else { 1 };
    for i in 0..max_len {
        let ba = a.get(i).copied().unwrap_or(0);
        let bb = b.get(i).copied().unwrap_or(0);
        diff |= ba ^ bb;
    }
    std::hint::black_box(diff) == 0
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    code: Option<String>,
    message: String,
    extra: Option<serde_json::Value>,
}

impl ApiError {
    fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: None,
            message: msg.into(),
            extra: None,
        }
    }

    fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: None,
            message: msg.into(),
            extra: None,
        }
    }

    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: None,
            message: msg.into(),
            extra: None,
        }
    }

    fn bad_request_with_code(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: Some(code.into()),
            message: msg.into(),
            extra: None,
        }
    }

    fn service_unavailable_with_code(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: Some(code.into()),
            message: msg.into(),
            extra: None,
        }
    }

    fn forbidden_with_code(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: Some(code.into()),
            message: msg.into(),
            extra: None,
        }
    }

    fn from_target_mismatch(mismatch: TargetBindingMismatch) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code: Some(mismatch.code.clone()),
            message: mismatch.message.clone(),
            extra: serde_json::to_value(&mismatch).ok(),
        }
    }

    fn from_launch_denial(denial: LaunchBindingDenial) -> Self {
        let status = match denial.code {
            LaunchBindingDenialCode::SelectionChangedBeforeLaunch
            | LaunchBindingDenialCode::RunningSessionSelectionImmutable => StatusCode::CONFLICT,
            LaunchBindingDenialCode::HarnessCliMissing
            | LaunchBindingDenialCode::AccountUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            LaunchBindingDenialCode::LocalOnlyEgressViolation => StatusCode::FORBIDDEN,
            LaunchBindingDenialCode::UnsupportedHarness
            | LaunchBindingDenialCode::UnsupportedModel
            | LaunchBindingDenialCode::InvalidAccountLabel => StatusCode::BAD_REQUEST,
        };
        Self {
            status,
            code: Some(denial.code.as_str().to_string()),
            message: denial.message.clone(),
            extra: serde_json::to_value(&denial).ok(),
        }
    }

    fn from_routing_error(err: RoutingConfigError) -> Self {
        match err {
            RoutingConfigError::AllRoutesUnavailable { .. } => {
                Self::service_unavailable_with_code("ALL_ROUTES_UNAVAILABLE", err.to_string())
            }
            RoutingConfigError::ThreadZeroUnsupported { .. } => {
                Self::service_unavailable_with_code("THREAD_ZERO_UNSUPPORTED", err.to_string())
            }
            RoutingConfigError::UnauthorizedScope { .. } => {
                Self::forbidden_with_code("UNAUTHORIZED_REPO_SCOPE", err.to_string())
            }
            RoutingConfigError::UnsupportedHarness { .. } => {
                Self::bad_request_with_code("UNSUPPORTED_HARNESS", err.to_string())
            }
            RoutingConfigError::InvalidEnvelope(_) => {
                Self::bad_request_with_code("INVALID_ORCHESTRATION_ENVELOPE", err.to_string())
            }
            RoutingConfigError::Io(_)
            | RoutingConfigError::TomlParse(_)
            | RoutingConfigError::InvalidRouting(_) => {
                Self::bad_request_with_code("INVALID_ROUTING_CONFIG", err.to_string())
            }
        }
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: None,
            message: msg.into(),
            extra: None,
        }
    }

    fn internal(err: anyhow::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: None,
            message: redact_secrets(&err.to_string()),
            extra: None,
        }
    }

    fn from_runtime(err: anyhow::Error) -> Self {
        if let Some(action_err) = err.downcast_ref::<RuntimeActionError>() {
            let status = match action_err.kind {
                RuntimeActionErrorKind::NotFound => StatusCode::NOT_FOUND,
                RuntimeActionErrorKind::BadRequest => StatusCode::BAD_REQUEST,
                RuntimeActionErrorKind::Conflict => StatusCode::CONFLICT,
                RuntimeActionErrorKind::Forbidden => StatusCode::FORBIDDEN,
                RuntimeActionErrorKind::ServiceUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            };
            return Self {
                status,
                code: Some(action_err.code.clone()),
                message: redact_secrets(&action_err.message),
                extra: None,
            };
        }
        Self::internal(err)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = serde_json::json!({
            "error": redact_secrets(&self.message),
            "status": self.status.as_u16(),
        });
        if let Some(code) = self.code
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("code".to_string(), serde_json::Value::String(code));
        }
        if let Some(serde_json::Value::Object(extra_map)) = self.extra
            && let Some(obj) = body.as_object_mut()
        {
            for (k, v) in extra_map {
                obj.entry(k).or_insert(v);
            }
        }
        (self.status, Json(body)).into_response()
    }
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    decapod_kernel_version: String,
    embedded_decapod_version: String,
    protocol: &'static str,
    transport: String,
    provider_configured: bool,
    provider: ProviderStatus,
}

#[derive(Debug, Deserialize)]
struct RepoQuery {
    repo: String,
}

#[derive(Debug, Deserialize)]
struct RoutingQuery {
    #[serde(default)]
    repo: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InboxQuery {
    repo: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    repo: String,
    run_id: Option<String>,
    after_seq: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct SubmitIntentBody {
    #[serde(default)]
    repo: Option<String>,
    #[serde(default, alias = "prompt")]
    intent: String,
    agent_id: Option<String>,
    #[serde(default = "default_true")]
    auto_init_local: bool,
    #[serde(default = "default_true")]
    run_project_tests: bool,
    #[serde(default)]
    synchronous: bool,
    #[serde(default, alias = "mode")]
    request_mode: RequestMode,
    #[serde(default)]
    selection_context: Option<SelectionContext>,
    #[serde(default)]
    comparison_context: Option<ComparisonContext>,
    #[serde(default = "default_true")]
    plan_approved: bool,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    harness: Option<String>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    expected_binding: Option<String>,
    #[serde(default)]
    available_accounts: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    egress_scope: Option<EgressScope>,
    #[serde(default)]
    expected_base: Option<String>,
    #[serde(default)]
    path_scope: Vec<String>,
    #[serde(default = "default_true")]
    intent_confirmed: bool,
    #[serde(default)]
    todo_id: Option<String>,
    #[serde(default)]
    cross_repo_preconditions: Vec<CrossRepoPrecondition>,
    #[serde(default)]
    resource_budget_cap: Option<ResourceBudgetCap>,
    #[serde(default)]
    orchestration_envelope: Option<OrchestrationEnvelope>,
    #[serde(default)]
    unavailable_harnesses: BTreeMap<String, String>,
    #[serde(default)]
    candidate_repos: Vec<String>,
    #[serde(default)]
    scope_kind: Option<IntentScopeKind>,
    #[serde(default)]
    correlation_id: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default)]
    target_run_id: Option<String>,
    #[serde(default)]
    thread_zero_supported: Option<bool>,
    #[serde(default)]
    composition_binding: Option<CompositionTargetBinding>,
}

#[derive(Debug, Deserialize)]
struct InitRepoBody {
    path: String,
    #[serde(default)]
    create_git_if_missing: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct DecisionBody {
    repo: String,
    decision_id: String,
    #[serde(alias = "decision")]
    action: String,
    #[serde(alias = "reply", alias = "response")]
    comment: Option<String>,
    actor: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    subject_rev: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    work_unit_id: Option<String>,
    #[serde(default)]
    intent_id: Option<String>,
    #[serde(default)]
    external_decision_id: Option<String>,
    #[serde(default)]
    evidence: Option<CloudDecisionEvidence>,
    #[serde(default, alias = "receipt_envelope", alias = "signed_receipt")]
    policy_receipt_envelope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HandoffBody {
    repo: String,
    #[serde(default)]
    handoff_id: Option<String>,
    action: String,
    #[serde(default, alias = "reply", alias = "response")]
    comment: Option<String>,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    subject_rev: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    work_unit_id: Option<String>,
    #[serde(default)]
    intent_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PauseBody {
    repo: String,
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    subject_rev: Option<String>,
}

#[derive(Debug, Deserialize)]
struct MessageBody {
    repo: String,
    #[serde(alias = "text", alias = "content")]
    message: String,
    #[serde(default, alias = "mode")]
    request_mode: Option<RequestMode>,
    #[serde(default)]
    selection_context: Option<SelectionContext>,
    #[serde(default)]
    comparison_context: Option<ComparisonContext>,
    #[serde(default)]
    composition_binding: Option<CompositionTargetBinding>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RepoBody {
    repo: String,
}

#[derive(Debug, Deserialize)]
struct ResumeBody {
    repo: String,
    message: Option<String>,
    #[serde(default, alias = "mode")]
    request_mode: Option<RequestMode>,
    #[serde(default)]
    selection_context: Option<SelectionContext>,
    #[serde(default)]
    composition_binding: Option<CompositionTargetBinding>,
}

/// Build the Axum router for `pincher serve`.
pub fn build_router(state: ServerState) -> Router {
    Router::new()
        .route("/v1/health", get(handle_health))
        .route(
            "/v1/provider",
            get(handle_get_provider).post(handle_post_provider),
        )
        .route("/v1/models", get(handle_list_models))
        .route("/v1/routing", get(handle_get_routing))
        .route("/v1/observations", get(handle_get_observations))
        .route("/v1/init-repo", post(handle_init_repo))
        .route("/v1/runs", get(handle_list_runs))
        .route("/v1/inbox", get(handle_inbox))
        .route("/v1/runs/{run_id}", get(handle_get_run))
        .route("/v1/events", get(handle_events_sse))
        .route("/v1/stream", get(handle_events_sse))
        .route("/v1/intents", post(handle_submit_intent))
        .route("/v1/explain", post(handle_explain))
        .route("/v1/runs/{run_id}/decisions", post(handle_decision))
        .route("/v1/runs/{run_id}/handoff", post(handle_handoff))
        .route("/v1/runs/{run_id}/publication", post(publication::handle))
        .route("/v1/runs/{run_id}/pause", post(handle_pause))
        .route("/v1/runs/{run_id}/message", post(handle_message))
        .route("/v1/runs/{run_id}/cancel", post(handle_cancel))
        .route("/v1/runs/{run_id}/resume", post(handle_resume))
        .with_state(Arc::new(state))
}

/// Bind a TCP listener on `listen_addr` and serve until `shutdown` resolves.
/// Cancels all active runs cleanly on shutdown.
pub async fn serve_with_shutdown<F>(
    listen_addr: SocketAddr,
    state: ServerState,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind(listen_addr)
        .await
        .with_context(|| format!("failed to bind {listen_addr}"))?;
    serve_on_listener(listener, state, shutdown).await
}

/// Serve on an already-bound `TcpListener` (ideal for tests binding port 0).
pub async fn serve_on_listener<F>(
    listener: TcpListener,
    state: ServerState,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let runtime_for_shutdown = state.runtime.clone();
    let app = build_router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.await;
            runtime_for_shutdown.cancel_all_active();
        })
        .await
        .map_err(|e| anyhow!("HTTP server error: {e}"))
}

async fn handle_health(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Result<Json<HealthResponse>, ApiError> {
    state.verify_bearer(&headers)?;
    let status = state.runtime.provider().status();
    let kernel_ver = state.runtime.kernel().kernel_version();
    Ok(Json(HealthResponse {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        decapod_kernel_version: kernel_ver.clone(),
        embedded_decapod_version: kernel_ver,
        protocol: HOST_CONTRACT_SCHEMA_VERSION,
        transport: state.runtime.kernel().transport().as_str().to_string(),
        provider_configured: status.configured,
        provider: status,
    }))
}

async fn handle_get_provider(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Result<Json<ProviderStatus>, ApiError> {
    state.verify_bearer(&headers)?;
    Ok(Json(state.runtime.provider().status()))
}

async fn handle_post_provider(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(body): Json<ProviderUpdateRequest>,
) -> Result<Json<ProviderStatus>, ApiError> {
    state.verify_bearer(&headers)?;
    let Some(ref provider) = state.live_provider else {
        return Err(ApiError::bad_request(
            "runtime provider is immutable in fixture mode",
        ));
    };
    let updated = provider.update_config(body).map_err(ApiError::internal)?;
    Ok(Json(updated))
}

async fn handle_list_models(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Result<Json<ModelCatalogSnapshot>, ApiError> {
    state.verify_bearer(&headers)?;
    let catalog = state.runtime.provider().discover_models().await;
    Ok(Json(catalog))
}

async fn handle_get_routing(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<RoutingQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let provider_status = state.runtime.provider().status();
    if let Some(raw_repo) = q.repo.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let repo = state.verify_repo_allowed(raw_repo)?;
        let repo_routing = load_repo_agent_routing(&repo).map_err(ApiError::from_routing_error)?;
        let fallback_chain = repo_routing
            .as_ref()
            .map(|r| r.fallback_chain())
            .unwrap_or_default();
        let (repo_identity, repo_fingerprint) =
            DispatchTargetIdentity::canonical_repo_identity(&repo, None);
        let (sel_harness, sel_model) = repo_routing
            .as_ref()
            .and_then(|r| r.primary.as_ref())
            .map(|p| (Some(p.harness.clone()), Some(p.model.clone())))
            .unwrap_or_else(|| {
                (
                    Some(provider_status.provider_name.to_ascii_lowercase()),
                    Some(provider_status.model.clone()),
                )
            });
        let selected_target = DispatchTargetIdentity::selected(
            &repo,
            None,
            None,
            None,
            None,
            sel_harness,
            sel_model,
            None,
            None,
            RequestMode::GovernedChange,
            Vec::new(),
        );
        return Ok(Json(serde_json::json!({
            "schema_version": ORCHESTRATION_ENVELOPE_SCHEMA_V1,
            "repo": repo.to_string_lossy(),
            "repo_identity": repo_identity,
            "repo_fingerprint": repo_fingerprint,
            "selected_target": selected_target,
            "canonical_harnesses": CANONICAL_HARNESS_IDS,
            "available_harnesses": canonical_available_harnesses(),
            "harness_discovery": discover_local_harnesses(&HarnessDiscoveryOptions::passive_from_env()),
            "routing": repo_routing,
            "fallback_chain": fallback_chain,
        })));
    }

    let authorized_inventory = state.build_authorized_inventory()?;
    let inventory_identities: Vec<serde_json::Value> = authorized_inventory
        .iter()
        .map(|entry| {
            serde_json::json!({
                "repo_id": entry.repo_id,
                "repo_identity": entry.canonical_repo_identity(),
                "repo_fingerprint": entry.repo_fingerprint(),
                "repo_path": entry.repo_path,
            })
        })
        .collect();
    let selected_target = if authorized_inventory.is_empty() {
        DispatchTargetIdentity::unknown("no authorized repositories configured")
    } else if authorized_inventory.len() == 1 {
        let only = &authorized_inventory[0];
        let (sel_harness, sel_model) = only
            .routing
            .as_ref()
            .and_then(|r| r.primary.as_ref())
            .map(|p| (Some(p.harness.clone()), Some(p.model.clone())))
            .unwrap_or_else(|| {
                (
                    Some(provider_status.provider_name.to_ascii_lowercase()),
                    Some(provider_status.model.clone()),
                )
            });
        DispatchTargetIdentity::selected(
            Path::new(&only.repo_path),
            Some(&only.repo_id),
            None,
            None,
            None,
            sel_harness,
            sel_model,
            None,
            None,
            RequestMode::GovernedChange,
            Vec::new(),
        )
    } else {
        DispatchTargetIdentity::unresolved(
            "estate",
            format!(
                "{} authorized repositories available; select a target or specify canonical repo identity",
                authorized_inventory.len()
            ),
        )
    };
    Ok(Json(serde_json::json!({
        "schema_version": ESTATE_ROUTING_SCHEMA_V1,
        "scope": "estate",
        "orchestration_thread": THREAD_ZERO_ID,
        "selected_target": selected_target,
        "repo_identities": inventory_identities,
        "canonical_harnesses": CANONICAL_HARNESS_IDS,
        "available_harnesses": canonical_available_harnesses(),
        "harness_discovery": discover_local_harnesses(&HarnessDiscoveryOptions::passive_from_env()),
        "authorized_inventory": authorized_inventory,
    })))
}

#[derive(Debug, Deserialize)]
struct ObservationsQuery {
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    repo_id: Option<String>,
}

async fn handle_get_observations(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<ObservationsQuery>,
) -> Result<Json<SessionObservationProjection>, ApiError> {
    state.verify_bearer(&headers)?;
    let mut rec = state
        .session_observations
        .lock()
        .map_err(|_| ApiError::internal(anyhow!("session observation mutex poisoned")))?;
    let projection = rec.project(
        q.tenant_id.as_deref().filter(|s| !s.trim().is_empty()),
        q.repo_id.as_deref().filter(|s| !s.trim().is_empty()),
        chrono::Utc::now(),
    );
    Ok(Json(projection))
}

async fn handle_init_repo(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(body): Json<InitRepoBody>,
) -> Result<(StatusCode, Json<InitRepoReceipt>), ApiError> {
    state.verify_bearer(&headers)?;
    if body.path.trim().is_empty() {
        return Err(ApiError::bad_request("`path` must not be empty"));
    }
    let receipt = state
        .runtime
        .init_local_repo(&body.path, body.create_git_if_missing)
        .map_err(ApiError::internal)?;
    let status = if receipt.status == "refused" {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    Ok((status, Json(receipt)))
}

async fn handle_list_runs(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<RepoQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&q.repo)?;
    let runs = state.runtime.list_runs(&repo).map_err(ApiError::internal)?;
    Ok(Json(serde_json::json!({
        "schema_version": HOST_CONTRACT_SCHEMA_VERSION,
        "runs": runs,
    })))
}

async fn handle_inbox(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<InboxQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repos = if let Some(ref raw_repo) = q.repo {
        vec![state.verify_repo_allowed(raw_repo)?]
    } else {
        state.allowed_repos.clone()
    };
    let inbox = state
        .runtime
        .build_inbox(&repos)
        .map_err(ApiError::internal)?;
    Ok(Json(serde_json::to_value(inbox).unwrap_or_default()))
}

async fn handle_get_run(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
    Query(q): Query<RepoQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&q.repo)?;
    let detail = state
        .runtime
        .get_run_detail(&repo, &run_id)
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found(format!("run `{run_id}` not found")))?;
    Ok(Json(serde_json::to_value(detail).unwrap_or_default()))
}

async fn handle_submit_intent(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(body): Json<SubmitIntentBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    state.verify_bearer(&headers)?;
    let has_orchestration_envelope = body.orchestration_envelope.is_some();
    if let Some(ref envelope) = body.orchestration_envelope {
        envelope.validate().map_err(ApiError::from_routing_error)?;
    }

    // Preserve raw user_prompt verbatim (zero keyword-scraping heuristics).
    let effective_intent = if !body.intent.trim().is_empty() {
        body.intent
    } else if let Some(ref envelope) = body.orchestration_envelope {
        envelope.user_prompt.clone()
    } else {
        return Err(ApiError::bad_request("intent must not be empty"));
    };

    let validated_todo_id = match body.todo_id.as_deref() {
        Some(raw) => Some(validate_decapod_todo_id(raw).map_err(|e| {
            ApiError::from_runtime(RuntimeActionError::from_todo_binding(&e).into())
        })?),
        None => None,
    };

    let preselected_repo = body
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let provider_model = state.runtime.provider().status().model;
    let mut effective_request_mode = body.request_mode;
    let mut effective_todo_id = validated_todo_id;
    let mut estate_decision_opt = None;
    let mut effective_orchestration_envelope = body.orchestration_envelope;

    let (repo, resolved_route, correlation_id, idempotency_key) = if let Some(ref raw_repo) =
        preselected_repo
    {
        let repo = state.verify_repo_allowed(raw_repo)?;
        let repo_routing = load_repo_agent_routing(&repo).map_err(ApiError::from_routing_error)?;
        let resolved_route = if has_orchestration_envelope
            || repo_routing.is_some()
            || !body.unavailable_harnesses.is_empty()
        {
            Some(
                resolve_route_with_failover(
                    repo_routing.as_ref(),
                    effective_orchestration_envelope.as_ref(),
                    body.model.as_deref(),
                    &provider_model,
                    &body.unavailable_harnesses,
                )
                .map_err(ApiError::from_routing_error)?,
            )
        } else {
            None
        };
        let scope_vec = vec![repo.to_string_lossy().to_string()];
        let corr = derive_stable_correlation_id(
            body.correlation_id.as_deref(),
            body.idempotency_key.as_deref(),
            &effective_intent,
            &scope_vec,
        );
        let idem = derive_stable_idempotency_key(
            body.idempotency_key.as_deref(),
            &corr,
            &scope_vec,
            effective_todo_id.as_deref(),
        );
        (repo, resolved_route, corr, idem)
    } else {
        // Estate-level intent routing without a preselected repository (#53).
        let authorized_inventory = state.build_authorized_inventory()?;
        let estate_req = EstateRoutingRequest {
            user_prompt: effective_intent.clone(),
            preselected_repo: None,
            candidate_repo_hints: body.candidate_repos.clone(),
            target_todo_id: effective_todo_id.clone(),
            target_run_id: body.target_run_id.clone(),
            requested_scope_kind: body.scope_kind,
            read_only: body.request_mode == RequestMode::ReadOnly,
            correlation_id: body.correlation_id.clone(),
            idempotency_key: body.idempotency_key.clone(),
            thread_zero_supported: body.thread_zero_supported.unwrap_or(true),
        };
        let mut decision = resolve_estate_routing(
            &estate_req,
            &authorized_inventory,
            effective_orchestration_envelope.as_ref(),
            body.model.as_deref(),
            &provider_model,
            &body.unavailable_harnesses,
        )
        .map_err(ApiError::from_routing_error)?;

        match decision.disposition {
            EstateRoutingDisposition::DeniedUnauthorizedScope => {
                return Err(ApiError::forbidden_with_code(
                    "UNAUTHORIZED_REPO_SCOPE",
                    decision.denial_reason.unwrap_or_else(|| {
                        "requested repository or workstream is outside authorized estate scope"
                            .to_string()
                    }),
                ));
            }
            EstateRoutingDisposition::ClarificationRequired => {
                let question = decision.clarification_question.clone().unwrap_or_else(|| {
                    "Clarification required to select an authorized repository.".to_string()
                });
                let resp = serde_json::json!({
                    "schema_version": CONCISE_LIFECYCLE_SCHEMA_V1,
                    "state": "question",
                    "summary": question,
                    "question": question,
                    "candidate_repos": decision.candidate_repos,
                    "correlation_id": decision.correlation_id,
                    "idempotency_key": decision.idempotency_key,
                    "estate_routing": decision,
                });
                return Ok((StatusCode::OK, Json(resp)));
            }
            EstateRoutingDisposition::ReadOnlyInquiry if decision.resolved_repos.len() > 1 => {
                let recheck = recheck_estate_admission(
                    &mut decision,
                    &authorized_inventory,
                    effective_orchestration_envelope.as_ref(),
                    body.model.as_deref(),
                    &provider_model,
                    &body.unavailable_harnesses,
                )
                .map_err(ApiError::from_routing_error)?;
                let repo_names: Vec<String> = decision
                    .resolved_repos
                    .iter()
                    .map(|r| r.repo_id.clone())
                    .collect();
                let resp = serde_json::json!({
                    "schema_version": CONCISE_LIFECYCLE_SCHEMA_V1,
                    "state": "result",
                    "read_only": true,
                    "summary": format!(
                        "Read-only estate inquiry across {} authorized repositories ({}); no execution or mutations performed.",
                        repo_names.len(),
                        repo_names.join(", ")
                    ),
                    "correlation_id": decision.correlation_id,
                    "idempotency_key": decision.idempotency_key,
                    "admission_recheck": recheck,
                    "estate_routing": decision,
                });
                return Ok((StatusCode::OK, Json(resp)));
            }
            _ => {}
        }

        // Recheck live authorization & route availability immediately before effect.
        let _recheck = recheck_estate_admission(
            &mut decision,
            &authorized_inventory,
            effective_orchestration_envelope.as_ref(),
            body.model.as_deref(),
            &provider_model,
            &body.unavailable_harnesses,
        )
        .map_err(ApiError::from_routing_error)?;

        if decision.disposition == EstateRoutingDisposition::ReadOnlyInquiry {
            effective_request_mode = RequestMode::ReadOnly;
        }
        if effective_todo_id.is_none()
            && let Some(ws) = decision.target_workstreams.first()
            && !ws.todo_id.trim().is_empty()
        {
            effective_todo_id = Some(ws.todo_id.clone());
        }

        let primary_repo_path = decision
            .resolved_repos
            .first()
            .map(|r| PathBuf::from(&r.repo_path))
            .ok_or_else(|| {
                ApiError::forbidden_with_code(
                    "UNAUTHORIZED_REPO_SCOPE",
                    "no authorized target repository resolved",
                )
            })?;
        let canonical_repo = state.verify_repo_allowed(&primary_repo_path.to_string_lossy())?;

        // Attach estate routing context onto orchestration directive so the runtime
        // surfaces Thread 0 / cross-repo / correlation orientation without touching user_prompt.
        if let Some(ref mut env) = effective_orchestration_envelope {
            let estate_note = decision.to_bounded_orientation_text();
            if env.orchestration_directive.trim().is_empty() {
                env.orchestration_directive = format!(
                    "{}\n{estate_note}",
                    OrchestrationEnvelope::default_directive()
                );
            } else {
                env.orchestration_directive =
                    format!("{}\n{estate_note}", env.orchestration_directive.trim());
            }
        }

        let resolved_route = decision.resolved_route.clone();
        let corr = decision.correlation_id.clone();
        let idem = decision.idempotency_key.clone();
        estate_decision_opt = Some(decision);
        (canonical_repo, resolved_route, corr, idem)
    };

    // Idempotent replay check: retries, failover, agent replacement, or cold
    // resume after an interrupted acknowledgement with an explicit
    // idempotency_key return the exact previously accepted result & receipt with
    // zero duplicate execution. Failed/disconnected attempts are never cached.
    if body.idempotency_key.is_some() {
        if let Ok(guard) = state.estate_idempotency.lock()
            && let Some(existing) = guard.get(&idempotency_key)
        {
            if let Some(ref binding) = body.composition_binding
                && let Ok(Some(persisted_receipt)) = state
                    .runtime
                    .event_store()
                    .load_dispatch_receipt(&idempotency_key)
            {
                binding
                    .verify_against(
                        &persisted_receipt.target,
                        persisted_receipt.fallback_applied,
                    )
                    .map_err(ApiError::from_target_mismatch)?;
            }
            let mut replayed = existing.payload.clone();
            if let Some(obj) = replayed.as_object_mut() {
                obj.insert(
                    "idempotent_replay".to_string(),
                    serde_json::Value::Bool(true),
                );
            }
            return Ok((StatusCode::OK, Json(replayed)));
        }
        // Cold-resume persisted DispatchReceipt reconciliation (#58).
        if let Ok(Some(mut persisted_receipt)) = state
            .runtime
            .event_store()
            .load_dispatch_receipt(&idempotency_key)
        {
            if let Some(ref binding) = body.composition_binding {
                binding
                    .verify_against(
                        &persisted_receipt.target,
                        persisted_receipt.fallback_applied,
                    )
                    .map_err(ApiError::from_target_mismatch)?;
            }
            persisted_receipt.replayed = true;
            let reloaded_detail = persisted_receipt
                .target
                .canonical_repo_path
                .as_deref()
                .and_then(|p| {
                    state
                        .runtime
                        .get_run_detail(Path::new(p), &persisted_receipt.run_id)
                        .ok()
                        .flatten()
                });
            let mut replayed = serde_json::json!({
                "schema_version": CONCISE_LIFECYCLE_SCHEMA_V1,
                "run_id": persisted_receipt.run_id,
                "state": reloaded_detail
                    .as_ref()
                    .and_then(|d| d.concise_lifecycle.as_ref().map(|c| c.state.as_str()))
                    .unwrap_or("ack"),
                "correlation_id": persisted_receipt.correlation_id,
                "idempotency_key": persisted_receipt.idempotency_key,
                "idempotent_replay": true,
                "active_target": persisted_receipt.target,
                "dispatch_receipt": persisted_receipt,
            });
            if let Some(detail) = reloaded_detail
                && let Some(obj) = replayed.as_object_mut()
            {
                obj.insert(
                    "run_detail".to_string(),
                    serde_json::to_value(detail).unwrap_or_default(),
                );
            }
            return Ok((StatusCode::OK, Json(replayed)));
        }
    }

    let effective_model = body
        .model
        .clone()
        .or_else(|| resolved_route.as_ref().map(|r| r.selected.model.clone()));
    let provider_status = state.runtime.provider().status();
    let effective_harness = body
        .harness
        .clone()
        .or_else(|| resolved_route.as_ref().map(|r| r.selected.harness.clone()))
        .or_else(|| Some(provider_status.provider_name.to_ascii_lowercase()));
    let effective_model_for_target = effective_model
        .clone()
        .or_else(|| Some(provider_status.model.clone()));
    let effective_account = body
        .account
        .clone()
        .filter(|a| !a.trim().is_empty())
        .or_else(|| {
            resolved_route
                .as_ref()
                .and_then(|r| r.selected.account.clone())
        });
    let fallback_applied = resolved_route.as_ref().is_some_and(|r| r.failed_over);

    // Launch-time harness/model/account binding re-check (#88): fail closed with
    // zero dispatch when an explicit harness, account, or expected binding is
    // requested and cannot be verified live.
    let mut launch_binding = None;
    let should_verify_launch = body.harness.is_some()
        || body.account.is_some()
        || body.expected_binding.is_some()
        || !body.available_accounts.is_empty();
    if should_verify_launch {
        let mut declared_accounts = BTreeMap::new();
        for (raw_h, accts) in &body.available_accounts {
            let Some(h) = CanonicalHarness::parse(raw_h) else {
                return Err(ApiError::bad_request_with_code(
                    "UNSUPPORTED_HARNESS",
                    format!("unsupported harness `{raw_h}` in available_accounts"),
                ));
            };
            let mut clean = Vec::new();
            for raw_a in accts {
                clean.push(validate_account_label(raw_a).map_err(ApiError::from_routing_error)?);
            }
            declared_accounts.insert(
                h,
                HarnessAccountListing {
                    available_accounts: clean,
                    selected_account: None,
                },
            );
        }
        let active_session_binding = body.target_run_id.as_deref().and_then(|rid| {
            state
                .runtime
                .get_run_detail(&repo, rid)
                .ok()
                .flatten()
                .and_then(|d| {
                    d.orchestration_route.map(|r| {
                        if let Some(b) = r.launch_binding {
                            let mut route = HarnessRoute::new(b.harness, b.model);
                            route.account = b.account;
                            route
                        } else {
                            r.selected
                        }
                    })
                })
        });
        let mut disc_opts = HarnessDiscoveryOptions::passive_from_env();
        disc_opts.declared_accounts = declared_accounts;
        disc_opts.pincher_configured_model = Some(provider_status.model.clone());
        let discovery = discover_local_harnesses(&disc_opts);
        let repo_routing_live =
            load_repo_agent_routing(&repo).map_err(ApiError::from_routing_error)?;
        let check = verify_launch_binding(
            &LaunchSelectionRequest {
                repo_routing: repo_routing_live,
                explicit_harness: body.harness.clone(),
                explicit_model: body.model.clone(),
                explicit_account: body.account.clone(),
                required_egress_scope: body.egress_scope,
                pincher_provider_egress: Some(provider_status.egress_scope),
                pincher_configured_model: Some(provider_status.model.clone()),
                expected_binding_fingerprint: body.expected_binding.clone(),
                expected_route: None,
                active_session_binding,
            },
            &discovery,
        );
        if !check.allowed {
            let denial = check.denial.unwrap_or(LaunchBindingDenial {
                code: LaunchBindingDenialCode::AccountUnavailable,
                message: "launch binding verification denied".to_string(),
                mismatched_fields: Vec::new(),
            });
            return Err(ApiError::from_launch_denial(denial));
        }
        launch_binding = check.binding;
    }

    // Composition target binding guard (#58, #88): fail closed before execution if
    // the prompt was composed for a different repo, worktree, agent, harness,
    // model, account, todo, or run. Preserves the draft with zero silent retargeting.
    if let Some(ref binding) = body.composition_binding {
        let existing_wt = body.target_run_id.as_deref().and_then(|rid| {
            state
                .runtime
                .get_run_detail(&repo, rid)
                .ok()
                .flatten()
                .and_then(|d| d.summary.worktree_path)
        });
        let candidate_target = DispatchTargetIdentity::selected(
            &repo,
            None,
            existing_wt,
            None,
            body.agent_id.clone(),
            effective_harness.clone(),
            effective_model_for_target.clone(),
            effective_todo_id.clone(),
            body.target_run_id.clone(),
            effective_request_mode,
            body.path_scope.clone(),
        )
        .with_account(effective_account.clone());
        binding
            .verify_against(&candidate_target, fallback_applied)
            .map_err(ApiError::from_target_mismatch)?;
    }
    let draft_id_for_receipt = body
        .composition_binding
        .as_ref()
        .and_then(|b| b.draft_id.clone());

    let opts = StartIntentOptions {
        repo_path: repo.clone(),
        intent: effective_intent,
        agent_id: body.agent_id,
        auto_init_local: body.auto_init_local,
        max_turns: 24,
        run_project_tests: body.run_project_tests,
        request_mode: effective_request_mode,
        selection_context: body.selection_context,
        comparison_context: body.comparison_context,
        plan_approved: body.plan_approved,
        model: effective_model,
        account: effective_account,
        reasoning_effort: body.reasoning_effort,
        required_egress_scope: body.egress_scope,
        expected_base: body.expected_base,
        path_scope: body.path_scope,
        intent_confirmed: body.intent_confirmed,
        todo_id: effective_todo_id.clone(),
        cross_repo_preconditions: body.cross_repo_preconditions,
        resource_budget_cap: body.resource_budget_cap,
        tool_discovery_policy: None,
        orchestration_envelope: effective_orchestration_envelope,
        resolved_route: resolved_route.clone(),
        launch_binding,
    };
    let mut detail = if body.synchronous {
        state
            .runtime
            .run_intent(opts)
            .await
            .map_err(ApiError::from_runtime)?
    } else {
        state
            .runtime
            .start_intent_background(opts)
            .await
            .map_err(ApiError::from_runtime)?
    };
    let lifecycle = ConciseLifecycleResponse::from_run_detail(
        &detail,
        resolved_route
            .as_ref()
            .or(detail.orchestration_route.as_ref()),
    );
    detail.concise_lifecycle = Some(lifecycle.clone());
    if let Some(ref posture) = lifecycle.usage_posture {
        detail.usage_posture = Some(posture.clone());
    }
    let live_wt_exists = detail
        .summary
        .worktree_path
        .as_deref()
        .map(|p| Path::new(p).exists());
    let active_target = DispatchTargetIdentity::from_run_detail(
        &detail,
        live_wt_exists,
        resolved_route
            .as_ref()
            .or(detail.orchestration_route.as_ref()),
    );
    detail.summary.active_target = Some(active_target.clone());
    let dispatch_receipt = DispatchReceipt::new_verified(
        correlation_id.clone(),
        idempotency_key.clone(),
        draft_id_for_receipt,
        detail.summary.run_id.clone(),
        detail.summary.todo_id.clone().or(effective_todo_id.clone()),
        active_target.clone(),
        detail.summary.state != crate::host_contract::HostRunState::Failed,
        false,
        fallback_applied,
    );

    let final_payload = if has_orchestration_envelope || estate_decision_opt.is_some() {
        let mut resp = serde_json::json!({
            "schema_version": lifecycle.schema_version,
            "run_id": lifecycle.run_id,
            "state": lifecycle.state,
            "summary": lifecycle.summary,
            "correlation_id": correlation_id,
            "idempotency_key": idempotency_key,
            "effective_route": lifecycle.effective_route,
            "route_resolution": lifecycle.route_resolution,
            "usage_posture": lifecycle.usage_posture,
            "active_target": active_target,
            "dispatch_receipt": dispatch_receipt,
            "lifecycle": lifecycle,
            "run_detail": detail,
        });
        if let Some(q) = lifecycle.question
            && let Some(obj) = resp.as_object_mut()
        {
            obj.insert("question".to_string(), serde_json::Value::String(q));
        }
        if let Some(ref estate) = estate_decision_opt
            && let Some(obj) = resp.as_object_mut()
        {
            obj.insert(
                "estate_routing".to_string(),
                serde_json::to_value(estate).unwrap_or_default(),
            );
            if let Some(ref thread) = estate.orchestration_thread {
                obj.insert(
                    "orchestration_thread".to_string(),
                    serde_json::Value::String(thread.clone()),
                );
            }
        }
        resp
    } else {
        let mut payload = serde_json::to_value(&detail).unwrap_or_default();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "run_id".to_string(),
                serde_json::Value::String(lifecycle.run_id.clone()),
            );
            obj.insert(
                "state".to_string(),
                serde_json::Value::String(lifecycle.state.as_str().to_string()),
            );
            obj.insert(
                "lifecycle_summary".to_string(),
                serde_json::Value::String(lifecycle.summary.clone()),
            );
            obj.insert(
                "correlation_id".to_string(),
                serde_json::Value::String(correlation_id.clone()),
            );
            obj.insert(
                "idempotency_key".to_string(),
                serde_json::Value::String(idempotency_key.clone()),
            );
            obj.insert(
                "active_target".to_string(),
                serde_json::to_value(&active_target).unwrap_or_default(),
            );
            obj.insert(
                "dispatch_receipt".to_string(),
                serde_json::to_value(&dispatch_receipt).unwrap_or_default(),
            );
            if let Some(q) = lifecycle.question {
                obj.insert("question".to_string(), serde_json::Value::String(q));
            }
        }
        payload
    };

    // Record idempotent dispatch & persist independent DispatchReceipt ONLY when
    // the run did not fail due to provider/route outage.
    if detail.summary.state != crate::host_contract::HostRunState::Failed {
        let _ = state
            .runtime
            .event_store()
            .save_dispatch_receipt(&dispatch_receipt);
        if body.idempotency_key.is_some()
            && let Ok(mut guard) = state.estate_idempotency.lock()
        {
            guard.record(EstateDispatchRecord {
                correlation_id,
                idempotency_key,
                run_id: detail.summary.run_id.clone(),
                repo_path: repo.to_string_lossy().to_string(),
                todo_id: detail.summary.todo_id.clone().or(effective_todo_id),
                orchestration_thread: estate_decision_opt
                    .as_ref()
                    .and_then(|d| d.orchestration_thread.clone()),
                payload: final_payload.clone(),
            });
        }
    }

    Ok((StatusCode::CREATED, Json(final_payload)))
}

async fn handle_explain(
    state: State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(mut body): Json<SubmitIntentBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    body.request_mode = RequestMode::ReadOnly;
    handle_submit_intent(state, headers, Json(body)).await
}

async fn handle_decision(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
    Json(body): Json<DecisionBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&body.repo)?;
    let actor = body.actor.as_deref().unwrap_or("human");
    let opts = ApplyDecisionOptions {
        request_id: body.request_id,
        subject_rev: body.subject_rev,
        session_id: body.session_id,
        work_unit_id: body.work_unit_id,
        intent_id: body.intent_id,
        external_decision_id: body.external_decision_id,
        evidence: body.evidence,
        policy_receipt_envelope: body.policy_receipt_envelope,
    };
    let detail = state
        .runtime
        .apply_decision_with_options(
            &repo,
            &run_id,
            &body.decision_id,
            &body.action,
            body.comment,
            actor,
            opts,
        )
        .await
        .map_err(ApiError::from_runtime)?;
    Ok(Json(serde_json::to_value(detail).unwrap_or_default()))
}

async fn handle_handoff(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
    Json(body): Json<HandoffBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&body.repo)?;
    let opts = ApplyHandoffOptions {
        handoff_id: body.handoff_id,
        comment: body.comment,
        actor: body.actor,
        request_id: body.request_id,
        subject_rev: body.subject_rev,
        session_id: body.session_id,
        work_unit_id: body.work_unit_id,
        intent_id: body.intent_id,
    };
    let detail = state
        .runtime
        .apply_handoff(&repo, &run_id, &body.action, opts)
        .map_err(ApiError::from_runtime)?;
    Ok(Json(serde_json::to_value(detail).unwrap_or_default()))
}

async fn handle_pause(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
    Json(body): Json<PauseBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&body.repo)?;
    let detail = state
        .runtime
        .pause_run(&repo, &run_id, body.request_id, body.subject_rev)
        .map_err(ApiError::from_runtime)?;
    Ok(Json(serde_json::to_value(detail).unwrap_or_default()))
}

async fn handle_message(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
    Json(body): Json<MessageBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&body.repo)?;

    // Idempotent replay across interrupted acks / cold resume (#58).
    if let Some(ref idem_key) = body.idempotency_key
        && let Ok(Some(mut persisted_receipt)) =
            state.runtime.event_store().load_dispatch_receipt(idem_key)
    {
        if let Some(ref binding) = body.composition_binding {
            binding
                .verify_against(
                    &persisted_receipt.target,
                    persisted_receipt.fallback_applied,
                )
                .map_err(ApiError::from_target_mismatch)?;
        }
        persisted_receipt.replayed = true;
        let mut resp = state
            .runtime
            .get_run_detail(&repo, &run_id)
            .map_err(ApiError::internal)?
            .and_then(|d| serde_json::to_value(d).ok())
            .unwrap_or_else(|| serde_json::json!({ "run_id": run_id }));
        if let Some(obj) = resp.as_object_mut() {
            obj.insert(
                "idempotent_replay".to_string(),
                serde_json::Value::Bool(true),
            );
            obj.insert(
                "active_target".to_string(),
                serde_json::to_value(&persisted_receipt.target).unwrap_or_default(),
            );
            obj.insert(
                "dispatch_receipt".to_string(),
                serde_json::to_value(&persisted_receipt).unwrap_or_default(),
            );
        }
        return Ok(Json(resp));
    }

    // Verify composition target binding against live reconciled run state (#58).
    if let Some(ref binding) = body.composition_binding {
        let existing = state
            .runtime
            .get_run_detail(&repo, &run_id)
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::not_found(format!("run `{run_id}` not found")))?;
        let live_wt_exists = existing
            .summary
            .worktree_path
            .as_deref()
            .map(|p| Path::new(p).exists());
        let live_target = DispatchTargetIdentity::from_run_detail(
            &existing,
            live_wt_exists,
            existing.orchestration_route.as_ref(),
        );
        binding
            .verify_against(&live_target, false)
            .map_err(ApiError::from_target_mismatch)?;
    }

    let mut detail = state
        .runtime
        .send_message_with_comparison(
            &repo,
            &run_id,
            &body.message,
            body.request_mode,
            body.selection_context,
            body.comparison_context,
        )
        .await
        .map_err(ApiError::from_runtime)?;
    let live_wt_exists = detail
        .summary
        .worktree_path
        .as_deref()
        .map(|p| Path::new(p).exists());
    let active_target = DispatchTargetIdentity::from_run_detail(
        &detail,
        live_wt_exists,
        detail.orchestration_route.as_ref(),
    );
    detail.summary.active_target = Some(active_target.clone());

    let mut resp = serde_json::to_value(&detail).unwrap_or_default();
    if let Some(obj) = resp.as_object_mut() {
        obj.insert(
            "active_target".to_string(),
            serde_json::to_value(&active_target).unwrap_or_default(),
        );
        if let Some(ref idem_key) = body.idempotency_key {
            let receipt = DispatchReceipt::new_verified(
                format!("msg_{run_id}"),
                idem_key.clone(),
                body.composition_binding
                    .as_ref()
                    .and_then(|b| b.draft_id.clone()),
                detail.summary.run_id.clone(),
                detail.summary.todo_id.clone(),
                active_target,
                true,
                false,
                false,
            );
            let _ = state.runtime.event_store().save_dispatch_receipt(&receipt);
            obj.insert(
                "dispatch_receipt".to_string(),
                serde_json::to_value(&receipt).unwrap_or_default(),
            );
        }
    }
    Ok(Json(resp))
}

async fn handle_cancel(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
    Json(body): Json<RepoBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&body.repo)?;
    let detail = state
        .runtime
        .cancel_run(&repo, &run_id)
        .map_err(ApiError::from_runtime)?;
    Ok(Json(serde_json::to_value(detail).unwrap_or_default()))
}

async fn handle_resume(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
    Json(body): Json<ResumeBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&body.repo)?;

    if let Some(ref binding) = body.composition_binding {
        let existing = state
            .runtime
            .get_run_detail(&repo, &run_id)
            .map_err(ApiError::internal)?
            .ok_or_else(|| ApiError::not_found(format!("run `{run_id}` not found")))?;
        let live_wt_exists = existing
            .summary
            .worktree_path
            .as_deref()
            .map(|p| Path::new(p).exists());
        let live_target = DispatchTargetIdentity::from_run_detail(
            &existing,
            live_wt_exists,
            existing.orchestration_route.as_ref(),
        );
        binding
            .verify_against(&live_target, false)
            .map_err(ApiError::from_target_mismatch)?;
    }

    let mut detail = state
        .runtime
        .resume_run_with_options(
            &repo,
            &run_id,
            body.message.as_deref(),
            body.request_mode,
            body.selection_context,
        )
        .await
        .map_err(ApiError::from_runtime)?;
    let live_wt_exists = detail
        .summary
        .worktree_path
        .as_deref()
        .map(|p| Path::new(p).exists());
    let active_target = DispatchTargetIdentity::from_run_detail(
        &detail,
        live_wt_exists,
        detail.orchestration_route.as_ref(),
    );
    detail.summary.active_target = Some(active_target.clone());
    let mut resp = serde_json::to_value(&detail).unwrap_or_default();
    if let Some(obj) = resp.as_object_mut() {
        obj.insert(
            "active_target".to_string(),
            serde_json::to_value(&active_target).unwrap_or_default(),
        );
    }
    Ok(Json(resp))
}

async fn handle_events_sse(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&q.repo)?;

    // Subscribe BEFORE reading history so we never drop an event between replay & live stream.
    let rx = state.runtime.subscribe_events();
    let mut historical: Vec<HostEvent> = Vec::new();
    if let Some(ref run_id) = q.run_id {
        historical = state
            .runtime
            .read_events(&repo, run_id, q.after_seq)
            .map_err(ApiError::internal)?;
    } else if let Ok(run_ids) = state.runtime.event_store().list_run_ids(&repo) {
        for run_id in run_ids {
            if let Ok(mut evs) = state.runtime.read_events(&repo, &run_id, q.after_seq) {
                historical.append(&mut evs);
            }
        }
        historical.sort_by_key(|e| (e.source_timestamp, e.sequence));
    }

    let last_replayed_seq = historical
        .iter()
        .map(|e| e.sequence)
        .max()
        .unwrap_or(q.after_seq.unwrap_or(0));
    let filter_run_id = q.run_id.clone();

    let history_stream = futures_util::stream::iter(historical.into_iter().map(event_to_sse));
    let live_stream = BroadcastStream::new(rx).filter_map(move |item| {
        let ev = item.ok()?;
        if let Some(ref target_run) = filter_run_id
            && &ev.run_id != target_run
        {
            return None;
        }
        if ev.sequence > 0 && ev.sequence <= last_replayed_seq {
            return None;
        }
        Some(event_to_sse(ev))
    });

    let combined = history_stream.chain(live_stream);
    Ok(Sse::new(combined).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

fn event_to_sse(event: HostEvent) -> Result<SseEvent, Infallible> {
    let data = serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_string());
    Ok(SseEvent::default()
        .id(event.event_id)
        .event(event.event_type)
        .data(data))
}
