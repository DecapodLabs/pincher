//! Intelligence-first primary orchestrator routing, `.decapod/config.toml`
//! `[agent.routing]` parsing, automatic `primary -> secondary -> tertiary`
//! failover, usage/budget steering posture, and concise `ack -> question -> result`
//! lifecycle responses (`darkmatter.orchestration_envelope.v1`, #51).
//!
//! Architectural invariant: **zero keyword-scraping heuristics**. Raw spoken or
//! typed `user_prompt` prose is preserved untouched and delivered alongside the
//! structured routing table, canonical harness catalog, ordered recent intent
//! ledger, and usage/budget posture so inference itself decides whether to
//! absorb, delegate, reroute, or spawn an isolated Decapod todo + worktree.

use crate::host_contract::{
    DispatchTargetIdentity, EgressScope, HostFreshness, HostRunState, RunDetail, redact_secrets,
    repo_cache_hash,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const ORCHESTRATION_ENVELOPE_SCHEMA_V1: &str = "darkmatter.orchestration_envelope.v1";
pub const CONCISE_LIFECYCLE_SCHEMA_V1: &str = "darkmatter.lifecycle_card.v1";
pub const ESTATE_ROUTING_SCHEMA_V1: &str = "darkmatter.estate_routing.v1";
pub const HARNESS_DISCOVERY_SCHEMA_V1: &str = "pincher.harness_discovery.v1";
pub const LAUNCH_BINDING_SCHEMA_V1: &str = "pincher.launch_binding.v1";
pub const THREAD_ZERO_ID: &str = "thread_0";
pub const MAX_ESTATE_IDEMPOTENCY_ENTRIES: usize = 512;

/// Canonical harness lineup supported across Darkmatter, Amnion, and Pincher.
///
/// Deliberately excludes non-canonical bloat harnesses (e.g. opencode/pi/amp).
pub const CANONICAL_HARNESS_IDS: [&str; 4] = ["antigravity", "claude", "codex", "pincher"];

/// Canonical agent harness identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonicalHarness {
    Antigravity,
    Claude,
    Codex,
    /// Pincher direct runtime routing to NVIDIA NIM and free open-source endpoints.
    Pincher,
}

impl CanonicalHarness {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "antigravity" => Some(Self::Antigravity),
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "pincher" => Some(Self::Pincher),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pincher => "pincher",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Antigravity => "Antigravity",
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Pincher => "Pincher (NVIDIA NIM / Open-Source)",
        }
    }

    pub const fn default_models(self) -> &'static [&'static str] {
        match self {
            Self::Antigravity => &["latest"],
            Self::Claude => &["latest"],
            Self::Codex => &["latest"],
            Self::Pincher => &[
                "nvidia/nemotron-3-ultra-550b-a55b",
                "mistralai/mistral-large-4-1t-a52b",
                "qwen/qwen4-35b-a3b",
            ],
        }
    }

    pub const fn all() -> [Self; 4] {
        [Self::Antigravity, Self::Claude, Self::Codex, Self::Pincher]
    }

    pub const fn executable_name(self) -> Option<&'static str> {
        match self {
            Self::Antigravity => Some("agy"),
            Self::Claude => Some("claude"),
            Self::Codex => Some("codex"),
            Self::Pincher => None,
        }
    }

    /// Supported model identifiers accepted for explicit selection on this harness.
    pub const fn supported_models(self) -> &'static [&'static str] {
        match self {
            Self::Antigravity => &[
                "latest",
                "gemini-2.5-pro",
                "gemini-2.5-flash",
                "gemini-3-pro",
                "gemini-3-flash",
            ],
            Self::Claude => &[
                "latest",
                "claude-sonnet-4-5",
                "claude-opus-4-1",
                "claude-sonnet-4",
                "claude-haiku-4-5",
            ],
            Self::Codex => &[
                "latest",
                "gpt-5",
                "gpt-5-codex",
                "gpt-5.2-codex",
                "gpt-5.3-codex",
                "gpt-5.4",
                "o3",
                "o4-mini",
            ],
            Self::Pincher => &[
                "nvidia/nemotron-3-ultra-550b-a55b",
                "mistralai/mistral-large-4-1t-a52b",
                "qwen/qwen4-35b-a3b",
                "meta/llama-3.3-70b-instruct",
                "gpt-4.1",
                "anthropic/claude-sonnet-4",
                "llama3.2",
                "qwen2.5-coder",
            ],
        }
    }

    /// Returns true if `model` is supported by this harness's declared capability set.
    pub fn supports_model(self, model: &str) -> bool {
        let trimmed = model.trim();
        !trimmed.is_empty() && self.supported_models().contains(&trimmed)
    }

    /// Returns true if `model` is supported by either canonical capabilities or an
    /// explicit extra supported model list (for example, an active local Pincher provider).
    pub fn supports_model_with_extras(self, model: &str, extra_supported: &[String]) -> bool {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return false;
        }
        self.supports_model(trimmed) || extra_supported.iter().any(|m| m.trim() == trimmed)
    }

    /// External harnesses invoke hosted remote services; only Pincher supports
    /// strict `local_only` execution (e.g. loopback Ollama / local endpoints).
    pub const fn supports_local_only_egress(self) -> bool {
        matches!(self, Self::Pincher)
    }

    /// Locate an external CLI without starting it, reading credentials or
    /// treating a relative PATH entry as an installed program.
    pub fn executable(self) -> Option<PathBuf> {
        self.executable_in_path(std::env::var_os("PATH").as_deref())
    }

    /// Pure offline PATH scan using an explicit `PATH` value (absolute entries only).
    pub fn executable_in_path(self, path_env: Option<&OsStr>) -> Option<PathBuf> {
        let name = self.executable_name()?;
        std::env::split_paths(path_env?)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
            .find(|path| {
                let Ok(meta) = path.metadata() else {
                    return false;
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o111 == 0 {
                        return false;
                    }
                }
                meta.is_file()
            })
    }
}

pub fn is_canonical_harness(id: &str) -> bool {
    CanonicalHarness::parse(id).is_some()
}

pub fn canonical_available_harnesses() -> Vec<AvailableHarness> {
    CanonicalHarness::all()
        .into_iter()
        .map(|h| {
            let available = h == CanonicalHarness::Pincher || h.executable().is_some();
            AvailableHarness {
                id: h.as_str().to_string(),
                label: h.label().to_string(),
                models: h
                    .default_models()
                    .iter()
                    .map(|m| (*m).to_string())
                    .collect(),
                available,
                unavailable_reason: (!available).then(|| "CLI not found on PATH".into()),
                quota_remaining_pct: None,
            }
        })
        .collect()
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RoutingConfigError {
    #[error("failed to read `.decapod/config.toml`: {0}")]
    Io(String),
    #[error("failed to parse `.decapod/config.toml`: {0}")]
    TomlParse(String),
    #[error("invalid `[agent.routing]` configuration: {0}")]
    InvalidRouting(String),
    #[error(
        "unsupported harness `{harness}` (canonical lineup: antigravity, claude, codex, pincher)"
    )]
    UnsupportedHarness { harness: String },
    #[error("invalid orchestration envelope: {0}")]
    InvalidEnvelope(String),
    #[error("all configured harness routes are unavailable ({} attempts)", attempts.len())]
    AllRoutesUnavailable { attempts: Vec<RouteFailoverAttempt> },
    #[error("unauthorized repository scope `{repo}`: {reason}")]
    UnauthorizedScope { repo: String, reason: String },
    #[error("estate cross-workstream orchestration (Thread 0) is unsupported: {reason}")]
    ThreadZeroUnsupported { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptSource {
    #[default]
    Text,
    Voice,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestratorPolicy {
    #[default]
    PrimaryFirst,
    ExplicitOnly,
}

impl OrchestratorPolicy {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "primary_first" => Some(Self::PrimaryFirst),
            "explicit_only" => Some(Self::ExplicitOnly),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PrimaryFirst => "primary_first",
            Self::ExplicitOnly => "explicit_only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteSource {
    RepoConfig,
    LocalOverride,
    ExplicitRequest,
    #[default]
    Default,
}

impl RouteSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RepoConfig => "repo_config",
            Self::LocalOverride => "local_override",
            Self::ExplicitRequest => "explicit_request",
            Self::Default => "default",
        }
    }
}

/// Validate a non-secret account label for explicit route selection (#88).
///
/// Rejects empty values, control/whitespace characters, overlong strings, and
/// credential/raw-session shaped values so secrets never enter route config,
/// CLI output, or persisted evidence.
pub fn validate_account_label(raw: &str) -> Result<String, RoutingConfigError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(RoutingConfigError::InvalidRouting(
            "account selection must be a non-empty non-secret label (1..=64 ASCII chars)"
                .to_string(),
        ));
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'@' | b':' | b'/'))
    {
        return Err(RoutingConfigError::InvalidRouting(
            "account selection contains disallowed characters; use a short non-secret label"
                .to_string(),
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let looks_secret = lower.starts_with("sk-")
        || lower.starts_with("nvapi-")
        || lower.starts_with("ghp_")
        || lower.starts_with("gho_")
        || lower.starts_with("ghu_")
        || lower.starts_with("github_pat_")
        || lower.starts_with("glpat-")
        || lower.starts_with("xoxb-")
        || lower.starts_with("xoxp-")
        || lower.starts_with("aiza")
        || trimmed.starts_with("eyJ")
        || lower.starts_with("bearer")
        || lower.contains("api_key")
        || lower.contains("apikey")
        || lower.contains("password")
        || lower.contains("secret")
        || lower.contains("session_token")
        || lower.contains("access_token")
        || lower.contains("refresh_token")
        || lower.contains("cookie")
        || redact_secrets(trimmed) != trimmed;
    if looks_secret {
        return Err(RoutingConfigError::InvalidRouting(
            "account selection must be a non-secret account label, never a credential value or raw session token"
                .to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HarnessRoute {
    pub harness: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl HarnessRoute {
    pub fn new(harness: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            harness: harness.into().trim().to_ascii_lowercase(),
            model: model.into().trim().to_string(),
            account: None,
        }
    }

    pub fn with_account(mut self, account: impl Into<String>) -> Self {
        let trimmed = account.into().trim().to_string();
        self.account = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    pub fn validate(&self) -> Result<CanonicalHarness, RoutingConfigError> {
        let Some(canonical) = CanonicalHarness::parse(&self.harness) else {
            return Err(RoutingConfigError::UnsupportedHarness {
                harness: self.harness.clone(),
            });
        };
        if self.model.trim().is_empty() {
            return Err(RoutingConfigError::InvalidRouting(format!(
                "route for harness `{}` requires a non-empty `model`",
                canonical.as_str()
            )));
        }
        if let Some(ref account) = self.account {
            validate_account_label(account)?;
        }
        Ok(canonical)
    }

    pub fn normalized(&self) -> Self {
        Self {
            harness: self.harness.trim().to_ascii_lowercase(),
            model: self.model.trim().to_string(),
            account: self
                .account
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        }
    }
}

/// Repository-declared `[agent.routing]` section from `<repoRoot>/.decapod/config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentRoutingConfig {
    #[serde(default)]
    pub orchestrator_policy: OrchestratorPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<HarnessRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secondary: Option<HarnessRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tertiary: Option<HarnessRoute>,
}

impl AgentRoutingConfig {
    /// Ordered failover chain `[primary, secondary, tertiary]`, omitting unset slots.
    pub fn fallback_chain(&self) -> Vec<HarnessRoute> {
        let mut chain = Vec::new();
        for route in [&self.primary, &self.secondary, &self.tertiary]
            .into_iter()
            .flatten()
        {
            chain.push(route.normalized());
        }
        chain
    }
}

fn parse_route_table(
    slot_name: &str,
    value: &toml::Value,
) -> Result<HarnessRoute, RoutingConfigError> {
    let table = value.as_table().ok_or_else(|| {
        RoutingConfigError::InvalidRouting(format!(
            "`[agent.routing.{slot_name}]` must be a TOML table with `harness`, `model`, and optional `account`"
        ))
    })?;
    for key in table.keys() {
        if key != "harness" && key != "model" && key != "account" {
            return Err(RoutingConfigError::InvalidRouting(format!(
                "unknown key `{key}` in `[agent.routing.{slot_name}]`"
            )));
        }
    }
    let harness = table
        .get("harness")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| {
            RoutingConfigError::InvalidRouting(format!(
                "`[agent.routing.{slot_name}].harness` must be a string"
            ))
        })?;
    let model = table
        .get("model")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| {
            RoutingConfigError::InvalidRouting(format!(
                "`[agent.routing.{slot_name}].model` must be a string"
            ))
        })?;
    let account = match table.get("account") {
        Some(v) => {
            let raw = v.as_str().ok_or_else(|| {
                RoutingConfigError::InvalidRouting(format!(
                    "`[agent.routing.{slot_name}].account` must be a string"
                ))
            })?;
            Some(validate_account_label(raw)?)
        }
        None => None,
    };
    let mut route = HarnessRoute::new(harness, model);
    route.account = account;
    route.validate()?;
    Ok(route)
}

/// Parse optional `[agent.routing]` from a `.decapod/config.toml` document.
pub fn parse_agent_routing_toml(
    raw_toml: &str,
) -> Result<Option<AgentRoutingConfig>, RoutingConfigError> {
    let parsed: toml::Value = raw_toml
        .parse()
        .map_err(|e: toml::de::Error| RoutingConfigError::TomlParse(e.to_string()))?;
    let Some(agent_table) = parsed.get("agent").and_then(toml::Value::as_table) else {
        return Ok(None);
    };
    let Some(routing_val) = agent_table.get("routing") else {
        return Ok(None);
    };
    let routing_table = routing_val.as_table().ok_or_else(|| {
        RoutingConfigError::InvalidRouting("`[agent.routing]` must be a TOML table".to_string())
    })?;

    for key in routing_table.keys() {
        if !matches!(
            key.as_str(),
            "orchestrator_policy" | "primary" | "secondary" | "tertiary"
        ) {
            return Err(RoutingConfigError::InvalidRouting(format!(
                "unknown key `{key}` in `[agent.routing]`"
            )));
        }
    }

    let orchestrator_policy = match routing_table.get("orchestrator_policy") {
        Some(val) => {
            let raw = val.as_str().ok_or_else(|| {
                RoutingConfigError::InvalidRouting(
                    "`[agent.routing].orchestrator_policy` must be a string".to_string(),
                )
            })?;
            OrchestratorPolicy::parse(raw).ok_or_else(|| {
                RoutingConfigError::InvalidRouting(format!(
                    "invalid `orchestrator_policy` `{raw}` (expected `primary_first` or `explicit_only`)"
                ))
            })?
        }
        None => OrchestratorPolicy::PrimaryFirst,
    };

    let primary = routing_table
        .get("primary")
        .map(|v| parse_route_table("primary", v))
        .transpose()?;
    let secondary = routing_table
        .get("secondary")
        .map(|v| parse_route_table("secondary", v))
        .transpose()?;
    let tertiary = routing_table
        .get("tertiary")
        .map(|v| parse_route_table("tertiary", v))
        .transpose()?;

    Ok(Some(AgentRoutingConfig {
        orchestrator_policy,
        primary,
        secondary,
        tertiary,
    }))
}

/// Load `<repo_root>/.decapod/config.toml` and parse `[agent.routing]` if present.
pub fn load_repo_agent_routing(
    repo_root: &Path,
) -> Result<Option<AgentRoutingConfig>, RoutingConfigError> {
    let config_path = repo_root.join(".decapod").join("config.toml");
    if !config_path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(&config_path).map_err(|e| RoutingConfigError::Io(e.to_string()))?;
    parse_agent_routing_toml(&raw)
}

fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableHarness {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_remaining_pct: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentIntentRef {
    pub prompts_ago: u32,
    pub id: String,
    pub repo_id: String,
    pub prompt: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// Coarse token/quota posture surfaced to users and primary orchestrators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaPressure {
    Healthy,
    Warning,
    Critical,
    Exhausted,
    #[default]
    Unknown,
}

impl QuotaPressure {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Warning => "warning",
            Self::Critical => "critical",
            Self::Exhausted => "exhausted",
            Self::Unknown => "unknown",
        }
    }
}

/// Steering recommendation emitted from exact token/quota accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetSteeringAction {
    #[default]
    Continue,
    StatusCheck,
    WrapUpAndHandoff,
}

impl BudgetSteeringAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Continue => "continue",
            Self::StatusCheck => "status_check",
            Self::WrapUpAndHandoff => "wrap_up_and_handoff",
        }
    }
}

