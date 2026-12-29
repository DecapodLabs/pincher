//! Capability-driven streaming model provider with typed model catalog
//! discovery, provider-native reasoning controls, run-bound egress enforcement,
//! typed error taxonomy, secret redaction, and deterministic fixture provider.

use crate::host_contract::{
    EgressScope, HostFreshness, MODEL_CATALOG_SCHEMA_VERSION, ModelAvailability,
    ModelCatalogSnapshot, ModelDescriptor, ProviderErrorDetail, ProviderErrorKind, ReasoningMode,
    RunInferenceBinding, redact_secrets_with_extra,
};
use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Maximum pagination pages when querying `GET <base_url>/models`.
const MAX_CATALOG_PAGES: usize = 4;
/// Maximum models retained per catalog discovery snapshot.
const MAX_CATALOG_MODELS: usize = 512;
/// Maximum Ollama local models probed via `POST /api/show`.
const MAX_OLLAMA_SHOW_PROBES: usize = 32;

/// Secret string wrapper that NEVER exposes plaintext in `Debug`, `Display`, or
/// serialization.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Typed provider error carrying `ProviderErrorKind`, `retryable`, and
/// secret-redacted message (#15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCallError {
    pub detail: ProviderErrorDetail,
}

impl ProviderCallError {
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            detail: ProviderErrorDetail {
                kind,
                retryable: kind.retryable(),
                message: message.into(),
                http_status: None,
            },
        }
    }

    pub fn with_http_status(mut self, status: u16) -> Self {
        self.detail.http_status = Some(status);
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.detail.retryable = retryable;
        self
    }
}

impl fmt::Display for ProviderCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[provider:{} retryable={}] {}",
            self.detail.kind.as_str(),
            self.detail.retryable,
            self.detail.message
        )
    }
}

impl std::error::Error for ProviderCallError {}

/// Normalized provider family used for capability & wire-format translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFamily {
    Ollama,
    NvidiaNim,
    OpenAi,
    OpenRouter,
    Custom,
}

pub fn provider_family(provider_name: &str) -> ProviderFamily {
    match provider_name.trim().to_ascii_lowercase().as_str() {
        "ollama" => ProviderFamily::Ollama,
        "nvidia" | "nvidia_nim" | "nvidia-nim" | "nim" => ProviderFamily::NvidiaNim,
        "openai" => ProviderFamily::OpenAi,
        "openrouter" => ProviderFamily::OpenRouter,
        _ => ProviderFamily::Custom,
    }
}

/// Returns true strictly for loopback URLs (`127.0.0.1`, `localhost`, `::1`).
pub fn is_loopback_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    match url.host_str().map(|h| h.to_ascii_lowercase()) {
        Some(h) if h == "localhost" || h == "127.0.0.1" || h == "::1" || h == "[::1]" => true,
        Some(h) if h.starts_with("127.") => h.parse::<std::net::Ipv4Addr>().is_ok(),
        _ => false,
    }
}

/// Derive effective network egress scope from provider name and endpoint URL.
pub fn derive_egress_scope(provider_name: &str, base_url: &str) -> EgressScope {
    if provider_family(provider_name) == ProviderFamily::Ollama || is_loopback_url(base_url) {
        EgressScope::LocalOnly
    } else {
        EgressScope::Hosted
    }
}

/// Safe public projection of the active provider configuration.
/// NEVER includes API key bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub configured: bool,
    pub provider_name: String,
    pub model: String,
    pub endpoint_host: String,
    pub key_source: String,
    pub is_fixture: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub egress_scope: EgressScope,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_revision: String,
}

/// Input payload for updating provider settings at runtime via CLI or
/// authenticated `POST /v1/provider`.
#[derive(Clone, Default, Deserialize)]
pub struct ProviderUpdateRequest {
    #[serde(alias = "provider")]
    pub provider_name: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub egress_scope: Option<EgressScope>,
    #[serde(default)]
    pub persist: bool,
}

impl fmt::Debug for ProviderUpdateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderUpdateRequest")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("reasoning_effort", &self.reasoning_effort)
            .field("egress_scope", &self.egress_scope)
            .field("persist", &self.persist)
            .finish()
    }
}

/// Persisted 0600 user-level provider configuration (stored strictly outside
/// repositories in `~/.config/pincher/provider.json`).
#[derive(Clone, Serialize, Deserialize)]
struct PersistedProviderConfig {
    provider_name: String,
    base_url: String,
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    egress_scope: Option<EgressScope>,
}

/// Runtime provider configuration held in memory.
#[derive(Clone)]
pub struct ProviderConfig {
    pub provider_name: String,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<SecretString>,
    pub key_source: String,
    pub timeout_secs: u64,
    pub stream: bool,
    pub reasoning_effort: Option<String>,
    pub egress_scope: EgressScope,
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("provider_name", &self.provider_name)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("key_source", &self.key_source)
            .field("timeout_secs", &self.timeout_secs)
            .field("stream", &self.stream)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("egress_scope", &self.egress_scope)
            .finish()
    }
}

