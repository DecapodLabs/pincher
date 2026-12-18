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

use crate::host_contract::{HostRunState, RunDetail, redact_secrets};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use thiserror::Error;

pub const ORCHESTRATION_ENVELOPE_SCHEMA_V1: &str = "darkmatter.orchestration_envelope.v1";
pub const CONCISE_LIFECYCLE_SCHEMA_V1: &str = "darkmatter.lifecycle_card.v1";

/// Canonical harness lineup supported across Darkmatter, Amnion, and Pincher.
///
/// Deliberately excludes non-canonical bloat harnesses (e.g. opencode/pi/amp).
pub const CANONICAL_HARNESS_IDS: [&str; 4] = ["antigravity", "claude", "codex", "pincher"];

/// Canonical agent harness identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
            Self::Antigravity => &["gemini-2.5-pro", "gemini-2.5-flash"],
            Self::Claude => &["claude-sonnet-4-5", "claude-opus-4-1"],
            Self::Codex => &["gpt-5.3-codex", "o4-mini"],
            Self::Pincher => &[
                "meta/llama-3.3-70b-instruct",
                "deepseek-ai/deepseek-r1",
                "qwen/qwen2.5-coder-32b-instruct",
            ],
        }
    }

    pub const fn all() -> [Self; 4] {
        [Self::Antigravity, Self::Claude, Self::Codex, Self::Pincher]
    }
}

pub fn is_canonical_harness(id: &str) -> bool {
    CanonicalHarness::parse(id).is_some()
}

pub fn canonical_available_harnesses() -> Vec<AvailableHarness> {
    CanonicalHarness::all()
        .into_iter()
        .map(|h| AvailableHarness {
            id: h.as_str().to_string(),
            label: h.label().to_string(),
            models: h
                .default_models()
                .iter()
                .map(|m| (*m).to_string())
                .collect(),
            available: true,
            unavailable_reason: None,
            quota_remaining_pct: None,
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

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HarnessRoute {
    pub harness: String,
    pub model: String,
}

impl HarnessRoute {
    pub fn new(harness: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            harness: harness.into().trim().to_ascii_lowercase(),
            model: model.into().trim().to_string(),
        }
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
        Ok(canonical)
    }

    pub fn normalized(&self) -> Self {
        Self {
            harness: self.harness.trim().to_ascii_lowercase(),
            model: self.model.trim().to_string(),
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
            "`[agent.routing.{slot_name}]` must be a TOML table with `harness` and `model`"
        ))
    })?;
    for key in table.keys() {
        if key != "harness" && key != "model" {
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
    let route = HarnessRoute::new(harness, model);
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
    #[serde(default = "default_true_bool")]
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
                let pct = remaining.saturating_mul(100) / budget;
                Some(pct.min(100) as u8)
            }
            _ => None,
        };
        let remaining_pct = match (
            explicit_quota_remaining_pct.map(|p| p.min(100)),
            derived_pct,
        ) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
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
                        "Quota exhausted (0% remaining); wrap up immediately and hand off to {}/{}.",
                        target.harness, target.model
                    ),
                    None => "Quota exhausted (0% remaining); wrap up cleanly and report state."
                        .to_string(),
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
                        "Quota nearly exhausted ({}% remaining); checkpoint cleanly and hand off to {}/{}.",
                        remaining_pct.unwrap_or(0),
                        target.harness,
                        target.model
                    ),
                    None => format!(
                        "Quota nearly exhausted ({}% remaining); wrap up current unit cleanly.",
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
                    "Quota below 30% ({}% remaining); keep status concise and prepare handoff if needed.",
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
        for harness in &self.available_harnesses {
            if !is_canonical_harness(&harness.id) {
                return Err(RoutingConfigError::UnsupportedHarness {
                    harness: harness.id.clone(),
                });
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
                    None => "available".to_string(),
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
                out.push_str(&format!(" quota_remaining={pct}%"));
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
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let push_candidate = |candidates: &mut Vec<(String, HarnessRoute)>,
                          seen: &mut BTreeSet<(String, String)>,
                          tier: &str,
                          route: HarnessRoute| {
        let norm = route.normalized();
        if seen.insert((norm.harness.clone(), norm.model.clone())) {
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
            .unwrap_or("meta/llama-3.3-70b-instruct");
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

    let mut failover_attempts = Vec::new();
    for (idx, (tier, candidate)) in candidates.iter().enumerate() {
        match check_route_availability(candidate, available_harnesses, unavailable_harnesses) {
            Ok(harness_quota_pct) => {
                let remaining_fallback_chain: Vec<HarnessRoute> = candidates[idx + 1..]
                    .iter()
                    .map(|(_, r)| r.clone())
                    .collect();
                let next_available_fallback = remaining_fallback_chain
                    .iter()
                    .find(|r| {
                        check_route_availability(r, available_harnesses, unavailable_harnesses)
                            .is_ok()
                    })
                    .cloned();

                let existing_usage = envelope.and_then(|e| e.usage_posture.as_ref());
                let quota_pct = existing_usage
                    .and_then(|u| u.quota_remaining_pct)
                    .or(harness_quota_pct);
                let usage_posture = UsageBudgetPosture::evaluate(
                    existing_usage.and_then(|u| u.input_tokens),
                    existing_usage.and_then(|u| u.output_tokens),
                    existing_usage.and_then(|u| u.total_tokens),
                    existing_usage.and_then(|u| u.token_budget),
                    quota_pct,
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
                    crate::governed_run::MeteredValue::Unobserved { .. }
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
                    crate::governed_run::MeteredValue::Unobserved { .. }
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