/// Usage and quota steering posture carried in orchestration & lifecycle metadata.
///
/// Enables users and orchestrators to inspect token/quota consumption, request
/// status updates, or steer an active agent to wrap up cleanly and hand off to
/// the next available route in `primary -> secondary -> tertiary`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UsageBudgetPosture {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    /// Legacy SDK and wire name for remaining steering budget. Only
    /// AvailableHarness carries the provider's reported percentage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_remaining_pct: Option<u8>,
    #[serde(default)]
    pub pressure: QuotaPressure,
    #[serde(default)]
    pub steering_action: BudgetSteeringAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_target: Option<HarnessRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl UsageBudgetPosture {
    /// Evaluate honest token/quota posture without fabricating absent metrics.
    pub fn evaluate(
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        total_tokens: Option<u64>,
        token_budget: Option<u64>,
        explicit_quota_remaining_pct: Option<u8>,
        next_fallback_route: Option<HarnessRoute>,
    ) -> Self {
        let computed_total = total_tokens.or_else(|| match (input_tokens, output_tokens) {
            (Some(i), Some(o)) => Some(i.saturating_add(o)),
            _ => None,
        });
        let derived_pct = match (computed_total, token_budget) {
            (Some(used), Some(budget)) if budget > 0 => {
                let remaining = budget.saturating_sub(used);
                Some((u128::from(remaining) * 100 / u128::from(budget)) as u8)
            }
            _ => None,
        };
        let quota_remaining_pct = explicit_quota_remaining_pct.filter(|p| *p <= 100);
        let remaining_pct = match (quota_remaining_pct, derived_pct) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let limit = if derived_pct.is_some() && remaining_pct == derived_pct {
            "Token budget"
        } else {
            "Steering budget"
        };
        let (pressure, steering_action, handoff_target, note) = match remaining_pct {
            None => (
                QuotaPressure::Unknown,
                BudgetSteeringAction::Continue,
                None,
                None,
            ),
            Some(0) => {
                let note = match &next_fallback_route {
                    Some(target) => format!(
                        "{limit} exhausted (0% remaining). Wrap up immediately and hand off to {}/{}.",
                        target.harness, target.model
                    ),
                    None => format!(
                        "{limit} exhausted (0% remaining). Wrap up cleanly and report state."
                    ),
                };
                (
                    QuotaPressure::Exhausted,
                    BudgetSteeringAction::WrapUpAndHandoff,
                    next_fallback_route,
                    Some(note),
                )
            }
            Some(1..=15) => {
                let note = match &next_fallback_route {
                    Some(target) => format!(
                        "{limit} nearly exhausted ({}% remaining). Checkpoint and hand off to {}/{}.",
                        remaining_pct.unwrap_or(0),
                        target.harness,
                        target.model
                    ),
                    None => format!(
                        "{limit} nearly exhausted ({}% remaining). Wrap up the current unit.",
                        remaining_pct.unwrap_or(0)
                    ),
                };
                (
                    QuotaPressure::Critical,
                    BudgetSteeringAction::WrapUpAndHandoff,
                    next_fallback_route,
                    Some(note),
                )
            }
            Some(16..=30) => (
                QuotaPressure::Warning,
                BudgetSteeringAction::StatusCheck,
                next_fallback_route,
                Some(format!(
                    "{limit} at {}% remaining. Prepare handoff if needed.",
                    remaining_pct.unwrap_or(0)
                )),
            ),
            Some(_) => (
                QuotaPressure::Healthy,
                BudgetSteeringAction::Continue,
                None,
                None,
            ),
        };

        Self {
            input_tokens,
            output_tokens,
            total_tokens: computed_total,
            token_budget,
            quota_remaining_pct: remaining_pct,
            pressure,
            steering_action,
            handoff_target,
            note,
        }
    }
}

/// Intelligence-first Darkmatter orchestration envelope (`darkmatter.orchestration_envelope.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrchestrationEnvelope {
    pub schema_version: String,
    pub user_prompt: String,
    #[serde(default)]
    pub source: PromptSource,
    #[serde(default)]
    pub repo_id: String,
    #[serde(default)]
    pub orchestrator_policy: OrchestratorPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_route: Option<HarnessRoute>,
    #[serde(default)]
    pub route_source: RouteSource,
    #[serde(default)]
    pub fallback_chain: Vec<HarnessRoute>,
    #[serde(default)]
    pub available_harnesses: Vec<AvailableHarness>,
    #[serde(default)]
    pub recent_intents: Vec<RecentIntentRef>,
    #[serde(default)]
    pub orchestration_directive: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_posture: Option<UsageBudgetPosture>,
}