impl ProviderConfig {
    /// Deterministic non-secret revision digest of the effective provider config.
    pub fn config_revision(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.provider_name.as_bytes());
        hasher.update(b"|");
        hasher.update(self.base_url.as_bytes());
        hasher.update(b"|");
        hasher.update(self.model.as_bytes());
        hasher.update(b"|");
        hasher.update(self.reasoning_effort.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"|");
        hasher.update(self.egress_scope.as_str().as_bytes());
        // Bind the selected profile or runtime generation, never key bytes.
        hasher.update(b"|");
        hasher.update(self.key_source.as_bytes());
        let hex = format!("{:x}", hasher.finalize());
        format!("cfg_{}", &hex[..16])
    }

    /// Build the run-bound effective inference binding for this configuration.
    pub fn inference_binding(&self) -> RunInferenceBinding {
        RunInferenceBinding {
            provider: self.provider_name.clone(),
            model: self.model.clone(),
            account: None,
            reasoning_effort: self.reasoning_effort.clone(),
            egress_scope: self.egress_scope,
            config_revision: self.config_revision(),
        }
    }

    /// Detect provider configuration from environment variables and optional
    /// user-level `~/.config/pincher/provider.json`.
    pub fn from_env() -> Option<Self> {
        let model_override = std::env::var("PINCHER_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let reasoning_override = std::env::var("PINCHER_REASONING_EFFORT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let selected = std::env::var("PINCHER_PROVIDER")
            .ok()
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty());
        let permits = |name: &str| {
            selected
                .as_deref()
                .is_none_or(|s| s.eq_ignore_ascii_case(name))
        };

        // Explicit account profiles must not silently fall back to another
        // configured account when missing, invalid or for a different provider.
        if std::env::var_os("PINCHER_PROVIDER_CONFIG").is_some_and(|s| !s.is_empty()) {
            let path = std::env::var("PINCHER_PROVIDER_CONFIG").ok()?;
            if !Path::new(path.trim()).is_absolute()
                || std::env::var_os("PINCHER_PROVIDER_URL").is_some_and(|s| !s.is_empty())
            {
                return None;
            }
            let profile = Self::load_user_config().ok()??;
            return permits(profile.provider_name.as_str()).then_some(profile);
        }

        // 1. Explicit PINCHER_PROVIDER_URL (+ optional PINCHER_API_KEY + PINCHER_MODEL).
        if let Ok(url) = std::env::var("PINCHER_PROVIDER_URL") {
            let trimmed_url = url.trim().to_string();
            if !trimmed_url.is_empty() {
                let api_key = std::env::var("PINCHER_API_KEY")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(SecretString::new);
                let model = model_override
                    .clone()
                    .unwrap_or_else(|| "gpt-4.1".to_string());
                let provider_name = std::env::var("PINCHER_PROVIDER")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "custom-openai-compatible".to_string());
                let egress_scope = derive_egress_scope(&provider_name, &trimmed_url);
                return Some(Self {
                    provider_name,
                    base_url: trimmed_url,
                    model,
                    key_source: if api_key.is_some() {
                        "env:PINCHER_API_KEY".to_string()
                    } else {
                        "none".to_string()
                    },
                    api_key,
                    timeout_secs: 90,
                    stream: true,
                    reasoning_effort: reasoning_override,
                    egress_scope,
                });
            }
        }

        // One ordered list of supported environment profiles.
        for (name, key, endpoint, model) in [
            (
                "nvidia",
                "NVIDIA_API_KEY",
                "https://integrate.api.nvidia.com/v1",
                "mistralai/mistral-large-4-1t-a52b",
            ),
            (
                "openai",
                "OPENAI_API_KEY",
                "https://api.openai.com/v1",
                "gpt-4.1",
            ),
            (
                "openrouter",
                "OPENROUTER_API_KEY",
                "https://openrouter.ai/api/v1",
                "anthropic/claude-sonnet-4",
            ),
        ] {
            if permits(name)
                && let Ok(value) = std::env::var(key)
                && !value.trim().is_empty()
            {
                return Some(Self {
                    provider_name: name.into(),
                    base_url: endpoint.into(),
                    model: model_override.unwrap_or_else(|| model.into()),
                    api_key: Some(SecretString::new(value.trim())),
                    key_source: format!("env:{key}"),
                    timeout_secs: 90,
                    stream: true,
                    reasoning_effort: reasoning_override,
                    egress_scope: EgressScope::Hosted,
                });
            }
        }

        if selected.as_deref() == Some("ollama") {
            return Some(Self {
                provider_name: "ollama".to_string(),
                base_url: "http://127.0.0.1:11434/v1".to_string(),
                model: model_override.unwrap_or_else(|| "qwen2.5-coder:14b".to_string()),
                api_key: None,
                key_source: "local:ollama".to_string(),
                timeout_secs: 120,
                stream: true,
                reasoning_effort: reasoning_override,
                egress_scope: EgressScope::LocalOnly,
            });
        }

        // Optional persisted user config (~/.config/pincher/provider.json).
        Self::load_user_config()
            .ok()
            .flatten()
            .filter(|p| permits(&p.provider_name))
    }

    pub fn user_config_path() -> Option<PathBuf> {
        if let Ok(override_path) = std::env::var("PINCHER_PROVIDER_CONFIG") {
            let trimmed = override_path.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return Some(
                    PathBuf::from(trimmed)
                        .join(".config")
                        .join("pincher")
                        .join("provider.json"),
                );
            }
        }
        dirs::config_dir().map(|p| p.join("pincher").join("provider.json"))
    }

    pub fn load_user_config() -> Result<Option<Self>> {
        let Some(path) = Self::user_config_path() else {
            return Ok(None);
        };
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let persisted: PersistedProviderConfig = serde_json::from_str(&raw)?;
        let egress_scope = persisted
            .egress_scope
            .unwrap_or_else(|| derive_egress_scope(&persisted.provider_name, &persisted.base_url));
        Ok(Some(Self {
            provider_name: persisted.provider_name,
            base_url: persisted.base_url,
            model: persisted.model,
            api_key: persisted
                .api_key
                .filter(|k| !k.trim().is_empty())
                .map(SecretString::new),
            key_source: format!(
                "user_config:{}",
                &format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))[..16]
            ),
            timeout_secs: 90,
            stream: true,
            reasoning_effort: persisted.reasoning_effort,
            egress_scope,
        }))
    }

    pub fn save_user_config(&self, target_override: Option<&Path>) -> Result<PathBuf> {
        let path = match target_override {
            Some(p) => p.to_path_buf(),
            None => Self::user_config_path()
                .ok_or_else(|| anyhow!("cannot resolve user config directory for provider.json"))?,
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let persisted = PersistedProviderConfig {
            provider_name: self.provider_name.clone(),
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.as_ref().map(|s| s.expose_secret().to_string()),
            reasoning_effort: self.reasoning_effort.clone(),
            egress_scope: Some(self.egress_scope),
        };
        let encoded = serde_json::to_string_pretty(&persisted)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, encoded)?;
        set_owner_only_permissions(&tmp)?;
        fs::rename(&tmp, &path)?;
        set_owner_only_permissions(&path)?;
        Ok(path)
    }

    pub fn status(&self) -> ProviderStatus {
        let configured = provider_family(&self.provider_name) == ProviderFamily::Ollama
            || self.api_key.as_ref().is_some_and(|k| !k.is_empty());
        ProviderStatus {
            configured,
            provider_name: self.provider_name.clone(),
            model: self.model.clone(),
            endpoint_host: extract_endpoint_host(&self.base_url),
            key_source: self.key_source.clone(),
            is_fixture: false,
            reasoning_effort: self.reasoning_effort.clone(),
            egress_scope: self.egress_scope,
            config_revision: self.config_revision(),
        }
    }

    pub fn apply_update(&mut self, update: ProviderUpdateRequest) -> Result<()> {
        let mut next = self.clone();
        next.apply_candidate(update)?;
        *self = next;
        Ok(())
    }

    fn apply_candidate(&mut self, update: ProviderUpdateRequest) -> Result<()> {
        let original = (self.provider_name.clone(), self.base_url.clone());
        if let Some(name) = update.provider_name
            && !name.trim().is_empty()
        {
            self.provider_name = name.trim().to_string();
        }
        if let Some(url) = update.base_url
            && !url.trim().is_empty()
        {
            let trimmed = url.trim().trim_end_matches('/').to_string();
            if provider_family(&self.provider_name) == ProviderFamily::Ollama
                && !is_loopback_url(&trimmed)
            {
                return Err(ProviderCallError::new(
                    ProviderErrorKind::CapabilityMismatch,
                    "OLLAMA_LOCAL_ONLY: ollama base_url must target loopback (127.0.0.1/localhost)",
                )
                .into());
            }
            self.base_url = trimmed;
        }
        if let Some(model) = update.model
            && !model.trim().is_empty()
        {
            self.model = model.trim().to_string();
        }
        if original.0 != self.provider_name || original.1 != self.base_url {
            self.api_key = None;
            self.key_source = "none".into();
        }
        if let Some(key) = update.api_key
            && !key.trim().is_empty()
        {
            self.api_key = Some(SecretString::new(key.trim().to_string()));
            self.key_source = format!("runtime_session:{}", ulid::Ulid::new());
        }
        if let Some(effort) = update.reasoning_effort {
            let trimmed = effort.trim();
            if trimmed.is_empty() {
                self.reasoning_effort = None;
            } else {
                self.reasoning_effort = Some(trimmed.to_ascii_lowercase());
            }
        }
        self.egress_scope = update
            .egress_scope
            .unwrap_or_else(|| derive_egress_scope(&self.provider_name, &self.base_url));
        if self.egress_scope == EgressScope::LocalOnly && !is_loopback_url(&self.base_url) {
            return Err(ProviderCallError::new(
                ProviderErrorKind::CapabilityMismatch,
                "LOCAL_ONLY_EGRESS_VIOLATION: cannot bind egress_scope=local_only to a non-loopback endpoint",
            )
            .into());
        }
        if update.persist {
            self.save_user_config(None)?;
        }
        Ok(())
    }
}

fn extract_endpoint_host(base_url: &str) -> String {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|u| {
            u.host_str().map(|host| match u.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_string(),
            })
        })
        .unwrap_or_else(|| "invalid-url".to_string())
}

fn extract_origin_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    trimmed
        .strip_suffix("/v1")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_string()
}

#[cfg(unix)]
fn set_owner_only_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_owner_only_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

// ---------------------------------------------------------------------------
// OpenAI-compatible chat/tool schema types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelToolCall {
    pub id: String,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Optional model thinking trace (strictly stripped before re-sending
    /// assistant tool-call turns back to providers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ModelToolCall>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: Some(content.into()),
            thinking: None,
            tool_call_id: None,
            name: None,
            tool_calls: Vec::new(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(content.into()),
            thinking: None,
            tool_call_id: None,
            name: None,
            tool_calls: Vec::new(),
        }
    }

    pub fn assistant(content: Option<String>, tool_calls: Vec<ModelToolCall>) -> Self {
        Self {
            role: "assistant".to_string(),
            content,
            thinking: None,
            tool_call_id: None,
            name: None,
            tool_calls,
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(content.into()),
            thinking: None,
            tool_call_id: Some(tool_call_id.into()),
            name: Some(name.into()),
            tool_calls: Vec::new(),
        }
    }
}

