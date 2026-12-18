//! Authenticated local HTTP + SSE runtime server (`pincher serve`).
//!
//! Security boundaries:
//! - Binds loopback addresses (`127.0.0.1` / `[::1]`) by default.
//! - Requires `Authorization: Bearer <token>` verified in constant time on
//!   EVERY endpoint (token read via stdin, never argv).
//! - Enforces canonical repository allowlist when `--allowed-repo` is supplied.
//! - NEVER returns API keys or bearer tokens in any response or error payload.

use crate::governed_run::{CrossRepoPrecondition, ResourceBudgetCap};
use crate::host_contract::{
    ComparisonContext, EgressScope, HOST_CONTRACT_SCHEMA_VERSION, HostEvent, InitRepoReceipt,
    ModelCatalogSnapshot, RequestMode, SelectionContext, redact_secrets,
};
use crate::kernel_adapter::{CloudDecisionEvidence, validate_decapod_todo_id};
use crate::orchestration::{
    CANONICAL_HARNESS_IDS, ConciseLifecycleResponse, OrchestrationEnvelope, RoutingConfigError,
    canonical_available_harnesses, load_repo_agent_routing, resolve_route_with_failover,
};
use crate::provider::{
    OpenAiCompatibleProvider, ProviderStatus, ProviderUpdateRequest, SecretString,
};
use crate::runtime::{
    ApplyDecisionOptions, ApplyHandoffOptions, PincherRuntime, RuntimeActionError,
    RuntimeActionErrorKind, StartIntentOptions,
};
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
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;

#[derive(Clone)]
pub struct ServerState {
    runtime: PincherRuntime,
    live_provider: Option<Arc<OpenAiCompatibleProvider>>,
    auth_token: SecretString,
    allowed_repos: Vec<PathBuf>,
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
            runtime,
            live_provider,
            auth_token,
            allowed_repos: canonical_allowed,
        }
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
}

impl ApiError {
    fn unauthorized(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            code: None,
            message: msg.into(),
        }
    }

    fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            code: None,
            message: msg.into(),
        }
    }

    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: None,
            message: msg.into(),
        }
    }

    fn bad_request_with_code(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: Some(code.into()),
            message: msg.into(),
        }
    }

    fn service_unavailable_with_code(code: impl Into<String>, msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            code: Some(code.into()),
            message: msg.into(),
        }
    }

    fn from_routing_error(err: RoutingConfigError) -> Self {
        match err {
            RoutingConfigError::AllRoutesUnavailable { .. } => {
                Self::service_unavailable_with_code("ALL_ROUTES_UNAVAILABLE", err.to_string())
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
        }
    }

    fn internal(err: anyhow::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: None,
            message: redact_secrets(&err.to_string()),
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
    repo: String,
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
    Query(q): Query<RepoQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&q.repo)?;
    let repo_routing = load_repo_agent_routing(&repo).map_err(ApiError::from_routing_error)?;
    let fallback_chain = repo_routing
        .as_ref()
        .map(|r| r.fallback_chain())
        .unwrap_or_default();
    Ok(Json(serde_json::json!({
        "schema_version": crate::orchestration::ORCHESTRATION_ENVELOPE_SCHEMA_V1,
        "repo": repo.to_string_lossy(),
        "canonical_harnesses": CANONICAL_HARNESS_IDS,
        "available_harnesses": canonical_available_harnesses(),
        "routing": repo_routing,
        "fallback_chain": fallback_chain,
    })))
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
    let repo = state.verify_repo_allowed(&body.repo)?;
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

    let repo_routing = load_repo_agent_routing(&repo).map_err(ApiError::from_routing_error)?;
    let resolved_route = if has_orchestration_envelope
        || repo_routing.is_some()
        || !body.unavailable_harnesses.is_empty()
    {
        let provider_model = state.runtime.provider().status().model;
        Some(
            resolve_route_with_failover(
                repo_routing.as_ref(),
                body.orchestration_envelope.as_ref(),
                body.model.as_deref(),
                &provider_model,
                &body.unavailable_harnesses,
            )
            .map_err(ApiError::from_routing_error)?,
        )
    } else {
        None
    };

    let effective_model = body
        .model
        .clone()
        .or_else(|| resolved_route.as_ref().map(|r| r.selected.model.clone()));

    let validated_todo_id = match body.todo_id.as_deref() {
        Some(raw) => Some(validate_decapod_todo_id(raw).map_err(|e| {
            ApiError::from_runtime(RuntimeActionError::from_todo_binding(&e).into())
        })?),
        None => None,
    };
    let opts = StartIntentOptions {
        repo_path: repo,
        intent: effective_intent,
        agent_id: body.agent_id,
        auto_init_local: body.auto_init_local,
        max_turns: 24,
        run_project_tests: body.run_project_tests,
        request_mode: body.request_mode,
        selection_context: body.selection_context,
        comparison_context: body.comparison_context,
        plan_approved: body.plan_approved,
        model: effective_model,
        reasoning_effort: body.reasoning_effort,
        required_egress_scope: body.egress_scope,
        expected_base: body.expected_base,
        path_scope: body.path_scope,
        intent_confirmed: body.intent_confirmed,
        todo_id: validated_todo_id,
        cross_repo_preconditions: body.cross_repo_preconditions,
        resource_budget_cap: body.resource_budget_cap,
        tool_discovery_policy: None,
        orchestration_envelope: body.orchestration_envelope,
        resolved_route: resolved_route.clone(),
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

    if has_orchestration_envelope {
        let mut resp = serde_json::json!({
            "schema_version": lifecycle.schema_version,
            "run_id": lifecycle.run_id,
            "state": lifecycle.state,
            "summary": lifecycle.summary,
            "effective_route": lifecycle.effective_route,
            "route_resolution": lifecycle.route_resolution,
            "usage_posture": lifecycle.usage_posture,
            "lifecycle": lifecycle,
            "run_detail": detail,
        });
        if let Some(q) = lifecycle.question
            && let Some(obj) = resp.as_object_mut()
        {
            obj.insert("question".to_string(), serde_json::Value::String(q));
        }
        return Ok((StatusCode::CREATED, Json(resp)));
    }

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
        if let Some(q) = lifecycle.question {
            obj.insert("question".to_string(), serde_json::Value::String(q));
        }
    }
    Ok((StatusCode::CREATED, Json(payload)))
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
    let detail = state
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
    Ok(Json(serde_json::to_value(detail).unwrap_or_default()))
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
    let detail = state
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
    Ok(Json(serde_json::to_value(detail).unwrap_or_default()))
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