impl OrchestrationEnvelope {
    pub fn default_directive() -> &'static str {
        "Use inference (never brittle keyword rules) to interpret the raw user_prompt, harness/model requests (canonical lineup: antigravity, claude, codex, pincher), follow-ups referencing recent_intents, and usage_posture budget steering. Decide whether to absorb into an active thread, delegate to a sibling harness, reroute/hand off when quota is low, or spawn an isolated segregated Decapod todo + worktree."
    }

    pub fn validate(&self) -> Result<(), RoutingConfigError> {
        if self.schema_version.trim() != ORCHESTRATION_ENVELOPE_SCHEMA_V1 {
            return Err(RoutingConfigError::InvalidEnvelope(format!(
                "unsupported schema_version `{}` (expected `{ORCHESTRATION_ENVELOPE_SCHEMA_V1}`)",
                self.schema_version
            )));
        }
        if self.user_prompt.trim().is_empty() {
            return Err(RoutingConfigError::InvalidEnvelope(
                "`user_prompt` must not be empty".to_string(),
            ));
        }
        if let Some(ref route) = self.effective_route {
            route.validate()?;
        }
        for route in &self.fallback_chain {
            route.validate()?;
        }
        if self
            .usage_posture
            .as_ref()
            .and_then(|p| p.quota_remaining_pct)
            .is_some_and(|p| p > 100)
        {
            return Err(RoutingConfigError::InvalidEnvelope(
                "invalid steering percentage".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for harness in &self.available_harnesses {
            if !is_canonical_harness(&harness.id) {
                return Err(RoutingConfigError::UnsupportedHarness {
                    harness: harness.id.clone(),
                });
            }
            if !seen.insert(harness.id.trim().to_ascii_lowercase())
                || harness.quota_remaining_pct.is_some_and(|pct| pct > 100)
            {
                return Err(RoutingConfigError::InvalidEnvelope(
                    "duplicate harness or invalid provider quota".into(),
                ));
            }
        }
        Ok(())
    }

    /// Render a bounded, secret-redacted orientation section for the primary
    /// orchestrator's system prompt without scraping or rewriting `user_prompt`.
    pub fn to_bounded_orientation_text(&self, resolved: &ResolvedRoute) -> String {
        let mut out = String::new();
        out.push_str("=== ORCHESTRATION ENVELOPE (darkmatter.orchestration_envelope.v1) ===\n");
        out.push_str(&format!(
            "Policy: {} | Route Source: {} | Active Route: {}/{}\n",
            resolved.orchestrator_policy.as_str(),
            resolved.route_source.as_str(),
            resolved.selected.harness,
            resolved.selected.model
        ));
        if resolved.failed_over && !resolved.failover_attempts.is_empty() {
            out.push_str("Failover trail:\n");
            for attempt in &resolved.failover_attempts {
                out.push_str(&format!(
                    "- skipped [{}] {}/{}: {}\n",
                    attempt.tier,
                    attempt.route.harness,
                    attempt.route.model,
                    redact_secrets(&attempt.reason)
                ));
            }
        }
        if !resolved.remaining_fallback_chain.is_empty() {
            let next: Vec<String> = resolved
                .remaining_fallback_chain
                .iter()
                .map(|r| format!("{}/{}", r.harness, r.model))
                .collect();
            out.push_str(&format!(
                "Remaining fallback chain: {}\n",
                next.join(" -> ")
            ));
        }
        let harnesses = if self.available_harnesses.is_empty() {
            canonical_available_harnesses()
        } else {
            self.available_harnesses.clone()
        };
        out.push_str("Canonical harnesses:\n");
        for h in &harnesses {
            let status = if h.available {
                match h.quota_remaining_pct {
                    Some(pct) => format!("available ({pct}% quota remaining)"),
                    None => "available (quota unknown)".to_string(),
                }
            } else {
                format!(
                    "unavailable ({})",
                    h.unavailable_reason.as_deref().unwrap_or("unspecified")
                )
            };
            out.push_str(&format!(
                "- {} [{}]: {} (models: {})\n",
                h.id,
                h.label,
                status,
                h.models.join(", ")
            ));
        }
        if resolved.usage_posture.pressure != QuotaPressure::Unknown
            || resolved.usage_posture.total_tokens.is_some()
        {
            out.push_str(&format!(
                "Usage/Budget Posture: pressure={} steering={}",
                resolved.usage_posture.pressure.as_str(),
                resolved.usage_posture.steering_action.as_str()
            ));
            if let Some(pct) = resolved.usage_posture.quota_remaining_pct {
                out.push_str(&format!(" budget_remaining={pct}%"));
            }
            if let Some(ref target) = resolved.usage_posture.handoff_target {
                out.push_str(&format!(
                    " handoff_target={}/{}",
                    target.harness, target.model
                ));
            }
            out.push('\n');
            if let Some(ref note) = resolved.usage_posture.note {
                out.push_str(&format!("Steering Note: {}\n", redact_secrets(note)));
            }
        }
        if !self.recent_intents.is_empty() {
            out.push_str("Recent stashed intents (ordered newest first):\n");
            for item in self.recent_intents.iter().take(12) {
                let prompt_preview: String =
                    redact_secrets(&item.prompt).chars().take(160).collect();
                out.push_str(&format!(
                    "- [{} prompts ago] id={} state={} run={:?} todo={:?}: {}\n",
                    item.prompts_ago,
                    item.id,
                    item.state,
                    item.run_id,
                    item.todo_id,
                    prompt_preview
                ));
            }
        }
        let directive = if self.orchestration_directive.trim().is_empty() {
            Self::default_directive()
        } else {
            self.orchestration_directive.trim()
        };
        out.push_str("Orchestration Directive: ");
        out.push_str(&redact_secrets(directive));
        out.push_str("\n=== END ORCHESTRATION ENVELOPE ===\n");
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteFailoverAttempt {
    pub route: HarnessRoute,
    pub tier: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRoute {
    pub selected: HarnessRoute,
    pub route_source: RouteSource,
    pub orchestrator_policy: OrchestratorPolicy,
    pub failed_over: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failover_attempts: Vec<RouteFailoverAttempt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining_fallback_chain: Vec<HarnessRoute>,
    #[serde(default)]
    pub usage_posture: UsageBudgetPosture,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_binding: Option<HarnessSelectionBinding>,
}

fn check_route_availability(
    route: &HarnessRoute,
    available_harnesses: &[AvailableHarness],
    unavailable_harnesses: &BTreeMap<String, String>,
) -> Result<Option<u8>, String> {
    let canonical = route.validate().map_err(|e| e.to_string())?;
    let id = canonical.as_str();

    if let Some(reason) = unavailable_harnesses
        .get(id)
        .or_else(|| unavailable_harnesses.get(&route.harness))
    {
        let cleaned = if reason.trim().is_empty() {
            "harness marked unavailable".to_string()
        } else {
            reason.trim().to_string()
        };
        return Err(cleaned);
    }

    if !available_harnesses.is_empty() {
        let Some(entry) = available_harnesses
            .iter()
            .find(|h| CanonicalHarness::parse(&h.id) == Some(canonical))
        else {
            return Err(format!("harness `{id}` is not installed or available"));
        };
        if !entry.available {
            return Err(entry
                .unavailable_reason
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("harness `{id}` is unavailable")));
        }
        if entry.quota_remaining_pct == Some(0) {
            return Err(format!("harness `{id}` quota exhausted (0% remaining)"));
        }
        return Ok(entry.quota_remaining_pct);
    }

    Ok(None)
}

/// Resolve the active harness+model route from `.decapod/config.toml` `[agent.routing]`
/// and/or `OrchestrationEnvelope`, automatically failing over along
/// `effective_route -> primary -> secondary -> tertiary` when a harness is
/// unavailable or rate-limited.
pub fn resolve_route_with_failover(
    repo_routing: Option<&AgentRoutingConfig>,
    envelope: Option<&OrchestrationEnvelope>,
    requested_model: Option<&str>,
    provider_fallback_model: &str,
    unavailable_harnesses: &BTreeMap<String, String>,
) -> Result<ResolvedRoute, RoutingConfigError> {
    if let Some(env) = envelope {
        env.validate()?;
    }

    let policy = envelope
        .map(|e| e.orchestrator_policy)
        .or_else(|| repo_routing.map(|r| r.orchestrator_policy))
        .unwrap_or(OrchestratorPolicy::PrimaryFirst);

    let mut route_source = envelope.map(|e| e.route_source).unwrap_or_else(|| {
        if repo_routing.is_some() {
            RouteSource::RepoConfig
        } else {
            RouteSource::Default
        }
    });

    // Build ordered deduplicated candidates with tier labels.
    let mut candidates: Vec<(String, HarnessRoute)> = Vec::new();
    let mut seen: BTreeSet<(String, String, Option<String>)> = BTreeSet::new();
    let push_candidate = |candidates: &mut Vec<(String, HarnessRoute)>,
                          seen: &mut BTreeSet<(String, String, Option<String>)>,
                          tier: &str,
                          route: HarnessRoute| {
        let norm = route.normalized();
        if seen.insert((
            norm.harness.clone(),
            norm.model.clone(),
            norm.account.clone(),
        )) {
            candidates.push((tier.to_string(), norm));
        }
    };

    if let Some(env) = envelope {
        if let Some(ref eff) = env.effective_route {
            push_candidate(&mut candidates, &mut seen, "effective", eff.clone());
        }
        let chain_source: Vec<HarnessRoute> = if !env.fallback_chain.is_empty() {
            env.fallback_chain.clone()
        } else if let Some(cfg) = repo_routing {
            cfg.fallback_chain()
        } else {
            Vec::new()
        };
        let allow_chain = policy == OrchestratorPolicy::PrimaryFirst
            || !env.fallback_chain.is_empty()
            || env.effective_route.is_none();
        if allow_chain {
            for (idx, route) in chain_source.into_iter().enumerate() {
                let tier = match idx {
                    0 => "primary",
                    1 => "secondary",
                    2 => "tertiary",
                    _ => "fallback",
                };
                push_candidate(&mut candidates, &mut seen, tier, route);
            }
        }
    } else if let Some(cfg) = repo_routing {
        if let Some(ref primary) = cfg.primary {
            push_candidate(&mut candidates, &mut seen, "primary", primary.clone());
        }
        if let Some(ref secondary) = cfg.secondary {
            push_candidate(&mut candidates, &mut seen, "secondary", secondary.clone());
        }
        if let Some(ref tertiary) = cfg.tertiary {
            push_candidate(&mut candidates, &mut seen, "tertiary", tertiary.clone());
        }
        route_source = RouteSource::RepoConfig;
    }

    if candidates.is_empty() {
        let fallback_model = requested_model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .or_else(|| {
                let trimmed = provider_fallback_model.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            })
            .unwrap_or("nvidia/nemotron-3-ultra-550b-a55b");
        push_candidate(
            &mut candidates,
            &mut seen,
            "default",
            HarnessRoute::new("pincher", fallback_model),
        );
        route_source = RouteSource::Default;
    }

    let available_harnesses = envelope
        .map(|e| e.available_harnesses.as_slice())
        .unwrap_or(&[]);

    let existing_usage = envelope.and_then(|e| e.usage_posture.as_ref());
    // A previous steering percentage may describe the local token budget
    // or a different provider. Only matching harness evidence gates a route.
    let check = |route: &HarnessRoute| {
        check_route_availability(route, available_harnesses, unavailable_harnesses)
    };
    let mut failover_attempts = Vec::new();
    for (idx, (tier, candidate)) in candidates.iter().enumerate() {
        match check(candidate) {
            Ok(harness_quota_pct) => {
                let remaining_fallback_chain: Vec<HarnessRoute> = candidates[idx + 1..]
                    .iter()
                    .map(|(_, r)| r.clone())
                    .collect();
                let next_available_fallback = remaining_fallback_chain
                    .iter()
                    .find(|r| check(r).is_ok())
                    .cloned();

                let usage_posture = UsageBudgetPosture::evaluate(
                    existing_usage.and_then(|u| u.input_tokens),
                    existing_usage.and_then(|u| u.output_tokens),
                    existing_usage.and_then(|u| u.total_tokens),
                    existing_usage.and_then(|u| u.token_budget),
                    harness_quota_pct,
                    next_available_fallback,
                );

                return Ok(ResolvedRoute {
                    selected: candidate.clone(),
                    route_source,
                    orchestrator_policy: policy,
                    failed_over: !failover_attempts.is_empty(),
                    failover_attempts,
                    remaining_fallback_chain,
                    usage_posture,
                    launch_binding: None,
                });
            }
            Err(reason) => {
                failover_attempts.push(RouteFailoverAttempt {
                    route: candidate.clone(),
                    tier: tier.clone(),
                    reason,
                });
            }
        }
    }

    Err(RoutingConfigError::AllRoutesUnavailable {
        attempts: failover_attempts,
    })
}

/// Concise three-state lifecycle exposed for Darkmatter/Amnion stashed task cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConciseLifecycleState {
    Ack,
    Question,
    Result,
}

impl ConciseLifecycleState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ack => "ack",
            Self::Question => "question",
            Self::Result => "result",
        }
    }
}

/// Concise lifecycle payload returned on `/v1/intents` (`ack -> question -> result`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConciseLifecycleResponse {
    pub schema_version: String,
    pub run_id: String,
    pub state: ConciseLifecycleState,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_route: Option<HarnessRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_resolution: Option<ResolvedRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_posture: Option<UsageBudgetPosture>,
}

impl ConciseLifecycleResponse {
    /// Derive a concise `ack -> (question) -> result` lifecycle projection from a
    /// Pincher `RunDetail` and optional resolved route.
    pub fn from_run_detail(detail: &RunDetail, resolved: Option<&ResolvedRoute>) -> Self {
        let mut usage_posture = resolved
            .map(|r| r.usage_posture.clone())
            .or_else(|| detail.usage_posture.clone());

        // Enrich usage posture with exact metered token totals when available.
        if !detail.resource_meters.is_empty() {
            let mut input_sum = 0u64;
            let mut output_sum = 0u64;
            let mut has_input = false;
            let mut has_output = false;
            for meter in &detail.resource_meters {
                match meter.input_tokens {
                    crate::governed_run::MeteredValue::Observed { value } => {
                        input_sum = input_sum.saturating_add(value);
                        has_input = true;
                    }
                    crate::governed_run::MeteredValue::Incomplete { partial_value, .. } => {
                        input_sum = input_sum.saturating_add(partial_value);
                        has_input = true;
                    }
                    crate::governed_run::MeteredValue::Estimated { .. }
                    | crate::governed_run::MeteredValue::Unobserved { .. }
                    | crate::governed_run::MeteredValue::Overflow { .. } => {}
                }
                match meter.output_tokens {
                    crate::governed_run::MeteredValue::Observed { value } => {
                        output_sum = output_sum.saturating_add(value);
                        has_output = true;
                    }
                    crate::governed_run::MeteredValue::Incomplete { partial_value, .. } => {
                        output_sum = output_sum.saturating_add(partial_value);
                        has_output = true;
                    }
                    crate::governed_run::MeteredValue::Estimated { .. }
                    | crate::governed_run::MeteredValue::Unobserved { .. }
                    | crate::governed_run::MeteredValue::Overflow { .. } => {}
                }
            }
            if has_input || has_output {
                let prior = usage_posture.take().unwrap_or_default();
                let next_route = resolved
                    .and_then(|r| r.remaining_fallback_chain.first().cloned())
                    .or(prior.handoff_target);
                let total_opt = Some(input_sum.saturating_add(output_sum));
                usage_posture = Some(UsageBudgetPosture::evaluate(
                    has_input.then_some(input_sum).or(prior.input_tokens),
                    has_output.then_some(output_sum).or(prior.output_tokens),
                    total_opt.or(prior.total_tokens),
                    prior.token_budget,
                    prior.quota_remaining_pct,
                    next_route,
                ));
            }
        }

        let effective_route = resolved.map(|r| r.selected.clone()).or_else(|| {
            detail.summary.inference_binding.as_ref().map(|b| {
                let harness = CanonicalHarness::parse(&b.provider)
                    .map(|h| h.as_str().to_string())
                    .unwrap_or_else(|| "pincher".to_string());
                HarnessRoute::new(harness, &b.model)
            })
        });

        let route_label = effective_route
            .as_ref()
            .map(|r| format!("{}/{}", r.harness, r.model))
            .unwrap_or_else(|| "pincher".to_string());

        let (state, summary, question) = if let Some(pending) = detail.pending_decisions.first() {
            let q = if pending.rationale.trim().is_empty() {
                redact_secrets(&pending.title)
            } else {
                redact_secrets(&format!("{}: {}", pending.title, pending.rationale))
            };
            (
                ConciseLifecycleState::Question,
                format!(
                    "Awaiting decision on {route_label}: {}",
                    redact_secrets(&pending.title)
                ),
                Some(q),
            )
        } else if detail.summary.state == HostRunState::AwaitingApproval {
            let q = detail
                .summary
                .error_message
                .as_deref()
                .map(redact_secrets)
                .unwrap_or_else(|| "Irreducible decision required to continue.".to_string());
            (
                ConciseLifecycleState::Question,
                format!("Awaiting input on {route_label}"),
                Some(q),
            )
        } else if detail.summary.disposition.as_deref() == Some("turn_limit_reached")
            && detail.summary.state == HostRunState::Blocked
        {
            let summary = detail
                .summary
                .error_message
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(redact_secrets)
                .unwrap_or_else(|| {
                    format!("Turn limit reached ({route_label}); continuation required")
                });
            (ConciseLifecycleState::Result, summary, None)
        } else if matches!(
            detail.summary.state,
            HostRunState::Ready
                | HostRunState::Failed
                | HostRunState::Blocked
                | HostRunState::Interrupted
                | HostRunState::HandedOff
        ) || detail
            .last_assistant_message
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            let summary = detail
                .last_assistant_message
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|s| {
                    let clean = redact_secrets(s.trim());
                    clean.chars().take(240).collect::<String>()
                })
                .or_else(|| {
                    detail
                        .summary
                        .error_message
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(redact_secrets)
                })
                .unwrap_or_else(|| {
                    format!("Run {} ({route_label})", detail.summary.state.as_str())
                });
            (ConciseLifecycleState::Result, summary, None)
        } else {
            let failover_note = match resolved {
                Some(r) if r.failed_over => format!(
                    " (failed over after {} unavailable route(s))",
                    r.failover_attempts.len()
                ),
                _ => String::new(),
            };
            (
                ConciseLifecycleState::Ack,
                format!("Accepted on {route_label}{failover_note}"),
                None,
            )
        };

        Self {
            schema_version: CONCISE_LIFECYCLE_SCHEMA_V1.to_string(),
            run_id: detail.summary.run_id.clone(),
            state,
            summary,
            question,
            effective_route,
            route_resolution: resolved.cloned(),
            usage_posture,
        }
    }
}