/// Exact-integer token usage reported by a model provider turn (#42).
/// Omitted fields remain `None` so metering records truthful `Unobserved` / `Incomplete`
/// instead of silently fabricating `0`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProviderTokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCompletion {
    pub content: String,
    pub tool_calls: Vec<ModelToolCall>,
    pub finish_reason: Option<String>,
    pub model: String,
    /// Optional exact-integer token usage reported by the provider (#42).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderTokenUsage>,
}

/// Run-bound execution options pinning effective provider/model/effort/egress (#15).
#[derive(Debug, Clone, Default)]
pub struct CompletionOptions {
    pub binding: Option<RunInferenceBinding>,
    pub required_egress_scope: Option<EgressScope>,
    pub known_model: Option<ModelDescriptor>,
}

pub type DeltaCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub type ProviderFuture<'a> = Pin<Box<dyn Future<Output = Result<ModelCompletion>> + Send + 'a>>;
pub type CatalogFuture<'a> = Pin<Box<dyn Future<Output = ModelCatalogSnapshot> + Send + 'a>>;

/// Streaming model provider abstraction used by Pincher's execution loop.
pub trait ModelProvider: Send + Sync {
    fn status(&self) -> ProviderStatus;
    fn is_fixture(&self) -> bool {
        false
    }
    fn complete<'a>(
        &'a self,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDefinition],
        cancelled: &'a AtomicBool,
        on_delta: Option<DeltaCallback>,
    ) -> ProviderFuture<'a>;

    fn complete_with_options<'a>(
        &'a self,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDefinition],
        cancelled: &'a AtomicBool,
        on_delta: Option<DeltaCallback>,
        _options: &'a CompletionOptions,
    ) -> ProviderFuture<'a> {
        self.complete(messages, tools, cancelled, on_delta)
    }

    fn discover_models(&self) -> CatalogFuture<'_> {
        let status = self.status();
        Box::pin(async move {
            let now = Utc::now();
            ModelCatalogSnapshot {
                schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
                provider: status.provider_name.clone(),
                egress_scope: status.egress_scope,
                manual_override_allowed: true,
                observed_freshness: if status.configured {
                    HostFreshness::Fresh
                } else {
                    HostFreshness::Unavailable
                },
                observed_at: now,
                models: if status.is_fixture {
                    vec![ModelDescriptor {
                        id: status.model.clone(),
                        display_label: format!("{} (fixture)", status.model),
                        provider: status.provider_name,
                        egress_scope: status.egress_scope,
                        reasoning_mode: ReasoningMode::None,
                        supported_efforts: Vec::new(),
                        supports_tools: Some(true),
                        supports_streaming: Some(true),
                        context_window: None,
                        max_output_tokens: None,
                        availability: ModelAvailability::Available,
                        observed_at: now,
                    }]
                } else {
                    Vec::new()
                },
                error: None,
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Reasoning capability inference & wire payload translation (#15)
// ---------------------------------------------------------------------------

/// Return documented reasoning capabilities strictly from known provider schemas
/// when no live catalog metadata is cached. Never invents unsupported levels.
pub fn infer_documented_reasoning_capability(
    provider_name: &str,
    model_id: &str,
) -> (ReasoningMode, Vec<String>) {
    let lower = model_id.trim().to_ascii_lowercase();
    match provider_family(provider_name) {
        ProviderFamily::NvidiaNim => {
            if lower.contains("glm")
                || lower.contains("qwen3")
                || lower.contains("qwq")
                || lower.contains("deepseek-r1")
                || lower.contains("deepseek-v3.1")
                || lower.contains("thinking")
            {
                (
                    ReasoningMode::BooleanThinking,
                    vec!["off".to_string(), "on".to_string()],
                )
            } else {
                (ReasoningMode::None, Vec::new())
            }
        }
        ProviderFamily::OpenAi | ProviderFamily::OpenRouter => {
            let base = lower.rsplit('/').next().unwrap_or(&lower);
            if base.starts_with("o1")
                || base.starts_with("o3")
                || base.starts_with("o4")
                || base.starts_with("gpt-5")
            {
                (
                    ReasoningMode::EffortLevels,
                    vec!["low".to_string(), "medium".to_string(), "high".to_string()],
                )
            } else {
                (ReasoningMode::None, Vec::new())
            }
        }
        ProviderFamily::Ollama | ProviderFamily::Custom => (ReasoningMode::None, Vec::new()),
    }
}

/// Translate ONLY supported reasoning controls into each provider's actual wire
/// payload, returning a typed `ProviderErrorKind::CapabilityMismatch` error if
/// the caller explicitly requests an unsupported reasoning effort.
pub fn apply_reasoning_to_payload(
    provider_name: &str,
    model: &str,
    requested_effort: Option<&str>,
    known_descriptor: Option<&ModelDescriptor>,
    body: &mut serde_json::Value,
) -> std::result::Result<(), ProviderCallError> {
    let Some(raw_effort) = requested_effort.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let norm = raw_effort.to_ascii_lowercase();
    let (mode, supported) = match known_descriptor {
        Some(desc) => (desc.reasoning_mode, desc.supported_efforts.clone()),
        None => infer_documented_reasoning_capability(provider_name, model),
    };

    let family = provider_family(provider_name);
    match mode {
        ReasoningMode::None => Err(ProviderCallError::new(
            ProviderErrorKind::CapabilityMismatch,
            format!(
                "CAPABILITY_MISMATCH: model `{model}` on provider `{provider_name}` does not support reasoning_effort `{raw_effort}`"
            ),
        )),
        ReasoningMode::BooleanThinking => {
            let enabled = match norm.as_str() {
                "on" | "true" | "enabled" => true,
                "off" | "false" | "disabled" => false,
                _ => {
                    return Err(ProviderCallError::new(
                        ProviderErrorKind::CapabilityMismatch,
                        format!(
                            "CAPABILITY_MISMATCH: model `{model}` supports boolean thinking (off/on), not effort level `{raw_effort}`"
                        ),
                    ));
                }
            };
            match family {
                ProviderFamily::Ollama => {
                    body["think"] = serde_json::Value::Bool(enabled);
                }
                ProviderFamily::NvidiaNim => {
                    body["chat_template_kwargs"] = serde_json::json!({
                        "enable_thinking": enabled
                    });
                }
                ProviderFamily::OpenAi | ProviderFamily::OpenRouter | ProviderFamily::Custom => {
                    if enabled {
                        body["reasoning"] = serde_json::json!({ "enabled": true });
                    } else {
                        body["reasoning"] = serde_json::json!({ "enabled": false });
                    }
                }
            }
            Ok(())
        }
        ReasoningMode::EffortLevels => {
            let is_off = matches!(norm.as_str(), "off" | "none" | "false");
            let allowed = supported.iter().any(|s| s.eq_ignore_ascii_case(&norm))
                || (is_off && supported.iter().any(|s| s.eq_ignore_ascii_case("off")));
            if !allowed {
                return Err(ProviderCallError::new(
                    ProviderErrorKind::CapabilityMismatch,
                    format!(
                        "CAPABILITY_MISMATCH: model `{model}` supports reasoning efforts {:?}, not `{raw_effort}`",
                        supported
                    ),
                ));
            }
            match family {
                ProviderFamily::Ollama => {
                    if is_off {
                        body["think"] = serde_json::Value::Bool(false);
                    } else {
                        body["think"] = serde_json::Value::String(norm);
                    }
                }
                ProviderFamily::OpenAi | ProviderFamily::OpenRouter | ProviderFamily::Custom => {
                    body["reasoning_effort"] = serde_json::Value::String(norm);
                }
                ProviderFamily::NvidiaNim => {
                    body["chat_template_kwargs"] = serde_json::json!({
                        "enable_thinking": !is_off
                    });
                }
            }
            Ok(())
        }
    }
}

/// Classify a non-2xx HTTP provider response into a typed, redacted
/// `ProviderCallError`.
pub fn classify_http_error(status: u16, body: &str, secret_slice: &[&str]) -> ProviderCallError {
    let safe_body: String = redact_secrets_with_extra(body, secret_slice)
        .chars()
        .take(1024)
        .collect();
    let lower = safe_body.to_ascii_lowercase();
    let kind = if status == 401 || status == 403 {
        ProviderErrorKind::AuthRequired
    } else if status == 429 {
        if lower.contains("insufficient_quota")
            || lower.contains("quota")
            || lower.contains("billing")
        {
            ProviderErrorKind::QuotaExhausted
        } else {
            ProviderErrorKind::RateLimited
        }
    } else if status == 402
        || lower.contains("insufficient_quota")
        || lower.contains("quota exceeded")
    {
        ProviderErrorKind::QuotaExhausted
    } else if status == 404 {
        ProviderErrorKind::ModelUnavailable
    } else if (status == 400 || status == 422)
        && (lower.contains("reasoning")
            || lower.contains("think")
            || lower.contains("unsupported")
            || lower.contains("capability"))
    {
        ProviderErrorKind::CapabilityMismatch
    } else if status == 408 || status == 504 {
        ProviderErrorKind::Timeout
    } else if status >= 500 {
        ProviderErrorKind::ModelUnavailable
    } else {
        ProviderErrorKind::InvalidOutput
    };

    let retryable = match kind {
        ProviderErrorKind::ModelUnavailable => status >= 500,
        other => other.retryable(),
    };

    ProviderCallError::new(
        kind,
        format!("provider returned HTTP {status}: {safe_body}"),
    )
    .with_http_status(status)
    .with_retryable(retryable)
}

/// Classify a transport-level reqwest error into a typed, redacted
/// `ProviderCallError`.
pub fn classify_transport_error(err: &reqwest::Error, secret_slice: &[&str]) -> ProviderCallError {
    let safe_msg = redact_secrets_with_extra(&err.to_string(), secret_slice);
    let kind = if err.is_timeout() {
        ProviderErrorKind::Timeout
    } else {
        ProviderErrorKind::ModelUnavailable
    };
    ProviderCallError::new(kind, format!("provider HTTP request failed: {safe_msg}"))
}

/// Live OpenAI-compatible HTTP + SSE streaming provider (NVIDIA NIM, OpenAI,
/// OpenRouter, custom OpenAI-compatible endpoints, or explicit local Ollama).
#[derive(Clone)]
pub struct OpenAiCompatibleProvider {
    config: Arc<Mutex<ProviderConfig>>,
    catalog_cache: Arc<Mutex<Option<ModelCatalogSnapshot>>>,
    http: reqwest::Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(config: ProviderConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(config.timeout_secs))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .context("failed to build HTTP client for provider")?;
        Ok(Self {
            config: Arc::new(Mutex::new(config)),
            catalog_cache: Arc::new(Mutex::new(None)),
            http,
        })
    }

    pub fn unconfigured() -> Result<Self> {
        Self::new(ProviderConfig {
            provider_name: "unconfigured".to_string(),
            base_url: "https://integrate.api.nvidia.com/v1".to_string(),
            model: "mistralai/mistral-large-4-1t-a52b".to_string(),
            api_key: None,
            key_source: "none".to_string(),
            timeout_secs: 90,
            stream: true,
            reasoning_effort: None,
            egress_scope: EgressScope::Hosted,
        })
    }

    pub fn from_env_or_unconfigured() -> Result<Self> {
        match ProviderConfig::from_env() {
            Some(cfg) => Self::new(cfg),
            None => Self::unconfigured(),
        }
    }

    pub fn update_config(&self, update: ProviderUpdateRequest) -> Result<ProviderStatus> {
        let mut guard = self
            .config
            .lock()
            .map_err(|_| anyhow!("provider config lock poisoned"))?;
        guard.apply_update(update)?;
        // Invalidate cached catalog when provider/base_url changes.
        if let Ok(mut cache) = self.catalog_cache.lock() {
            *cache = None;
        }
        Ok(guard.status())
    }

    pub fn snapshot_config(&self) -> ProviderConfig {
        self.config.lock().expect("provider config lock").clone()
    }

    pub fn cached_model_descriptor(&self, model_id: &str) -> Option<ModelDescriptor> {
        self.catalog_cache.lock().ok().and_then(|g| {
            g.as_ref()
                .and_then(|c| c.models.iter().find(|m| m.id == model_id).cloned())
        })
    }

    /// Discover actual models from the configured provider with bounded
    /// pagination/dedup and timeouts. Never fabricates models on error.
    pub async fn discover_catalog(&self) -> ModelCatalogSnapshot {
        let cfg = self.snapshot_config();
        let snapshot = match provider_family(&cfg.provider_name) {
            ProviderFamily::Ollama => self.discover_ollama_catalog(&cfg).await,
            _ => self.discover_openai_compatible_catalog(&cfg).await,
        };
        if let Ok(mut cache) = self.catalog_cache.lock() {
            *cache = Some(snapshot.clone());
        }
        snapshot
    }

    async fn discover_ollama_catalog(&self, cfg: &ProviderConfig) -> ModelCatalogSnapshot {
        let now = Utc::now();
        if !is_loopback_url(&cfg.base_url) {
            return ModelCatalogSnapshot {
                schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
                provider: cfg.provider_name.clone(),
                egress_scope: EgressScope::LocalOnly,
                manual_override_allowed: true,
                observed_freshness: HostFreshness::Unavailable,
                observed_at: now,
                models: Vec::new(),
                error: Some(ProviderErrorDetail {
                    kind: ProviderErrorKind::CapabilityMismatch,
                    retryable: false,
                    message:
                        "OLLAMA_LOCAL_ONLY: refusing non-loopback Ollama endpoint; must target 127.0.0.1 or localhost"
                            .to_string(),
                    http_status: None,
                }),
            };
        }

        let origin = extract_origin_base(&cfg.base_url);
        let tags_url = format!("{origin}/api/tags");
        let resp = match self
            .http
            .get(&tags_url)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => {
                let classified = classify_transport_error(&err, &[]);
                return ModelCatalogSnapshot {
                    schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
                    provider: cfg.provider_name.clone(),
                    egress_scope: EgressScope::LocalOnly,
                    manual_override_allowed: true,
                    observed_freshness: HostFreshness::Unavailable,
                    observed_at: now,
                    models: Vec::new(),
                    error: Some(classified.detail),
                };
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let classified = classify_http_error(status.as_u16(), &body, &[]);
            return ModelCatalogSnapshot {
                schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
                provider: cfg.provider_name.clone(),
                egress_scope: EgressScope::LocalOnly,
                manual_override_allowed: true,
                observed_freshness: HostFreshness::Unavailable,
                observed_at: now,
                models: Vec::new(),
                error: Some(classified.detail),
            };
        }

        let payload: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(err) => {
                return ModelCatalogSnapshot {
                    schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
                    provider: cfg.provider_name.clone(),
                    egress_scope: EgressScope::LocalOnly,
                    manual_override_allowed: true,
                    observed_freshness: HostFreshness::Unavailable,
                    observed_at: now,
                    models: Vec::new(),
                    error: Some(ProviderErrorDetail {
                        kind: ProviderErrorKind::InvalidOutput,
                        retryable: false,
                        message: format!("invalid JSON from Ollama /api/tags: {err}"),
                        http_status: None,
                    }),
                };
            }
        };

        let mut seen = BTreeSet::new();
        let mut descriptors = Vec::new();
        let raw_models = payload
            .get("models")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        for item in raw_models {
            if descriptors.len() >= MAX_OLLAMA_SHOW_PROBES {
                break;
            }
            let Some(name) = item
                .get("name")
                .or_else(|| item.get("model"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            // Local-only guarantee (honoring OLLAMA_NO_CLOUD=1): always exclude
            // cloud / remote Ollama models!
            if is_ollama_cloud_or_remote_entry(name, &item) {
                continue;
            }
            if !seen.insert(name.to_string()) {
                continue;
            }

            let show_info = self.probe_ollama_show(&origin, name).await;
            let (reasoning_mode, supported_efforts, supports_tools, context_window) =
                parse_ollama_show_capabilities(show_info.as_ref());

            descriptors.push(ModelDescriptor {
                id: name.to_string(),
                display_label: name.to_string(),
                provider: cfg.provider_name.clone(),
                egress_scope: EgressScope::LocalOnly,
                reasoning_mode,
                supported_efforts,
                supports_tools,
                supports_streaming: Some(true),
                context_window,
                max_output_tokens: None,
                availability: ModelAvailability::Available,
                observed_at: Utc::now(),
            });
        }

        descriptors.sort_by(|a, b| a.id.cmp(&b.id));

        ModelCatalogSnapshot {
            schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
            provider: cfg.provider_name.clone(),
            egress_scope: EgressScope::LocalOnly,
            manual_override_allowed: true,
            observed_freshness: HostFreshness::Fresh,
            observed_at: Utc::now(),
            models: descriptors,
            error: None,
        }
    }

    async fn probe_ollama_show(&self, origin: &str, model_name: &str) -> Option<serde_json::Value> {
        let url = format!("{origin}/api/show");
        let resp = self
            .http
            .post(&url)
            .timeout(Duration::from_secs(3))
            .json(&serde_json::json!({ "model": model_name, "name": model_name }))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<serde_json::Value>().await.ok()
    }

    async fn discover_openai_compatible_catalog(
        &self,
        cfg: &ProviderConfig,
    ) -> ModelCatalogSnapshot {
        let now = Utc::now();
        let secret_slice: Vec<&str> = cfg
            .api_key
            .as_ref()
            .map(|k| vec![k.expose_secret()])
            .unwrap_or_default();

        if cfg.provider_name == "unconfigured"
            || (cfg.egress_scope == EgressScope::Hosted
                && cfg.api_key.as_ref().is_none_or(SecretString::is_empty))
        {
            return ModelCatalogSnapshot {
                schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
                provider: cfg.provider_name.clone(),
                egress_scope: cfg.egress_scope,
                manual_override_allowed: true,
                observed_freshness: HostFreshness::Unavailable,
                observed_at: now,
                models: Vec::new(),
                error: Some(ProviderErrorDetail {
                    kind: ProviderErrorKind::AuthRequired,
                    retryable: false,
                    message: "model provider credentials are not configured".to_string(),
                    http_status: None,
                }),
            };
        }

        let base = cfg.base_url.trim_end_matches('/');
        let mut next_cursor: Option<String> = None;
        let mut seen = BTreeSet::new();
        let mut models = Vec::new();

        for _page in 0..MAX_CATALOG_PAGES {
            if models.len() >= MAX_CATALOG_MODELS {
                break;
            }
            let url = match next_cursor {
                Some(ref cur) => format!("{base}/models?after={cur}"),
                None => format!("{base}/models"),
            };
            let mut req = self.http.get(&url).timeout(Duration::from_secs(15));
            if let Some(ref key) = cfg.api_key {
                req = req.bearer_auth(key.expose_secret());
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(err) => {
                    let classified = classify_transport_error(&err, &secret_slice);
                    return ModelCatalogSnapshot {
                        schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
                        provider: cfg.provider_name.clone(),
                        egress_scope: cfg.egress_scope,
                        manual_override_allowed: true,
                        observed_freshness: HostFreshness::Unavailable,
                        observed_at: now,
                        models: Vec::new(),
                        error: Some(classified.detail),
                    };
                }
            };

            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                let classified = classify_http_error(status.as_u16(), &body, &secret_slice);
                return ModelCatalogSnapshot {
                    schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
                    provider: cfg.provider_name.clone(),
                    egress_scope: cfg.egress_scope,
                    manual_override_allowed: true,
                    observed_freshness: HostFreshness::Unavailable,
                    observed_at: now,
                    models: Vec::new(),
                    error: Some(classified.detail),
                };
            }

            let val: serde_json::Value = match resp.json().await {
                Ok(v) => v,
                Err(err) => {
                    return ModelCatalogSnapshot {
                        schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
                        provider: cfg.provider_name.clone(),
                        egress_scope: cfg.egress_scope,
                        manual_override_allowed: true,
                        observed_freshness: HostFreshness::Unavailable,
                        observed_at: now,
                        models: Vec::new(),
                        error: Some(ProviderErrorDetail {
                            kind: ProviderErrorKind::InvalidOutput,
                            retryable: false,
                            message: format!(
                                "invalid JSON from /models: {}",
                                redact_secrets_with_extra(&err.to_string(), &secret_slice)
                            ),
                            http_status: None,
                        }),
                    };
                }
            };

            let items = val
                .get("data")
                .and_then(|d| d.as_array())
                .or_else(|| val.get("models").and_then(|d| d.as_array()))
                .cloned()
                .unwrap_or_default();

            let mut last_item_id: Option<String> = None;
            for item in items {
                if models.len() >= MAX_CATALOG_MODELS {
                    break;
                }
                let Some(id) = item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                last_item_id = Some(id.to_string());
                if !seen.insert(id.to_string()) {
                    continue;
                }
                models.push(parse_openai_model_descriptor(cfg, id, &item, now));
            }

            let has_more = val
                .get("has_more")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let cursor = val
                .get("next_page")
                .or_else(|| val.get("last_id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(last_item_id);
            if has_more && cursor.is_some() && cursor != next_cursor {
                next_cursor = cursor;
            } else {
                break;
            }
        }

        models.sort_by(|a, b| a.id.cmp(&b.id));

        ModelCatalogSnapshot {
            schema_version: MODEL_CATALOG_SCHEMA_VERSION.to_string(),
            provider: cfg.provider_name.clone(),
            egress_scope: cfg.egress_scope,
            manual_override_allowed: true,
            observed_freshness: HostFreshness::Fresh,
            observed_at: Utc::now(),
            models,
            error: None,
        }
    }
}

fn is_ollama_cloud_or_remote_entry(name: &str, item: &serde_json::Value) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains(":cloud") || lower.ends_with("-cloud") || lower.contains("-cloud:") {
        return true;
    }
    if item
        .get("remote_model")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    if item
        .get("remote_host")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
    {
        return true;
    }
    false
}

fn parse_ollama_show_capabilities(
    show: Option<&serde_json::Value>,
) -> (ReasoningMode, Vec<String>, Option<bool>, Option<u64>) {
    let Some(val) = show else {
        return (ReasoningMode::None, Vec::new(), None, None);
    };

    let capabilities: Vec<String> = val
        .get("capabilities")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|c| c.as_str().map(|s| s.to_ascii_lowercase()))
                .collect()
        })
        .unwrap_or_default();

    let supports_tools = if capabilities.is_empty() {
        None
    } else {
        Some(capabilities.iter().any(|c| c == "tools"))
    };

    let thinking_values: Vec<String> = val
        .pointer("/thinking/values")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let (reasoning_mode, supported_efforts) = if !thinking_values.is_empty() {
        (ReasoningMode::EffortLevels, thinking_values)
    } else if capabilities.iter().any(|c| c == "thinking") {
        (
            ReasoningMode::BooleanThinking,
            vec!["off".to_string(), "on".to_string()],
        )
    } else {
        (ReasoningMode::None, Vec::new())
    };

    let context_window = val
        .get("model_info")
        .and_then(|m| m.as_object())
        .and_then(|obj| {
            obj.iter()
                .find(|(k, _)| k.ends_with(".context_length"))
                .and_then(|(_, v)| v.as_u64())
        });

    (
        reasoning_mode,
        supported_efforts,
        supports_tools,
        context_window,
    )
}

fn parse_openai_model_descriptor(
    cfg: &ProviderConfig,
    id: &str,
    item: &serde_json::Value,
    observed_at: chrono::DateTime<Utc>,
) -> ModelDescriptor {
    let display_label = item
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(id)
        .to_string();

    let supported_params: Vec<String> = item
        .get("supported_parameters")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.as_str().map(|s| s.to_ascii_lowercase()))
                .collect()
        })
        .unwrap_or_default();

    let explicit_efforts: Vec<String> = item
        .get("reasoning_effort_values")
        .or_else(|| item.pointer("/reasoning/efforts"))
        .or_else(|| item.pointer("/thinking/values"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.trim().to_ascii_lowercase()))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let (reasoning_mode, supported_efforts) = if !explicit_efforts.is_empty() {
        (ReasoningMode::EffortLevels, explicit_efforts)
    } else if item.pointer("/thinking/boolean").and_then(|v| v.as_bool()) == Some(true) {
        (
            ReasoningMode::BooleanThinking,
            vec!["off".to_string(), "on".to_string()],
        )
    } else if supported_params
        .iter()
        .any(|p| p == "reasoning_effort" || p == "reasoning")
    {
        (
            ReasoningMode::EffortLevels,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()],
        )
    } else {
        infer_documented_reasoning_capability(&cfg.provider_name, id)
    };

    let supports_tools = item
        .get("supports_tools")
        .and_then(|v| v.as_bool())
        .or_else(|| {
            if supported_params.is_empty() {
                None
            } else {
                Some(supported_params.iter().any(|p| p == "tools"))
            }
        });
    let supports_streaming = item
        .get("supports_streaming")
        .and_then(|v| v.as_bool())
        .or(Some(true));
    let context_window = item
        .get("context_window")
        .or_else(|| item.get("context_length"))
        .or_else(|| item.get("max_context_length"))
        .and_then(|v| v.as_u64());
    let max_output_tokens = item
        .get("max_output_tokens")
        .or_else(|| item.pointer("/top_provider/max_completion_tokens"))
        .and_then(|v| v.as_u64());

    ModelDescriptor {
        id: id.to_string(),
        display_label,
        provider: cfg.provider_name.clone(),
        egress_scope: cfg.egress_scope,
        reasoning_mode,
        supported_efforts,
        supports_tools,
        supports_streaming,
        context_window,
        max_output_tokens,
        availability: ModelAvailability::Available,
        observed_at,
    }
}