/// Active governed workstream (Decapod todo / Pincher run) inside an authorized repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWorkstreamRef {
    pub repo_id: String,
    pub todo_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
}

/// Authorized repository entry from the host/server inventory (`--allowed-repo` / Decapod estate).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizedRepoEntry {
    pub repo_id: String,
    pub repo_path: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_todos: Vec<ActiveWorkstreamRef>,
    #[serde(default = "default_true_bool")]
    pub supports_thread_zero: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<AgentRoutingConfig>,
}

impl AuthorizedRepoEntry {
    /// Deterministic 16-hex repository fingerprint from canonical path (#58).
    pub fn repo_fingerprint(&self) -> String {
        repo_cache_hash(Path::new(&self.repo_path))
    }

    /// Canonical disambiguated repository identity `<repo_id>@<fp8>` (#58).
    pub fn canonical_repo_identity(&self) -> String {
        let (identity, _) = DispatchTargetIdentity::canonical_repo_identity(
            Path::new(&self.repo_path),
            (!self.repo_id.trim().is_empty()).then_some(self.repo_id.as_str()),
        );
        identity
    }

    pub fn matches_hint(&self, raw_hint: &str) -> bool {
        let hint = raw_hint.trim();
        if hint.is_empty() {
            return false;
        }
        if self.repo_id.eq_ignore_ascii_case(hint)
            || self.repo_path == hint
            || self.canonical_repo_identity().eq_ignore_ascii_case(hint)
            || self.repo_fingerprint().eq_ignore_ascii_case(hint)
        {
            return true;
        }
        if let Ok(canon_hint) = fs::canonicalize(Path::new(hint))
            && let Ok(canon_self) = fs::canonicalize(Path::new(&self.repo_path))
            && canon_hint == canon_self
        {
            return true;
        }
        self.aliases.iter().any(|a| a.eq_ignore_ascii_case(hint))
    }
}

/// Structured intent scope classification distinguishing read-only inquiry,
/// new governed work, steering existing governed work, and multi-workstream coordination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentScopeKind {
    ReadOnlyInquiry,
    #[default]
    NewGovernedTodo,
    SteerExistingTodo,
    MultiWorkstreamCoordination,
}

impl IntentScopeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnlyInquiry => "read_only_inquiry",
            Self::NewGovernedTodo => "new_governed_todo",
            Self::SteerExistingTodo => "steer_existing_todo",
            Self::MultiWorkstreamCoordination => "multi_workstream_coordination",
        }
    }
}

/// Estate-level routing disposition without a preselected repository (`#53`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstateRoutingDisposition {
    ResolvedSingleRepo,
    EstateThreadZero,
    ReadOnlyInquiry,
    SteerExistingWorkstream,
    ClarificationRequired,
    DeniedUnauthorizedScope,
}

impl EstateRoutingDisposition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ResolvedSingleRepo => "resolved_single_repo",
            Self::EstateThreadZero => "estate_thread_zero",
            Self::ReadOnlyInquiry => "read_only_inquiry",
            Self::SteerExistingWorkstream => "steer_existing_workstream",
            Self::ClarificationRequired => "clarification_required",
            Self::DeniedUnauthorizedScope => "denied_unauthorized_scope",
        }
    }
}

/// Structured estate-level routing request (zero keyword-scraping heuristics).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct EstateRoutingRequest {
    pub user_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preselected_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_repo_hints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_todo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_scope_kind: Option<IntentScopeKind>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default = "default_true_bool")]
    pub thread_zero_supported: bool,
}

/// Deterministic estate-level routing decision (`darkmatter.estate_routing.v1`, `#53`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EstateRoutingDecision {
    pub schema_version: String,
    pub disposition: EstateRoutingDisposition,
    pub scope_kind: IntentScopeKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved_repos: Vec<AuthorizedRepoEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_workstreams: Vec<ActiveWorkstreamRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration_thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_route: Option<ResolvedRoute>,
    pub correlation_id: String,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clarification_question: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial_reason: Option<String>,
    pub admission_recheck_required: bool,
    pub admitted_before_effect: bool,
}

impl EstateRoutingDecision {
    /// Render bounded orientation text describing the estate routing decision
    /// without altering or scraping the raw `user_prompt`.
    pub fn to_bounded_orientation_text(&self) -> String {
        let mut out = String::new();
        out.push_str("=== ESTATE ROUTING DECISION (darkmatter.estate_routing.v1) ===\n");
        out.push_str(&format!(
            "Disposition: {} | Scope: {} | Correlation: {} | Idempotency: {}\n",
            self.disposition.as_str(),
            self.scope_kind.as_str(),
            redact_secrets(&self.correlation_id),
            redact_secrets(&self.idempotency_key),
        ));
        if let Some(ref thread) = self.orchestration_thread {
            out.push_str(&format!("Orchestration Thread: {thread}\n"));
        }
        if !self.resolved_repos.is_empty() {
            let repos: Vec<&str> = self
                .resolved_repos
                .iter()
                .map(|r| r.repo_id.as_str())
                .collect();
            out.push_str(&format!("Authorized Target Repos: {}\n", repos.join(", ")));
        }
        if !self.target_workstreams.is_empty() {
            out.push_str("Target Governed Workstreams:\n");
            for ws in &self.target_workstreams {
                out.push_str(&format!(
                    "- repo={} todo={} run={:?} state={}\n",
                    ws.repo_id, ws.todo_id, ws.run_id, ws.state
                ));
            }
        }
        out.push_str("=== END ESTATE ROUTING DECISION ===\n");
        out
    }
}

/// Live pre-effect admission & authorization recheck result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EstateAdmissionRecheck {
    pub admitted: bool,
    pub correlation_id: String,
    pub idempotency_key: String,
    pub verified_repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_route: Option<ResolvedRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial_reason: Option<String>,
}

/// Derive a stable correlation ID preserved across retries, failover, and agent replacement.
pub fn derive_stable_correlation_id(
    explicit: Option<&str>,
    idempotency_key: Option<&str>,
    prompt: &str,
    scope_repos: &[String],
) -> String {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return raw.to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(b"pincher.estate.corr.v1|");
    if let Some(key) = idempotency_key.map(str::trim).filter(|s| !s.is_empty()) {
        hasher.update(key.as_bytes());
    } else {
        hasher.update(prompt.trim().as_bytes());
    }
    hasher.update(b"|");
    let mut sorted_repos = scope_repos.to_vec();
    sorted_repos.sort();
    sorted_repos.dedup();
    for repo in &sorted_repos {
        hasher.update(repo.as_bytes());
        hasher.update(b",");
    }
    let digest = format!("{:x}", hasher.finalize());
    format!("corr_{}", &digest[..16])
}

/// Derive a stable idempotency key preventing duplicate execution across retries,
/// failover, and agent replacement.
pub fn derive_stable_idempotency_key(
    explicit: Option<&str>,
    correlation_id: &str,
    scope_repos: &[String],
    target_todo_id: Option<&str>,
) -> String {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return raw.to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(b"pincher.estate.idem.v1|");
    hasher.update(correlation_id.trim().as_bytes());
    hasher.update(b"|");
    let mut sorted_repos = scope_repos.to_vec();
    sorted_repos.sort();
    sorted_repos.dedup();
    for repo in &sorted_repos {
        hasher.update(repo.as_bytes());
        hasher.update(b",");
    }
    hasher.update(b"|");
    if let Some(todo) = target_todo_id.map(str::trim).filter(|s| !s.is_empty()) {
        hasher.update(todo.as_bytes());
    }
    let digest = format!("{:x}", hasher.finalize());
    format!("idem_{}", &digest[..16])
}