impl ModelProvider for OpenAiCompatibleProvider {
    fn status(&self) -> ProviderStatus {
        self.snapshot_config().status()
    }

    fn discover_models(&self) -> CatalogFuture<'_> {
        Box::pin(async move { self.discover_catalog().await })
    }

    fn complete<'a>(
        &'a self,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDefinition],
        cancelled: &'a AtomicBool,
        on_delta: Option<DeltaCallback>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            let defaults = CompletionOptions::default();
            self.complete_with_options(messages, tools, cancelled, on_delta, &defaults)
                .await
        })
    }

    fn complete_with_options<'a>(
        &'a self,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDefinition],
        cancelled: &'a AtomicBool,
        on_delta: Option<DeltaCallback>,
        options: &'a CompletionOptions,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            if cancelled.load(Ordering::Acquire) {
                return Err(ProviderCallError::new(
                    ProviderErrorKind::Cancelled,
                    "provider request cancelled",
                )
                .into());
            }

            let cfg = self.snapshot_config();

            // 1. Enforce run-bound inference binding: NEVER silently switch an
            //    active run's provider or egress scope!
            if let Some(ref bound) = options.binding {
                if bound.provider != cfg.provider_name
                    || bound.config_revision != cfg.config_revision()
                {
                    return Err(ProviderCallError::new(
                        ProviderErrorKind::CapabilityMismatch,
                        format!(
                            "RUN_BINDING_MISMATCH: active run is bound to provider `{}` (rev {}), refusing changed configuration for `{}`",
                            bound.provider, bound.config_revision, cfg.provider_name
                        ),
                    )
                    .into());
                }
                if bound.egress_scope == EgressScope::LocalOnly
                    && cfg.egress_scope == EgressScope::Hosted
                {
                    return Err(ProviderCallError::new(
                        ProviderErrorKind::CapabilityMismatch,
                        "LOCAL_ONLY_EGRESS_VIOLATION: refusing to send local_only run to a hosted provider",
                    )
                    .into());
                }
            }

            // 2. Enforce explicit required_egress_scope guard.
            if options.required_egress_scope == Some(EgressScope::LocalOnly)
                && cfg.egress_scope != EgressScope::LocalOnly
            {
                return Err(ProviderCallError::new(
                    ProviderErrorKind::CapabilityMismatch,
                    format!(
                        "LOCAL_ONLY_EGRESS_VIOLATION: provider `{}` ({}) is hosted, refusing local_only request",
                        cfg.provider_name,
                        extract_endpoint_host(&cfg.base_url)
                    ),
                )
                .into());
            }

            let effective_model = options
                .binding
                .as_ref()
                .map(|b| b.model.clone())
                .unwrap_or_else(|| cfg.model.clone());
            let effective_effort = options
                .binding
                .as_ref()
                .map(|b| b.reasoning_effort.clone())
                .unwrap_or_else(|| cfg.reasoning_effort.clone());

            // 3. Ollama local-only & no-cloud guard.
            if provider_family(&cfg.provider_name) == ProviderFamily::Ollama {
                if !is_loopback_url(&cfg.base_url) {
                    return Err(ProviderCallError::new(
                        ProviderErrorKind::CapabilityMismatch,
                        "OLLAMA_LOCAL_ONLY: refusing non-loopback Ollama endpoint",
                    )
                    .into());
                }
                let lower_model = effective_model.to_ascii_lowercase();
                if lower_model.contains(":cloud")
                    || lower_model.ends_with("-cloud")
                    || lower_model.contains("-cloud:")
                {
                    return Err(ProviderCallError::new(
                        ProviderErrorKind::CapabilityMismatch,
                        format!(
                            "OLLAMA_NO_CLOUD: refusing remote/cloud Ollama model `{effective_model}`"
                        ),
                    )
                    .into());
                }
            }

            if provider_family(&cfg.provider_name) != ProviderFamily::Ollama
                && cfg.api_key.as_ref().is_none_or(SecretString::is_empty)
            {
                return Err(ProviderCallError::new(
                    ProviderErrorKind::AuthRequired,
                    "model provider is not configured: set NVIDIA_API_KEY, OPENAI_API_KEY, OPENROUTER_API_KEY, PINCHER_PROVIDER_URL+PINCHER_API_KEY, or configure via POST /v1/provider",
                )
                .into());
            }

            let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));

            // Strip any `thinking` field when serializing assistant messages back into tool-call history!
            let serialized_messages: Vec<serde_json::Value> =
                messages.iter().map(serialize_openai_message).collect();

            let serialized_tools: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();

            let mut body = serde_json::json!({
                "model": effective_model,
                "messages": serialized_messages,
                "stream": cfg.stream,
                "temperature": 0.1,
            });
            if !serialized_tools.is_empty() {
                body["tools"] = serde_json::Value::Array(serialized_tools);
                body["tool_choice"] = serde_json::Value::String("auto".to_string());
            }

            // 4. Translate ONLY supported reasoning controls into provider wire payload.
            let known_desc = options
                .known_model
                .clone()
                .or_else(|| self.cached_model_descriptor(&effective_model));
            apply_reasoning_to_payload(
                &cfg.provider_name,
                &effective_model,
                effective_effort.as_deref(),
                known_desc.as_ref(),
                &mut body,
            )?;

            let secret_slice: Vec<&str> = cfg
                .api_key
                .as_ref()
                .map(|k| vec![k.expose_secret()])
                .unwrap_or_default();

            let mut req = self.http.post(&endpoint).json(&body);
            if let Some(ref key) = cfg.api_key {
                req = req.bearer_auth(key.expose_secret());
            }

            let response = req
                .send()
                .await
                .map_err(|e| anyhow::Error::new(classify_transport_error(&e, &secret_slice)))?;

            let status = response.status();
            if !status.is_success() {
                let err_body = response.text().await.unwrap_or_default();
                return Err(classify_http_error(status.as_u16(), &err_body, &secret_slice).into());
            }

            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if cfg.stream && content_type.contains("text/event-stream") {
                parse_sse_stream(
                    response,
                    &effective_model,
                    cancelled,
                    on_delta,
                    &secret_slice,
                )
                .await
            } else {
                let raw = response
                    .text()
                    .await
                    .map_err(|e| anyhow::Error::new(classify_transport_error(&e, &secret_slice)))?;
                if raw.trim_start().starts_with("data:") {
                    parse_sse_text_buffer(&raw, &effective_model, on_delta.as_ref())
                } else {
                    parse_non_streaming_json(
                        &raw,
                        &effective_model,
                        on_delta.as_ref(),
                        &secret_slice,
                    )
                }
            }
        })
    }
}