/// Resolve an intent without a preselected repository (`repo == None`) or with an
/// explicit repository against the authorized estate inventory (`#53`).
///
/// Architectural invariants:
/// - **Zero keyword-scraping heuristics**: never parses English prose to guess repos.
/// - **Zero arbitrary default repository**: multiple plausible authorized repos
///   without explicit cross-repo intent or disambiguating todo/run reference MUST
///   return `ClarificationRequired`.
/// - **Fail closed on unauthorized scope**: any requested/hinted repo or todo outside
///   `authorized_inventory` returns `DeniedUnauthorizedScope`.
/// - **No new scheduler or governance authority**: delegates route failover to
///   `resolve_route_with_failover` and cross-repo coordination to `Thread 0`.
pub fn resolve_estate_routing(
    req: &EstateRoutingRequest,
    authorized_inventory: &[AuthorizedRepoEntry],
    envelope: Option<&OrchestrationEnvelope>,
    requested_model: Option<&str>,
    provider_fallback_model: &str,
    unavailable_harnesses: &BTreeMap<String, String>,
) -> Result<EstateRoutingDecision, RoutingConfigError> {
    if let Some(env) = envelope {
        env.validate()?;
    }
    if req.user_prompt.trim().is_empty() {
        return Err(RoutingConfigError::InvalidEnvelope(
            "`user_prompt` must not be empty".to_string(),
        ));
    }

    let mut scope_hints_for_id: Vec<String> = Vec::new();
    if let Some(ref pre) = req.preselected_repo
        && !pre.trim().is_empty()
    {
        scope_hints_for_id.push(pre.trim().to_string());
    }
    for hint in &req.candidate_repo_hints {
        if !hint.trim().is_empty() {
            scope_hints_for_id.push(hint.trim().to_string());
        }
    }

    let make_ids = |resolved: &[AuthorizedRepoEntry], todo_opt: Option<&str>| -> (String, String) {
        let repo_ids: Vec<String> = if !resolved.is_empty() {
            resolved.iter().map(|r| r.repo_id.clone()).collect()
        } else {
            scope_hints_for_id.clone()
        };
        let corr = derive_stable_correlation_id(
            req.correlation_id.as_deref(),
            req.idempotency_key.as_deref(),
            &req.user_prompt,
            &repo_ids,
        );
        let idem = derive_stable_idempotency_key(
            req.idempotency_key.as_deref(),
            &corr,
            &repo_ids,
            todo_opt.or(req.target_todo_id.as_deref()),
        );
        (corr, idem)
    };

    let denied_decision = |reason: String, scope_kind: IntentScopeKind| -> EstateRoutingDecision {
        let (correlation_id, idempotency_key) = make_ids(&[], None);
        EstateRoutingDecision {
            schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
            disposition: EstateRoutingDisposition::DeniedUnauthorizedScope,
            scope_kind,
            resolved_repos: Vec::new(),
            target_workstreams: Vec::new(),
            orchestration_thread: None,
            resolved_route: None,
            correlation_id,
            idempotency_key,
            clarification_question: None,
            candidate_repos: Vec::new(),
            denial_reason: Some(reason),
            admission_recheck_required: true,
            admitted_before_effect: false,
        }
    };

    let effective_scope_kind =
        if req.read_only || req.requested_scope_kind == Some(IntentScopeKind::ReadOnlyInquiry) {
            IntentScopeKind::ReadOnlyInquiry
        } else if let Some(explicit_kind) = req.requested_scope_kind {
            explicit_kind
        } else if req.target_todo_id.is_some() || req.target_run_id.is_some() {
            IntentScopeKind::SteerExistingTodo
        } else {
            IntentScopeKind::NewGovernedTodo
        };

    if authorized_inventory.is_empty() {
        return Ok(denied_decision(
            "no authorized repositories are available in the estate inventory".to_string(),
            effective_scope_kind,
        ));
    }

    // 1. Preselected repository path: verify unique membership in authorized inventory.
    if let Some(ref preselected) = req.preselected_repo
        && !preselected.trim().is_empty()
    {
        let mut matches: Vec<AuthorizedRepoEntry> = authorized_inventory
            .iter()
            .filter(|r| r.matches_hint(preselected))
            .cloned()
            .collect();
        if matches.is_empty() {
            return Ok(denied_decision(
                format!(
                    "preselected repository `{}` is outside the authorized inventory",
                    preselected.trim()
                ),
                effective_scope_kind,
            ));
        }
        if matches.len() > 1 {
            let candidate_repos: Vec<String> = matches
                .iter()
                .map(AuthorizedRepoEntry::canonical_repo_identity)
                .collect();
            let (correlation_id, idempotency_key) = make_ids(&[], req.target_todo_id.as_deref());
            return Ok(EstateRoutingDecision {
                schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
                disposition: EstateRoutingDisposition::ClarificationRequired,
                scope_kind: effective_scope_kind,
                resolved_repos: Vec::new(),
                target_workstreams: Vec::new(),
                orchestration_thread: None,
                resolved_route: None,
                correlation_id,
                idempotency_key,
                clarification_question: Some(format!(
                    "Repository selector `{}` matches multiple authorized repositories ({}). Specify the canonical repo identity or full path.",
                    preselected.trim(),
                    candidate_repos.join(", ")
                )),
                candidate_repos,
                denial_reason: None,
                admission_recheck_required: true,
                admitted_before_effect: false,
            });
        }
        let entry = matches.remove(0);
        let resolved_route = if effective_scope_kind == IntentScopeKind::ReadOnlyInquiry {
            resolve_route_with_failover(
                entry.routing.as_ref(),
                envelope,
                requested_model,
                provider_fallback_model,
                unavailable_harnesses,
            )
            .ok()
        } else {
            Some(resolve_route_with_failover(
                entry.routing.as_ref(),
                envelope,
                requested_model,
                provider_fallback_model,
                unavailable_harnesses,
            )?)
        };
        let mut target_workstreams = Vec::new();
        if let Some(ref todo) = req.target_todo_id
            && let Some(ws) = entry.active_todos.iter().find(|w| w.todo_id == *todo)
        {
            target_workstreams.push(ws.clone());
        } else if let Some(ref run) = req.target_run_id
            && let Some(ws) = entry
                .active_todos
                .iter()
                .find(|w| w.run_id.as_deref() == Some(run.as_str()))
        {
            target_workstreams.push(ws.clone());
        }
        let disposition = if effective_scope_kind == IntentScopeKind::ReadOnlyInquiry {
            EstateRoutingDisposition::ReadOnlyInquiry
        } else if !target_workstreams.is_empty()
            || effective_scope_kind == IntentScopeKind::SteerExistingTodo
        {
            EstateRoutingDisposition::SteerExistingWorkstream
        } else {
            EstateRoutingDisposition::ResolvedSingleRepo
        };
        let (correlation_id, idempotency_key) = make_ids(
            std::slice::from_ref(&entry),
            target_workstreams.first().map(|w| w.todo_id.as_str()),
        );
        return Ok(EstateRoutingDecision {
            schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
            disposition,
            scope_kind: effective_scope_kind,
            resolved_repos: vec![entry],
            target_workstreams,
            orchestration_thread: None,
            resolved_route,
            correlation_id,
            idempotency_key,
            clarification_question: None,
            candidate_repos: Vec::new(),
            denial_reason: None,
            admission_recheck_required: true,
            admitted_before_effect: false,
        });
    }

    // 2. Estate-level (repo == None): check explicit existing-work target first.
    if req.target_todo_id.is_some() || req.target_run_id.is_some() {
        let mut matched: Vec<(AuthorizedRepoEntry, ActiveWorkstreamRef)> = Vec::new();
        for repo in authorized_inventory {
            for ws in &repo.active_todos {
                let todo_match = req
                    .target_todo_id
                    .as_deref()
                    .is_some_and(|t| ws.todo_id == t);
                let run_match = req
                    .target_run_id
                    .as_deref()
                    .is_some_and(|r| ws.run_id.as_deref() == Some(r));
                if todo_match || run_match {
                    matched.push((repo.clone(), ws.clone()));
                }
            }
        }
        // Also check recent_intents on envelope if not yet in active_todos.
        if matched.is_empty()
            && let Some(env) = envelope
        {
            for recent in &env.recent_intents {
                let todo_match = req
                    .target_todo_id
                    .as_deref()
                    .is_some_and(|t| recent.todo_id.as_deref() == Some(t));
                let run_match = req
                    .target_run_id
                    .as_deref()
                    .is_some_and(|r| recent.run_id.as_deref() == Some(r));
                if todo_match || run_match {
                    let Some(repo) = authorized_inventory
                        .iter()
                        .find(|r| r.matches_hint(&recent.repo_id))
                        .cloned()
                    else {
                        return Ok(denied_decision(
                            format!(
                                "target workstream belongs to unauthorized repository `{}`",
                                recent.repo_id
                            ),
                            IntentScopeKind::SteerExistingTodo,
                        ));
                    };
                    matched.push((
                        repo,
                        ActiveWorkstreamRef {
                            repo_id: recent.repo_id.clone(),
                            todo_id: recent
                                .todo_id
                                .clone()
                                .or_else(|| req.target_todo_id.clone())
                                .unwrap_or_default(),
                            run_id: recent.run_id.clone().or_else(|| req.target_run_id.clone()),
                            title: recent.prompt.clone(),
                            state: recent.state.clone(),
                            worktree_path: recent.worktree_path.clone(),
                            correlation_id: req.correlation_id.clone(),
                        },
                    ));
                }
            }
        }

        if matched.is_empty() {
            // If an explicit candidate repo hint was also supplied and unauthorized, fail closed.
            for hint in &req.candidate_repo_hints {
                if !authorized_inventory.iter().any(|r| r.matches_hint(hint)) {
                    return Ok(denied_decision(
                        format!(
                            "candidate repository `{hint}` is outside the authorized inventory"
                        ),
                        IntentScopeKind::SteerExistingTodo,
                    ));
                }
            }
            return Ok(denied_decision(
                format!(
                    "target workstream (todo={:?}, run={:?}) was not found in any authorized repository",
                    req.target_todo_id, req.target_run_id
                ),
                IntentScopeKind::SteerExistingTodo,
            ));
        }

        if matched.len() > 1 {
            let candidate_repos: Vec<String> = matched
                .iter()
                .map(|(r, ws)| format!("{} ({})", r.repo_id, ws.todo_id))
                .collect();
            let (correlation_id, idempotency_key) = make_ids(&[], req.target_todo_id.as_deref());
            return Ok(EstateRoutingDecision {
                schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
                disposition: EstateRoutingDisposition::ClarificationRequired,
                scope_kind: IntentScopeKind::SteerExistingTodo,
                resolved_repos: Vec::new(),
                target_workstreams: matched.into_iter().map(|(_, ws)| ws).collect(),
                orchestration_thread: None,
                resolved_route: None,
                correlation_id,
                idempotency_key,
                clarification_question: Some(format!(
                    "Multiple authorized workstreams match your target ({}). Which repository/todo should be steered?",
                    candidate_repos.join(", ")
                )),
                candidate_repos,
                denial_reason: None,
                admission_recheck_required: true,
                admitted_before_effect: false,
            });
        }

        let (repo, ws) = matched.remove(0);
        let resolved_route = resolve_route_with_failover(
            repo.routing.as_ref(),
            envelope,
            requested_model,
            provider_fallback_model,
            unavailable_harnesses,
        )?;
        let (correlation_id, idempotency_key) =
            make_ids(std::slice::from_ref(&repo), Some(&ws.todo_id));
        return Ok(EstateRoutingDecision {
            schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
            disposition: EstateRoutingDisposition::SteerExistingWorkstream,
            scope_kind: IntentScopeKind::SteerExistingTodo,
            resolved_repos: vec![repo],
            target_workstreams: vec![ws],
            orchestration_thread: None,
            resolved_route: Some(resolved_route),
            correlation_id,
            idempotency_key,
            clarification_question: None,
            candidate_repos: Vec::new(),
            denial_reason: None,
            admission_recheck_required: true,
            admitted_before_effect: false,
        });
    }

    // 3. Gather explicit structured repo hints (from request or envelope.repo_id).
    let mut raw_hints: Vec<String> = req
        .candidate_repo_hints
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if raw_hints.is_empty()
        && let Some(env) = envelope
        && !env.repo_id.trim().is_empty()
    {
        raw_hints.push(env.repo_id.trim().to_string());
    }

    // Fail closed if ANY hinted repo is outside authorized_inventory, and never
    // silently pick the first match when multiple repos share the same name/alias.
    let mut resolved_repos: Vec<AuthorizedRepoEntry> = Vec::new();
    let mut seen_repo_paths: BTreeSet<String> = BTreeSet::new();
    for hint in &raw_hints {
        let mut matches: Vec<AuthorizedRepoEntry> = authorized_inventory
            .iter()
            .filter(|r| r.matches_hint(hint))
            .cloned()
            .collect();
        if matches.is_empty() {
            return Ok(denied_decision(
                format!("candidate repository `{hint}` is outside the authorized inventory"),
                effective_scope_kind,
            ));
        }
        if matches.len() > 1 {
            let candidate_repos: Vec<String> = matches
                .iter()
                .map(AuthorizedRepoEntry::canonical_repo_identity)
                .collect();
            let (correlation_id, idempotency_key) = make_ids(&[], None);
            return Ok(EstateRoutingDecision {
                schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
                disposition: EstateRoutingDisposition::ClarificationRequired,
                scope_kind: effective_scope_kind,
                resolved_repos: Vec::new(),
                target_workstreams: Vec::new(),
                orchestration_thread: None,
                resolved_route: None,
                correlation_id,
                idempotency_key,
                clarification_question: Some(format!(
                    "Repository hint `{hint}` matches multiple authorized repositories ({}). Specify the canonical repo identity or full path.",
                    candidate_repos.join(", ")
                )),
                candidate_repos,
                denial_reason: None,
                admission_recheck_required: true,
                admitted_before_effect: false,
            });
        }
        let entry = matches.remove(0);
        if seen_repo_paths.insert(entry.repo_path.clone()) {
            resolved_repos.push(entry);
        }
    }

    // 4. If no explicit hints, inspect authorized inventory cardinality (never pick an arbitrary default).
    if resolved_repos.is_empty() {
        if authorized_inventory.len() == 1 {
            resolved_repos.push(authorized_inventory[0].clone());
        } else if effective_scope_kind == IntentScopeKind::MultiWorkstreamCoordination
            || effective_scope_kind == IntentScopeKind::ReadOnlyInquiry
        {
            resolved_repos = authorized_inventory.to_vec();
        } else {
            let candidate_repos: Vec<String> = authorized_inventory
                .iter()
                .map(|r| r.repo_id.clone())
                .collect();
            let (correlation_id, idempotency_key) = make_ids(&[], None);
            return Ok(EstateRoutingDecision {
                schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
                disposition: EstateRoutingDisposition::ClarificationRequired,
                scope_kind: effective_scope_kind,
                resolved_repos: Vec::new(),
                target_workstreams: Vec::new(),
                orchestration_thread: None,
                resolved_route: None,
                correlation_id,
                idempotency_key,
                clarification_question: Some(format!(
                    "No repository was preselected and multiple authorized repositories are available ({}). Which repository or cross-repo scope should this task target?",
                    candidate_repos.join(", ")
                )),
                candidate_repos,
                denial_reason: None,
                admission_recheck_required: true,
                admitted_before_effect: false,
            });
        }
    }

    // 5. Multiple resolved repos: require explicit cross-repo coordination or read-only inquiry;
    //    otherwise clarify material ambiguity without picking an arbitrary default.
    if resolved_repos.len() > 1 {
        if effective_scope_kind == IntentScopeKind::ReadOnlyInquiry {
            let (correlation_id, idempotency_key) = make_ids(&resolved_repos, None);
            let target_workstreams: Vec<ActiveWorkstreamRef> = resolved_repos
                .iter()
                .flat_map(|r| r.active_todos.iter().cloned())
                .collect();
            return Ok(EstateRoutingDecision {
                schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
                disposition: EstateRoutingDisposition::ReadOnlyInquiry,
                scope_kind: IntentScopeKind::ReadOnlyInquiry,
                resolved_repos,
                target_workstreams,
                orchestration_thread: req
                    .thread_zero_supported
                    .then(|| THREAD_ZERO_ID.to_string()),
                resolved_route: None,
                correlation_id,
                idempotency_key,
                clarification_question: None,
                candidate_repos: Vec::new(),
                denial_reason: None,
                admission_recheck_required: true,
                admitted_before_effect: false,
            });
        }

        if effective_scope_kind == IntentScopeKind::MultiWorkstreamCoordination {
            let all_support_t0 =
                req.thread_zero_supported && resolved_repos.iter().all(|r| r.supports_thread_zero);
            if !all_support_t0 {
                return Err(RoutingConfigError::ThreadZeroUnsupported {
                    reason: "one or more target repositories do not support Thread 0 cross-workstream orchestration".to_string(),
                });
            }
            let primary_routing = resolved_repos.iter().find_map(|r| r.routing.as_ref());
            let resolved_route = resolve_route_with_failover(
                primary_routing,
                envelope,
                requested_model,
                provider_fallback_model,
                unavailable_harnesses,
            )?;
            let target_workstreams: Vec<ActiveWorkstreamRef> = resolved_repos
                .iter()
                .flat_map(|r| r.active_todos.iter().cloned())
                .collect();
            let (correlation_id, idempotency_key) = make_ids(&resolved_repos, None);
            return Ok(EstateRoutingDecision {
                schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
                disposition: EstateRoutingDisposition::EstateThreadZero,
                scope_kind: IntentScopeKind::MultiWorkstreamCoordination,
                resolved_repos,
                target_workstreams,
                orchestration_thread: Some(THREAD_ZERO_ID.to_string()),
                resolved_route: Some(resolved_route),
                correlation_id,
                idempotency_key,
                clarification_question: None,
                candidate_repos: Vec::new(),
                denial_reason: None,
                admission_recheck_required: true,
                admitted_before_effect: false,
            });
        }

        let candidate_repos: Vec<String> =
            resolved_repos.iter().map(|r| r.repo_id.clone()).collect();
        let (correlation_id, idempotency_key) = make_ids(&[], None);
        return Ok(EstateRoutingDecision {
            schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
            disposition: EstateRoutingDisposition::ClarificationRequired,
            scope_kind: effective_scope_kind,
            resolved_repos: Vec::new(),
            target_workstreams: Vec::new(),
            orchestration_thread: None,
            resolved_route: None,
            correlation_id,
            idempotency_key,
            clarification_question: Some(format!(
                "Multiple candidate repositories ({}) match this request. Confirm whether to target one specific repository or coordinate across all of them.",
                candidate_repos.join(", ")
            )),
            candidate_repos,
            denial_reason: None,
            admission_recheck_required: true,
            admitted_before_effect: false,
        });
    }

    // 6. Unambiguous single authorized repository resolved.
    let single = resolved_repos.remove(0);
    if effective_scope_kind == IntentScopeKind::ReadOnlyInquiry {
        let resolved_route = resolve_route_with_failover(
            single.routing.as_ref(),
            envelope,
            requested_model,
            provider_fallback_model,
            unavailable_harnesses,
        )
        .ok();
        let (correlation_id, idempotency_key) = make_ids(std::slice::from_ref(&single), None);
        return Ok(EstateRoutingDecision {
            schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
            disposition: EstateRoutingDisposition::ReadOnlyInquiry,
            scope_kind: IntentScopeKind::ReadOnlyInquiry,
            resolved_repos: vec![single],
            target_workstreams: Vec::new(),
            orchestration_thread: None,
            resolved_route,
            correlation_id,
            idempotency_key,
            clarification_question: None,
            candidate_repos: Vec::new(),
            denial_reason: None,
            admission_recheck_required: true,
            admitted_before_effect: false,
        });
    }

    let resolved_route = resolve_route_with_failover(
        single.routing.as_ref(),
        envelope,
        requested_model,
        provider_fallback_model,
        unavailable_harnesses,
    )?;
    let (disposition, thread) = if effective_scope_kind
        == IntentScopeKind::MultiWorkstreamCoordination
        && req.thread_zero_supported
        && single.supports_thread_zero
    {
        (
            EstateRoutingDisposition::EstateThreadZero,
            Some(THREAD_ZERO_ID.to_string()),
        )
    } else {
        (EstateRoutingDisposition::ResolvedSingleRepo, None)
    };
    let target_workstreams = if disposition == EstateRoutingDisposition::EstateThreadZero {
        single.active_todos.clone()
    } else {
        Vec::new()
    };
    let (correlation_id, idempotency_key) = make_ids(std::slice::from_ref(&single), None);
    Ok(EstateRoutingDecision {
        schema_version: ESTATE_ROUTING_SCHEMA_V1.to_string(),
        disposition,
        scope_kind: effective_scope_kind,
        resolved_repos: vec![single],
        target_workstreams,
        orchestration_thread: thread,
        resolved_route: Some(resolved_route),
        correlation_id,
        idempotency_key,
        clarification_question: None,
        candidate_repos: Vec::new(),
        denial_reason: None,
        admission_recheck_required: true,
        admitted_before_effect: false,
    })
}