/// Serialize a `ChatMessage` for provider chat completion requests.
/// Intentionally strips `thinking` / `reasoning_content` before re-appending
/// assistant tool-call turns!
pub fn serialize_openai_message(msg: &ChatMessage) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "role".to_string(),
        serde_json::Value::String(msg.role.clone()),
    );
    if let Some(ref content) = msg.content {
        obj.insert(
            "content".to_string(),
            serde_json::Value::String(content.clone()),
        );
    } else if msg.tool_calls.is_empty() {
        obj.insert(
            "content".to_string(),
            serde_json::Value::String(String::new()),
        );
    }
    if let Some(ref id) = msg.tool_call_id {
        obj.insert(
            "tool_call_id".to_string(),
            serde_json::Value::String(id.clone()),
        );
    }
    if let Some(ref name) = msg.name {
        obj.insert("name".to_string(), serde_json::Value::String(name.clone()));
    }
    if !msg.tool_calls.is_empty() {
        let calls: Vec<serde_json::Value> = msg
            .tool_calls
            .iter()
            .map(|tc| {
                serde_json::json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.arguments_json,
                    }
                })
            })
            .collect();
        obj.insert("tool_calls".to_string(), serde_json::Value::Array(calls));
    }
    serde_json::Value::Object(obj)
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