/// Re-verify live authorization, inventory membership, and route availability
/// immediately before any mutating effect or dispatch (`#53`).
///
/// Fails closed if any previously resolved repository has been revoked from the
/// authorized inventory, or if all routes are unavailable at effect time.
pub fn recheck_estate_admission(
    decision: &mut EstateRoutingDecision,
    live_authorized_inventory: &[AuthorizedRepoEntry],
    envelope: Option<&OrchestrationEnvelope>,
    requested_model: Option<&str>,
    provider_fallback_model: &str,
    live_unavailable_harnesses: &BTreeMap<String, String>,
) -> Result<EstateAdmissionRecheck, RoutingConfigError> {
    if matches!(
        decision.disposition,
        EstateRoutingDisposition::DeniedUnauthorizedScope
            | EstateRoutingDisposition::ClarificationRequired
    ) {
        decision.admitted_before_effect = false;
        return Ok(EstateAdmissionRecheck {
            admitted: false,
            correlation_id: decision.correlation_id.clone(),
            idempotency_key: decision.idempotency_key.clone(),
            verified_repos: Vec::new(),
            effective_route: None,
            denial_reason: decision.denial_reason.clone().or_else(|| {
                decision
                    .clarification_question
                    .clone()
                    .or_else(|| Some("routing decision is not executable".to_string()))
            }),
        });
    }

    let mut verified_repos = Vec::new();
    let mut refreshed_entries = Vec::new();
    for resolved in &decision.resolved_repos {
        let Some(live_entry) = live_authorized_inventory
            .iter()
            .find(|live| {
                live.matches_hint(&resolved.repo_path) || live.matches_hint(&resolved.repo_id)
            })
            .cloned()
        else {
            let reason = format!(
                "repository `{}` is no longer present in the live authorized inventory at admission recheck",
                resolved.repo_id
            );
            decision.disposition = EstateRoutingDisposition::DeniedUnauthorizedScope;
            decision.admitted_before_effect = false;
            decision.denial_reason = Some(reason.clone());
            return Err(RoutingConfigError::UnauthorizedScope {
                repo: resolved.repo_id.clone(),
                reason,
            });
        };
        verified_repos.push(live_entry.repo_id.clone());
        refreshed_entries.push(live_entry);
    }

    if verified_repos.is_empty() {
        let reason = "no authorized target repositories remain at admission recheck".to_string();
        decision.disposition = EstateRoutingDisposition::DeniedUnauthorizedScope;
        decision.admitted_before_effect = false;
        decision.denial_reason = Some(reason.clone());
        return Err(RoutingConfigError::UnauthorizedScope {
            repo: "<none>".to_string(),
            reason,
        });
    }

    let effective_route = if decision.disposition == EstateRoutingDisposition::ReadOnlyInquiry {
        let primary_routing = refreshed_entries.iter().find_map(|r| r.routing.as_ref());
        resolve_route_with_failover(
            primary_routing,
            envelope,
            requested_model,
            provider_fallback_model,
            live_unavailable_harnesses,
        )
        .ok()
    } else {
        let primary_routing = refreshed_entries.iter().find_map(|r| r.routing.as_ref());
        Some(resolve_route_with_failover(
            primary_routing,
            envelope,
            requested_model,
            provider_fallback_model,
            live_unavailable_harnesses,
        )?)
    };

    decision.resolved_repos = refreshed_entries;
    decision.resolved_route = effective_route.clone();
    decision.admitted_before_effect = true;

    Ok(EstateAdmissionRecheck {
        admitted: true,
        correlation_id: decision.correlation_id.clone(),
        idempotency_key: decision.idempotency_key.clone(),
        verified_repos,
        effective_route,
        denial_reason: None,
    })
}

/// Recorded successful dispatch entry for idempotent replay across retries,
/// failover, and agent replacement. Failed/disconnected dispatches are NEVER
/// inserted so no fabricated acknowledgments can be replayed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EstateDispatchRecord {
    pub correlation_id: String,
    pub idempotency_key: String,
    pub run_id: String,
    pub repo_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration_thread: Option<String>,
    pub payload: serde_json::Value,
}

/// Bounded in-memory idempotency cache preventing duplicate execution across
/// retries, failover, and agent replacement.
#[derive(Debug, Default)]
pub struct EstateDispatchIdempotencyCache {
    entries: BTreeMap<String, EstateDispatchRecord>,
}

impl EstateDispatchIdempotencyCache {
    pub fn get(&self, idempotency_key: &str) -> Option<&EstateDispatchRecord> {
        self.entries.get(idempotency_key)
    }

    pub fn record(&mut self, rec: EstateDispatchRecord) {
        if self.entries.len() >= MAX_ESTATE_IDEMPOTENCY_ENTRIES
            && let Some(first_key) = self.entries.keys().next().cloned()
        {
            self.entries.remove(&first_key);
        }
        self.entries.insert(rec.idempotency_key.clone(), rec);
    }
}

// ---------------------------------------------------------------------------
// Offline local harness discovery, separated capability/account/freshness
// reporting, and launch-time binding re-check (#88).
// ---------------------------------------------------------------------------

/// Installed executable status observed offline without spawning the CLI or
/// reading credentials (#88).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessExecutableInfo {
    pub installed: bool,
    pub builtin: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Declared capabilities for a canonical harness (#88).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCapabilities {
    #[serde(default)]
    pub supported_models: Vec<String>,
    pub supports_explicit_model_selection: bool,
    pub supports_account_selection: bool,
    pub supports_authorized_account_listing: bool,
    pub supports_login_status_probe: bool,
    pub supports_local_only_egress: bool,
    pub supports_remote_egress: bool,
}

/// Account availability state kept strictly separate from executable presence
/// and task authorization (#88).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountAvailabilityState {
    Available,
    Unavailable,
    Unconfigured,
    #[default]
    Unknown,
}

impl AccountAvailabilityState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unavailable => "unavailable",
            Self::Unconfigured => "unconfigured",
            Self::Unknown => "unknown",
        }
    }
}

/// Non-secret account availability projection for a canonical harness (#88).
///
/// Preserves `unknown` whenever the harness offers no authorized account
/// listing. Neither executable presence nor a positive login check is ever a
/// task grant (`grants_task_authority` is always `false`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessAccountAvailability {
    pub state: AccountAvailabilityState,
    pub listing_supported: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_accounts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_account: Option<String>,
    pub login_probe_performed: bool,
    pub grants_task_authority: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Observed freshness across executable scan, account status, and usage (#88, #60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessObservedFreshness {
    pub executable_freshness: HostFreshness,
    pub account_freshness: HostFreshness,
    pub usage_freshness: HostFreshness,
    pub observed_at: DateTime<Utc>,
    pub discovery_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_observed_at: Option<DateTime<Utc>>,
}

/// Per-harness discovery record keeping executable, capabilities, account
/// availability, and observed freshness strictly separate (#88).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessDiscoveryEntry {
    pub id: String,
    pub label: String,
    pub executable: HarnessExecutableInfo,
    pub capabilities: HarnessCapabilities,
    pub account_availability: HarnessAccountAvailability,
    pub freshness: HarnessObservedFreshness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_remaining_pct: Option<u8>,
}

/// Optional authorized non-secret account listing supplied by a host/caller
/// without Pincher reading credentials or raw user sessions (#88).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HarnessAccountListing {
    #[serde(default)]
    pub available_accounts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_account: Option<String>,
}

/// Inputs for deterministic offline local harness discovery (#88).
#[derive(Debug, Clone)]
pub struct HarnessDiscoveryOptions {
    pub path_env: Option<OsString>,
    pub login_probes: BTreeMap<CanonicalHarness, Option<bool>>,
    pub declared_accounts: BTreeMap<CanonicalHarness, HarnessAccountListing>,
    pub quota_buckets: Option<Vec<serde_json::Value>>,
    pub usage_source: Option<String>,
    pub usage_observed_at: Option<DateTime<Utc>>,
    pub pincher_configured_model: Option<String>,
    pub observed_at: DateTime<Utc>,
}

impl HarnessDiscoveryOptions {
    /// Passive offline discovery using current `PATH` without spawning CLIs,
    /// reading credentials, or signing anyone in.
    pub fn passive_from_env() -> Self {
        Self {
            path_env: std::env::var_os("PATH"),
            login_probes: BTreeMap::new(),
            declared_accounts: BTreeMap::new(),
            quota_buckets: None,
            usage_source: None,
            usage_observed_at: None,
            pincher_configured_model: None,
            observed_at: Utc::now(),
        }
    }
}

/// Typed fail-closed denial codes for launch-time selection verification (#88).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LaunchBindingDenialCode {
    HarnessCliMissing,
    UnsupportedHarness,
    UnsupportedModel,
    AccountUnavailable,
    InvalidAccountLabel,
    SelectionChangedBeforeLaunch,
    LocalOnlyEgressViolation,
    RunningSessionSelectionImmutable,
}

impl LaunchBindingDenialCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HarnessCliMissing => "HARNESS_CLI_MISSING",
            Self::UnsupportedHarness => "UNSUPPORTED_HARNESS",
            Self::UnsupportedModel => "UNSUPPORTED_MODEL",
            Self::AccountUnavailable => "ACCOUNT_UNAVAILABLE",
            Self::InvalidAccountLabel => "INVALID_ACCOUNT_LABEL",
            Self::SelectionChangedBeforeLaunch => "SELECTION_CHANGED_BEFORE_LAUNCH",
            Self::LocalOnlyEgressViolation => "LOCAL_ONLY_EGRESS_VIOLATION",
            Self::RunningSessionSelectionImmutable => "RUNNING_SESSION_SELECTION_IMMUTABLE",
        }
    }
}

/// Structured fail-closed denial emitted when launch-time re-check refuses
/// execution with zero dispatch (#88).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchBindingDenial {
    pub code: LaunchBindingDenialCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mismatched_fields: Vec<String>,
}

/// Verified non-secret binding for an explicit `(harness, model, account)`
/// selection re-checked at launch time (#88).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessSelectionBinding {
    pub schema_version: String,
    pub harness: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_path: Option<String>,
    pub egress_scope: EgressScope,
    pub route_source: RouteSource,
    pub binding_fingerprint: String,
    pub observed_at: DateTime<Utc>,
    /// Presence or verified binding never grants Decapod task authority.
    pub grants_task_authority: bool,
}

impl HarnessSelectionBinding {
    pub fn compute_fingerprint(
        harness: &str,
        model: &str,
        account: Option<&str>,
        executable_path: Option<&str>,
        egress_scope: EgressScope,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"pincher.launch_binding_fp.v1|");
        hasher.update(harness.trim().to_ascii_lowercase().as_bytes());
        hasher.update(b"|");
        hasher.update(model.trim().as_bytes());
        hasher.update(b"|");
        hasher.update(account.unwrap_or("").trim().as_bytes());
        hasher.update(b"|");
        hasher.update(executable_path.unwrap_or("").trim().as_bytes());
        hasher.update(b"|");
        hasher.update(egress_scope.as_str().as_bytes());
        let hex = format!("{:x}", hasher.finalize());
        format!("lb_{}", &hex[..24])
    }
}

/// Result of checking or re-checking an explicit harness/model/account binding (#88).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchBindingCheck {
    pub schema_version: String,
    pub allowed: bool,
    pub grants_task_authority: bool,
    pub checked_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<HarnessSelectionBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial: Option<LaunchBindingDenial>,
}

/// Explicit selection inputs evaluated against live discovery at launch time (#88).
#[derive(Debug, Clone, Default)]
pub struct LaunchSelectionRequest {
    pub repo_routing: Option<AgentRoutingConfig>,
    pub explicit_harness: Option<String>,
    pub explicit_model: Option<String>,
    pub explicit_account: Option<String>,
    pub required_egress_scope: Option<EgressScope>,
    pub pincher_provider_egress: Option<EgressScope>,
    pub pincher_configured_model: Option<String>,
    pub expected_binding_fingerprint: Option<String>,
    pub expected_route: Option<HarnessRoute>,
    pub active_session_binding: Option<HarnessRoute>,
}

/// Full offline discovery report returned by `pincher harnesses` and
/// `/v1/orchestration`, backwards-compatible with `available_harnesses`,
/// `signed_in`, and `quota_buckets` (#88, #60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessDiscoveryReport {
    pub schema_version: String,
    pub observed_at: DateTime<Utc>,
    pub offline: bool,
    pub credentials_read: bool,
    pub sign_in_attempted: bool,
    pub login_probe_performed: bool,
    pub harnesses: Vec<HarnessDiscoveryEntry>,
    pub available_harnesses: Vec<AvailableHarness>,
    pub signed_in: BTreeMap<String, Option<bool>>,
    pub quota_buckets: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_check: Option<LaunchBindingCheck>,
}

/// Parse repeatable `HARNESS=ACCOUNT` non-secret authorized account listings
/// (used by CLI/API callers that already hold an authorized account catalog).
pub fn parse_authorized_account_declarations(
    specs: &[String],
) -> Result<BTreeMap<CanonicalHarness, HarnessAccountListing>, RoutingConfigError> {
    let mut map: BTreeMap<CanonicalHarness, HarnessAccountListing> = BTreeMap::new();
    for raw in specs {
        let Some((raw_harness, raw_account)) = raw.split_once('=') else {
            return Err(RoutingConfigError::InvalidRouting(
                "authorized account declaration must use `HARNESS=ACCOUNT` format".to_string(),
            ));
        };
        let Some(harness) = CanonicalHarness::parse(raw_harness) else {
            return Err(RoutingConfigError::UnsupportedHarness {
                harness: raw_harness.trim().to_string(),
            });
        };
        let account = validate_account_label(raw_account)?;
        let entry = map.entry(harness).or_default();
        if !entry.available_accounts.contains(&account) {
            entry.available_accounts.push(account);
        }
    }
    Ok(map)
}

/// Discover all canonical local harnesses strictly offline without reading
/// credentials or signing anyone in (#88).
pub fn discover_local_harnesses(options: &HarnessDiscoveryOptions) -> HarnessDiscoveryReport {
    let login_probe_performed = !options.login_probes.is_empty();
    let discovery_mode = if login_probe_performed {
        "explicit_login_probe".to_string()
    } else {
        "offline_passive".to_string()
    };

    let mut harnesses = Vec::with_capacity(CanonicalHarness::all().len());
    let mut available_harnesses = Vec::with_capacity(CanonicalHarness::all().len());
    let mut signed_in = BTreeMap::new();

    for harness in CanonicalHarness::all() {
        let executable = if harness == CanonicalHarness::Pincher {
            HarnessExecutableInfo {
                installed: true,
                builtin: true,
                binary_name: Some("pincher".to_string()),
                resolved_path: std::env::current_exe()
                    .ok()
                    .map(|p| p.display().to_string()),
                reason: None,
            }
        } else {
            let resolved = harness.executable_in_path(options.path_env.as_deref());
            let installed = resolved.is_some();
            let bin_name = harness.executable_name().map(str::to_string);
            HarnessExecutableInfo {
                installed,
                builtin: false,
                binary_name: bin_name.clone(),
                resolved_path: resolved.map(|p| p.display().to_string()),
                reason: (!installed).then(|| {
                    format!(
                        "CLI `{}` not found on absolute PATH",
                        bin_name.as_deref().unwrap_or(harness.as_str())
                    )
                }),
            }
        };

        let mut supported_models: Vec<String> = harness
            .supported_models()
            .iter()
            .map(|m| (*m).to_string())
            .collect();
        if harness == CanonicalHarness::Pincher
            && let Some(ref configured) = options.pincher_configured_model
        {
            let trimmed = configured.trim();
            if !trimmed.is_empty() && !supported_models.iter().any(|m| m == trimmed) {
                supported_models.push(trimmed.to_string());
            }
        }

        let declared_listing = options.declared_accounts.get(&harness);
        let listing_supported = declared_listing.is_some();
        let probe_entry = options.login_probes.get(&harness).copied();
        if let Some(status) = probe_entry {
            signed_in.insert(harness.as_str().to_string(), status);
        }

        let account_availability = if let Some(listing) = declared_listing {
            let valid_accounts: Vec<String> = listing
                .available_accounts
                .iter()
                .filter_map(|a| validate_account_label(a).ok())
                .collect();
            let valid_selected = listing
                .selected_account
                .as_deref()
                .and_then(|a| validate_account_label(a).ok());
            let (state, reason) = if !executable.installed {
                (
                    AccountAvailabilityState::Unavailable,
                    Some("CLI executable is not installed on PATH".to_string()),
                )
            } else if probe_entry == Some(Some(false)) {
                (
                    AccountAvailabilityState::Unconfigured,
                    Some(
                        "CLI is installed but login status probe reported signed out or unconfigured"
                            .to_string(),
                    ),
                )
            } else if valid_accounts.is_empty() {
                (
                    AccountAvailabilityState::Unavailable,
                    Some("authorized account listing contains no available accounts".to_string()),
                )
            } else {
                (
                    AccountAvailabilityState::Available,
                    Some(
                        "authorized non-secret account listing supplied; neither listing nor login status is a task grant"
                            .to_string(),
                    ),
                )
            };
            HarnessAccountAvailability {
                state,
                listing_supported: true,
                available_accounts: valid_accounts,
                selected_account: valid_selected,
                login_probe_performed: probe_entry.is_some(),
                grants_task_authority: false,
                reason,
            }
        } else {
            let (state, reason) = match probe_entry {
                None => (
                    AccountAvailabilityState::Unknown,
                    Some(if executable.installed {
                        "harness offers no authorized offline account listing; passive discovery does not read credentials or sign in"
                            .to_string()
                    } else {
                        "CLI not installed on PATH; account availability unknown without reading credentials"
                            .to_string()
                    }),
                ),
                Some(Some(true)) => (
                    AccountAvailabilityState::Available,
                    Some(
                        "active login observed via exit status only; harness offers no authorized account listing and login status is not a task grant"
                            .to_string(),
                    ),
                ),
                Some(Some(false)) => (
                    AccountAvailabilityState::Unconfigured,
                    Some(
                        "CLI is installed but unconfigured or signed out (login status exited non-zero)"
                            .to_string(),
                    ),
                ),
                Some(None) => (
                    AccountAvailabilityState::Unknown,
                    Some(if executable.installed {
                        "harness offers no authorized account listing or login probe was inconclusive; preserving unknown"
                            .to_string()
                    } else {
                        "CLI not installed on PATH; login status not probed".to_string()
                    }),
                ),
            };
            HarnessAccountAvailability {
                state,
                listing_supported: false,
                available_accounts: Vec::new(),
                selected_account: None,
                login_probe_performed: probe_entry.is_some(),
                grants_task_authority: false,
                reason,
            }
        };

        let has_usage_bucket = options.quota_buckets.as_ref().is_some_and(|buckets| {
            buckets
                .iter()
                .any(|b| b.get("harness").and_then(|v| v.as_str()) == Some(harness.as_str()))
        });
        let account_freshness = if account_availability.listing_supported
            || account_availability.login_probe_performed
        {
            HostFreshness::Fresh
        } else {
            HostFreshness::Unknown
        };
        let usage_freshness = if has_usage_bucket {
            HostFreshness::Fresh
        } else {
            HostFreshness::Unknown
        };

        let freshness = HarnessObservedFreshness {
            executable_freshness: HostFreshness::Fresh,
            account_freshness,
            usage_freshness,
            observed_at: options.observed_at,
            discovery_mode: discovery_mode.clone(),
            usage_source: has_usage_bucket
                .then(|| options.usage_source.clone())
                .flatten(),
            usage_observed_at: has_usage_bucket
                .then(|| options.usage_observed_at.unwrap_or(options.observed_at)),
        };

        let capabilities = HarnessCapabilities {
            supported_models,
            supports_explicit_model_selection: true,
            supports_account_selection: true,
            supports_authorized_account_listing: listing_supported,
            supports_login_status_probe: harness != CanonicalHarness::Pincher,
            supports_local_only_egress: harness.supports_local_only_egress(),
            supports_remote_egress: true,
        };

        available_harnesses.push(AvailableHarness {
            id: harness.as_str().to_string(),
            label: harness.label().to_string(),
            models: harness
                .default_models()
                .iter()
                .map(|m| (*m).to_string())
                .collect(),
            available: executable.installed,
            unavailable_reason: (!executable.installed).then(|| "CLI not found on PATH".into()),
            quota_remaining_pct: None,
        });

        harnesses.push(HarnessDiscoveryEntry {
            id: harness.as_str().to_string(),
            label: harness.label().to_string(),
            executable,
            capabilities,
            account_availability,
            freshness,
            quota_remaining_pct: None,
        });
    }

    HarnessDiscoveryReport {
        schema_version: HARNESS_DISCOVERY_SCHEMA_V1.to_string(),
        observed_at: options.observed_at,
        offline: !login_probe_performed,
        credentials_read: false,
        sign_in_attempted: false,
        login_probe_performed,
        harnesses,
        available_harnesses,
        signed_in,
        quota_buckets: options.quota_buckets.clone(),
        selection_check: None,
    }
}