async fn parse_sse_stream(
    response: reqwest::Response,
    default_model: &str,
    cancelled: &AtomicBool,
    on_delta: Option<DeltaCallback>,
    secret_slice: &[&str],
) -> Result<ModelCompletion> {
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut content = String::new();
    let mut partials: BTreeMap<usize, PartialToolCall> = BTreeMap::new();
    let mut finish_reason: Option<String> = None;
    let mut saw_done = false;
    let mut model_name = default_model.to_string();
    let mut usage: Option<ProviderTokenUsage> = None;

    while let Some(chunk_res) = stream.next().await {
        if cancelled.load(Ordering::Acquire) {
            return Err(ProviderCallError::new(
                ProviderErrorKind::Cancelled,
                "provider stream cancelled",
            )
            .into());
        }
        let bytes = chunk_res.map_err(|e| {
            anyhow::Error::new(ProviderCallError::new(
                ProviderErrorKind::StreamIncomplete,
                format!(
                    "provider stream error: {}",
                    redact_secrets_with_extra(&e.to_string(), secret_slice)
                ),
            ))
        })?;
        buffer.push_str(&String::from_utf8_lossy(&bytes));

        while let Some(newline_pos) = buffer.find('\n') {
            let line = buffer[..newline_pos].trim_end_matches('\r').to_string();
            buffer.drain(..=newline_pos);
            if process_sse_line(
                &line,
                &mut content,
                &mut partials,
                &mut finish_reason,
                &mut model_name,
                &mut usage,
                on_delta.as_ref(),
            ) {
                saw_done = true;
            }
        }
    }

    if !buffer.trim().is_empty()
        && process_sse_line(
            buffer.trim(),
            &mut content,
            &mut partials,
            &mut finish_reason,
            &mut model_name,
            &mut usage,
            on_delta.as_ref(),
        )
    {
        saw_done = true;
    }

    if !saw_done && finish_reason.is_none() && content.is_empty() && partials.is_empty() {
        return Err(ProviderCallError::new(
            ProviderErrorKind::StreamIncomplete,
            "provider SSE stream ended without [DONE] or completion payload",
        )
        .into());
    }

    Ok(finalize_completion(
        content,
        partials,
        finish_reason,
        model_name,
        usage,
    ))
}