fn deny_launch(
    checked_at: DateTime<Utc>,
    code: LaunchBindingDenialCode,
    message: impl Into<String>,
    mismatched_fields: Vec<String>,
) -> LaunchBindingCheck {
    LaunchBindingCheck {
        schema_version: LAUNCH_BINDING_SCHEMA_V1.to_string(),
        allowed: false,
        grants_task_authority: false,
        checked_at,
        binding: None,
        denial: Some(LaunchBindingDenial {
            code,
            message: redact_secrets(&message.into()),
            mismatched_fields,
        }),
    }
}

/// Re-verify an explicit `(harness, model, account)` selection against live
/// discovery at launch time (#88).
///
/// Fails closed with a clear, actionable reason and zero dispatch on:
/// - unsupported harness or secret-shaped account label
/// - attempted mutation of an active running session's binding
/// - local-only egress routed to a remote harness or hosted endpoint
/// - missing CLI executable on `PATH`
/// - unsupported model for the selected harness
/// - unavailable or unverifiable explicit account (never silently switches accounts)
/// - selection changed between discovery and launch (`expected_route` / `expected_binding_fingerprint`)
pub fn verify_launch_binding(
    request: &LaunchSelectionRequest,
    discovery: &HarnessDiscoveryReport,
) -> LaunchBindingCheck {
    let checked_at = discovery.observed_at;
    let primary = request
        .repo_routing
        .as_ref()
        .and_then(|r| r.primary.as_ref());

    let explicit_harness = request
        .explicit_harness
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_model = request
        .explicit_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_account = request
        .explicit_account
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (raw_harness, route_source) = if let Some(h) = explicit_harness {
        (h.to_string(), RouteSource::ExplicitRequest)
    } else if let Some(p) = primary {
        (p.harness.clone(), RouteSource::RepoConfig)
    } else {
        ("pincher".to_string(), RouteSource::Default)
    };

    let Some(canonical) = CanonicalHarness::parse(&raw_harness) else {
        return deny_launch(
            checked_at,
            LaunchBindingDenialCode::UnsupportedHarness,
            format!(
                "unsupported harness `{}` (canonical lineup: antigravity, claude, codex, pincher)",
                raw_harness
            ),
            vec!["harness".to_string()],
        );
    };

    let same_as_primary =
        primary.is_some_and(|p| CanonicalHarness::parse(&p.harness) == Some(canonical));

    let model = if let Some(m) = explicit_model {
        m.to_string()
    } else if same_as_primary {
        primary
            .map(|p| p.model.trim().to_string())
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| canonical.default_models()[0].to_string())
    } else if canonical == CanonicalHarness::Pincher {
        request
            .pincher_configured_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or(canonical.default_models()[0])
            .to_string()
    } else {
        canonical.default_models()[0].to_string()
    };

    let raw_account = if let Some(a) = explicit_account {
        Some(a.to_string())
    } else if same_as_primary {
        primary.and_then(|p| p.account.clone())
    } else {
        None
    };

    let account = match raw_account {
        Some(raw) => match validate_account_label(&raw) {
            Ok(clean) => Some(clean),
            Err(err) => {
                return deny_launch(
                    checked_at,
                    LaunchBindingDenialCode::InvalidAccountLabel,
                    err.to_string(),
                    vec!["account".to_string()],
                );
            }
        },
        None => None,
    };

    // Never mutate an active running session's harness, model, or account.
    if let Some(ref active) = request.active_session_binding {
        let mut mismatched = Vec::new();
        if !active.harness.eq_ignore_ascii_case(canonical.as_str()) {
            mismatched.push("harness".to_string());
        }
        if active.model.trim() != model {
            mismatched.push("model".to_string());
        }
        if active.account.as_deref() != account.as_deref() {
            mismatched.push("account".to_string());
        }
        if !mismatched.is_empty() {
            return deny_launch(
                checked_at,
                LaunchBindingDenialCode::RunningSessionSelectionImmutable,
                format!(
                    "cannot mutate running session binding on [{}]; active session remains bound to {}/{}{}",
                    mismatched.join(", "),
                    active.harness,
                    active.model,
                    active
                        .account
                        .as_deref()
                        .map(|a| format!("@{a}"))
                        .unwrap_or_default()
                ),
                mismatched,
            );
        }
    }

    // Never move local-only input to a remote harness or hosted endpoint.
    let egress_scope = if canonical == CanonicalHarness::Pincher {
        request
            .pincher_provider_egress
            .unwrap_or(EgressScope::Hosted)
    } else {
        EgressScope::Hosted
    };
    if request.required_egress_scope == Some(EgressScope::LocalOnly) {
        if !canonical.supports_local_only_egress() {
            return deny_launch(
                checked_at,
                LaunchBindingDenialCode::LocalOnlyEgressViolation,
                format!(
                    "refusing to move local-only input to remote harness `{}`; use local-only `pincher` with a loopback endpoint",
                    canonical.as_str()
                ),
                vec!["egress_scope".to_string(), "harness".to_string()],
            );
        }
        if egress_scope != EgressScope::LocalOnly {
            return deny_launch(
                checked_at,
                LaunchBindingDenialCode::LocalOnlyEgressViolation,
                format!(
                    "refusing to move local-only input to hosted provider endpoint (egress_scope={})",
                    egress_scope.as_str()
                ),
                vec!["egress_scope".to_string()],
            );
        }
    }

    let Some(entry) = discovery
        .harnesses
        .iter()
        .find(|h| CanonicalHarness::parse(&h.id) == Some(canonical))
    else {
        return deny_launch(
            checked_at,
            LaunchBindingDenialCode::HarnessCliMissing,
            format!(
                "harness `{}` is missing from live discovery",
                canonical.as_str()
            ),
            vec!["harness".to_string()],
        );
    };

    // 1. Live executable presence check.
    if !entry.executable.installed {
        let bin = entry
            .executable
            .binary_name
            .as_deref()
            .unwrap_or(canonical.as_str());
        return deny_launch(
            checked_at,
            LaunchBindingDenialCode::HarnessCliMissing,
            format!(
                "harness `{}` executable `{bin}` is not installed on absolute PATH; install `{bin}` or select an installed harness",
                canonical.as_str()
            ),
            vec!["executable".to_string()],
        );
    }

    // 2. Supported model check.
    let mut extra_models = Vec::new();
    if canonical == CanonicalHarness::Pincher
        && let Some(ref configured) = request.pincher_configured_model
        && !configured.trim().is_empty()
    {
        extra_models.push(configured.trim().to_string());
    }
    let model_supported = entry
        .capabilities
        .supported_models
        .iter()
        .any(|m| m == &model)
        || canonical.supports_model_with_extras(&model, &extra_models);
    if !model_supported {
        return deny_launch(
            checked_at,
            LaunchBindingDenialCode::UnsupportedModel,
            format!(
                "model `{model}` is not supported by harness `{}` (supported models: {})",
                canonical.as_str(),
                entry.capabilities.supported_models.join(", ")
            ),
            vec!["model".to_string()],
        );
    }

    // 3. Explicit account availability & signed-out check (never silently switches accounts).
    if let Some(ref requested_account) = account {
        if !entry.account_availability.listing_supported {
            return deny_launch(
                checked_at,
                LaunchBindingDenialCode::AccountUnavailable,
                format!(
                    "account `{requested_account}` cannot be verified for harness `{}` because account availability is `{}` (no authorized account listing); refusing to assume availability or silently switch accounts",
                    canonical.as_str(),
                    entry.account_availability.state.as_str()
                ),
                vec!["account".to_string()],
            );
        }
        if !entry
            .account_availability
            .available_accounts
            .iter()
            .any(|a| a == requested_account)
        {
            let avail_summary = if entry.account_availability.available_accounts.is_empty() {
                "none".to_string()
            } else {
                entry.account_availability.available_accounts.join(", ")
            };
            return deny_launch(
                checked_at,
                LaunchBindingDenialCode::AccountUnavailable,
                format!(
                    "requested account `{requested_account}` is unavailable for harness `{}` (available accounts: {avail_summary}); refusing to silently switch accounts",
                    canonical.as_str()
                ),
                vec!["account".to_string()],
            );
        }
        if matches!(
            entry.account_availability.state,
            AccountAvailabilityState::Unavailable | AccountAvailabilityState::Unconfigured
        ) {
            return deny_launch(
                checked_at,
                LaunchBindingDenialCode::AccountUnavailable,
                format!(
                    "account `{requested_account}` on harness `{}` is {}: {}",
                    canonical.as_str(),
                    entry.account_availability.state.as_str(),
                    entry
                        .account_availability
                        .reason
                        .as_deref()
                        .unwrap_or("account is not ready to run")
                ),
                vec!["account".to_string()],
            );
        }
    } else if matches!(
        entry.account_availability.state,
        AccountAvailabilityState::Unavailable | AccountAvailabilityState::Unconfigured
    ) {
        return deny_launch(
            checked_at,
            LaunchBindingDenialCode::AccountUnavailable,
            format!(
                "harness `{}` is installed but {}: {}",
                canonical.as_str(),
                entry.account_availability.state.as_str(),
                entry
                    .account_availability
                    .reason
                    .as_deref()
                    .unwrap_or("no active account available")
            ),
            vec!["account".to_string()],
        );
    }

    let executable_path = entry.executable.resolved_path.clone();
    let binding_fingerprint = HarnessSelectionBinding::compute_fingerprint(
        canonical.as_str(),
        &model,
        account.as_deref(),
        executable_path.as_deref(),
        egress_scope,
    );

    // 4. Changed selection between discovery and launch.
    let mut drift_fields = Vec::new();
    if let Some(ref expected) = request.expected_route {
        if !expected.harness.eq_ignore_ascii_case(canonical.as_str()) {
            drift_fields.push("harness".to_string());
        }
        if expected.model.trim() != model {
            drift_fields.push("model".to_string());
        }
        if expected.account.as_deref() != account.as_deref() {
            drift_fields.push("account".to_string());
        }
    }
    if let Some(ref exp_fp) = request.expected_binding_fingerprint {
        let trimmed = exp_fp.trim();
        if !trimmed.is_empty() && trimmed != binding_fingerprint {
            drift_fields.push("binding_fingerprint".to_string());
        }
    }
    if !drift_fields.is_empty() {
        return deny_launch(
            checked_at,
            LaunchBindingDenialCode::SelectionChangedBeforeLaunch,
            format!(
                "selection changed between discovery and launch on [{}] (current binding: {}/{}{} -> {}); re-discover and confirm selection before launching",
                drift_fields.join(", "),
                canonical.as_str(),
                model,
                account
                    .as_deref()
                    .map(|a| format!("@{a}"))
                    .unwrap_or_default(),
                binding_fingerprint
            ),
            drift_fields,
        );
    }

    LaunchBindingCheck {
        schema_version: LAUNCH_BINDING_SCHEMA_V1.to_string(),
        allowed: true,
        grants_task_authority: false,
        checked_at,
        binding: Some(HarnessSelectionBinding {
            schema_version: LAUNCH_BINDING_SCHEMA_V1.to_string(),
            harness: canonical.as_str().to_string(),
            model,
            account,
            executable_path,
            egress_scope,
            route_source,
            binding_fingerprint,
            observed_at: checked_at,
            grants_task_authority: false,
        }),
        denial: None,
    }
}