fn parse_sse_text_buffer(
    raw: &str,
    default_model: &str,
    on_delta: Option<&DeltaCallback>,
) -> Result<ModelCompletion> {
    let mut content = String::new();
    let mut partials: BTreeMap<usize, PartialToolCall> = BTreeMap::new();
    let mut finish_reason: Option<String> = None;
    let mut model_name = default_model.to_string();
    let mut usage: Option<ProviderTokenUsage> = None;

    for line in raw.lines() {
        let _ = process_sse_line(
            line.trim_end_matches('\r'),
            &mut content,
            &mut partials,
            &mut finish_reason,
            &mut model_name,
            &mut usage,
            on_delta,
        );
    }
    Ok(finalize_completion(
        content,
        partials,
        finish_reason,
        model_name,
        usage,
    ))
}

fn parse_openai_usage(val: &serde_json::Value) -> Option<ProviderTokenUsage> {
    let usage_obj = val.get("usage")?.as_object()?;
    let input_tokens = usage_obj
        .get("prompt_tokens")
        .or_else(|| usage_obj.get("input_tokens"))
        .and_then(|v| v.as_u64());
    let output_tokens = usage_obj
        .get("completion_tokens")
        .or_else(|| usage_obj.get("output_tokens"))
        .and_then(|v| v.as_u64());
    let cached_input_tokens = usage_obj
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .or_else(|| usage_obj.get("cached_input_tokens"))
        .or_else(|| usage_obj.get("cache_read_input_tokens"))
        .and_then(|v| v.as_u64());
    let reasoning_tokens = usage_obj
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .or_else(|| usage_obj.get("reasoning_tokens"))
        .and_then(|v| v.as_u64());
    if input_tokens.is_none()
        && output_tokens.is_none()
        && cached_input_tokens.is_none()
        && reasoning_tokens.is_none()
    {
        return None;
    }
    Some(ProviderTokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        reasoning_tokens,
    })
}

fn process_sse_line(
    line: &str,
    content: &mut String,
    partials: &mut BTreeMap<usize, PartialToolCall>,
    finish_reason: &mut Option<String>,
    model_name: &mut String,
    usage: &mut Option<ProviderTokenUsage>,
    on_delta: Option<&DeltaCallback>,
) -> bool {
    let Some(data) = line.strip_prefix("data:") else {
        return false;
    };
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "[DONE]" {
        return true;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return false;
    };
    if let Some(m) = val.get("model").and_then(|v| v.as_str())
        && !m.is_empty()
    {
        *model_name = m.to_string();
    }
    if let Some(parsed_usage) = parse_openai_usage(&val) {
        *usage = Some(parsed_usage);
    }
    let Some(choice) = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
    else {
        return false;
    };
    if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
        *finish_reason = Some(fr.to_string());
    }
    let Some(delta) = choice.get("delta") else {
        return false;
    };
    if let Some(text) = delta.get("content").and_then(|v| v.as_str())
        && !text.is_empty()
    {
        content.push_str(text);
        if let Some(cb) = on_delta {
            cb(text);
        }
    }
    if let Some(calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for (fallback_idx, call) in calls.iter().enumerate() {
            let idx = call
                .get("index")
                .and_then(|v| v.as_u64())
                .map(|n| n as usize)
                .unwrap_or(fallback_idx);
            let entry = partials.entry(idx).or_default();
            if let Some(id) = call.get("id").and_then(|v| v.as_str())
                && !id.is_empty()
            {
                entry.id = id.to_string();
            }
            if let Some(func) = call.get("function") {
                if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                    entry.name.push_str(name);
                }
                if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                    entry.arguments.push_str(args);
                }
            }
        }
    }
    false
}

fn finalize_completion(
    content: String,
    partials: BTreeMap<usize, PartialToolCall>,
    finish_reason: Option<String>,
    model: String,
    usage: Option<ProviderTokenUsage>,
) -> ModelCompletion {
    let tool_calls = partials
        .into_iter()
        .enumerate()
        .map(|(i, (_, p))| ModelToolCall {
            id: if p.id.is_empty() {
                format!("call_{i}")
            } else {
                p.id
            },
            name: p.name,
            arguments_json: if p.arguments.trim().is_empty() {
                "{}".to_string()
            } else {
                p.arguments
            },
        })
        .collect();
    ModelCompletion {
        content,
        tool_calls,
        finish_reason,
        model,
        usage,
    }
}

fn parse_non_streaming_json(
    raw: &str,
    default_model: &str,
    on_delta: Option<&DeltaCallback>,
    secret_slice: &[&str],
) -> Result<ModelCompletion> {
    let val: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
        anyhow::Error::new(ProviderCallError::new(
            ProviderErrorKind::InvalidOutput,
            format!(
                "invalid JSON from provider: {} (body: {})",
                e,
                redact_secrets_with_extra(raw, secret_slice)
                    .chars()
                    .take(512)
                    .collect::<String>()
            ),
        ))
    })?;
    let model = val
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or(default_model)
        .to_string();
    let usage = parse_openai_usage(&val);
    let choice = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .ok_or_else(|| {
            anyhow::Error::new(ProviderCallError::new(
                ProviderErrorKind::InvalidOutput,
                "provider response contained no choices",
            ))
        })?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let message = choice.get("message").ok_or_else(|| {
        anyhow::Error::new(ProviderCallError::new(
            ProviderErrorKind::InvalidOutput,
            "provider choice contained no message",
        ))
    })?;
    let content = message
        .get("content")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if !content.is_empty()
        && let Some(cb) = on_delta
    {
        cb(&content);
    }
    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
        for (i, call) in calls.iter().enumerate() {
            let id = call
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("call_{i}"));
            let name = call
                .pointer("/function/name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let arguments_json = call
                .pointer("/function/arguments")
                .and_then(|v| v.as_str())
                .unwrap_or("{}")
                .to_string();
            tool_calls.push(ModelToolCall {
                id,
                name,
                arguments_json,
            });
        }
    }
    Ok(ModelCompletion {
        content,
        tool_calls,
        finish_reason,
        model,
        usage,
    })
}

// ---------------------------------------------------------------------------
// Deterministic scripted fixture provider for unit & integration tests
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum ScriptedTurn {
    Response {
        deltas: Vec<String>,
        tool_calls: Vec<ModelToolCall>,
    },
    /// Deterministic scripted turn carrying exact-integer provider token usage (#42).
    ResponseWithUsage {
        deltas: Vec<String>,
        tool_calls: Vec<ModelToolCall>,
        usage: ProviderTokenUsage,
    },
    Error(String),
    /// Sleep/wait cooperatively until cancelled or elapsed, then emit response.
    Delayed {
        delay_ms: u64,
        deltas: Vec<String>,
        tool_calls: Vec<ModelToolCall>,
    },
}

/// Deterministic fixture provider explicitly marked `is_fixture = true`.
#[derive(Debug, Clone)]
pub struct ScriptedProvider {
    turns: Arc<Mutex<Vec<ScriptedTurn>>>,
    seen_messages: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
    egress_scope: EgressScope,
}

impl ScriptedProvider {
    pub fn new(turns: Vec<ScriptedTurn>) -> Self {
        Self {
            turns: Arc::new(Mutex::new(turns)),
            seen_messages: Arc::new(Mutex::new(Vec::new())),
            egress_scope: EgressScope::LocalOnly,
        }
    }

    pub fn with_egress_scope(mut self, scope: EgressScope) -> Self {
        self.egress_scope = scope;
        self
    }

    pub fn push_turn(&self, turn: ScriptedTurn) {
        self.turns.lock().expect("turns lock").push(turn);
    }

    pub fn call_count(&self) -> usize {
        self.seen_messages.lock().expect("seen lock").len()
    }

    pub fn recorded_calls(&self) -> Vec<Vec<ChatMessage>> {
        self.seen_messages.lock().expect("seen lock").clone()
    }
}

impl ModelProvider for ScriptedProvider {
    fn status(&self) -> ProviderStatus {
        ProviderStatus {
            configured: true,
            provider_name: "scripted-fixture".to_string(),
            model: "fixture-v1".to_string(),
            endpoint_host: "in-memory".to_string(),
            key_source: "fixture".to_string(),
            is_fixture: true,
            reasoning_effort: None,
            egress_scope: self.egress_scope,
            config_revision: "cfg_fixture_v1".to_string(),
        }
    }

    fn is_fixture(&self) -> bool {
        true
    }

    fn complete<'a>(
        &'a self,
        messages: &'a [ChatMessage],
        _tools: &'a [ToolDefinition],
        cancelled: &'a AtomicBool,
        on_delta: Option<DeltaCallback>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            self.seen_messages
                .lock()
                .expect("seen lock")
                .push(messages.to_vec());

            let next_turn = {
                let mut guard = self.turns.lock().expect("turns lock");
                if guard.is_empty() {
                    None
                } else {
                    Some(guard.remove(0))
                }
            };

            let Some(turn) = next_turn else {
                return Ok(ModelCompletion {
                    content: "Completed.".to_string(),
                    tool_calls: Vec::new(),
                    finish_reason: Some("stop".to_string()),
                    model: "fixture-v1".to_string(),
                    usage: None,
                });
            };

            match turn {
                ScriptedTurn::Error(msg) => Err(anyhow!("{msg}")),
                ScriptedTurn::Response { deltas, tool_calls } => {
                    let mut content = String::new();
                    for delta in deltas {
                        if cancelled.load(Ordering::Acquire) {
                            return Err(ProviderCallError::new(
                                ProviderErrorKind::Cancelled,
                                "provider request cancelled",
                            )
                            .into());
                        }
                        content.push_str(&delta);
                        if let Some(ref cb) = on_delta {
                            cb(&delta);
                        }
                    }
                    Ok(ModelCompletion {
                        content,
                        tool_calls,
                        finish_reason: Some("stop".to_string()),
                        model: "fixture-v1".to_string(),
                        usage: None,
                    })
                }
                ScriptedTurn::ResponseWithUsage {
                    deltas,
                    tool_calls,
                    usage,
                } => {
                    let mut content = String::new();
                    for delta in deltas {
                        if cancelled.load(Ordering::Acquire) {
                            return Err(ProviderCallError::new(
                                ProviderErrorKind::Cancelled,
                                "provider request cancelled",
                            )
                            .into());
                        }
                        content.push_str(&delta);
                        if let Some(ref cb) = on_delta {
                            cb(&delta);
                        }
                    }
                    Ok(ModelCompletion {
                        content,
                        tool_calls,
                        finish_reason: Some("stop".to_string()),
                        model: "fixture-v1".to_string(),
                        usage: Some(usage),
                    })
                }
                ScriptedTurn::Delayed {
                    delay_ms,
                    deltas,
                    tool_calls,
                } => {
                    let steps = (delay_ms / 20).max(1);
                    for _ in 0..steps {
                        if cancelled.load(Ordering::Acquire) {
                            return Err(ProviderCallError::new(
                                ProviderErrorKind::Cancelled,
                                "provider request cancelled",
                            )
                            .into());
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    let mut content = String::new();
                    for delta in deltas {
                        if cancelled.load(Ordering::Acquire) {
                            return Err(ProviderCallError::new(
                                ProviderErrorKind::Cancelled,
                                "provider request cancelled",
                            )
                            .into());
                        }
                        content.push_str(&delta);
                        if let Some(ref cb) = on_delta {
                            cb(&delta);
                        }
                    }
                    Ok(ModelCompletion {
                        content,
                        tool_calls,
                        finish_reason: Some("stop".to_string()),
                        model: "fixture-v1".to_string(),
                        usage: None,
                    })
                }
            }
        })
    }
}
