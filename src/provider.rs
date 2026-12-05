//! OpenAI-compatible streaming model provider with tool calling, secret
//! redaction, runtime configuration, and a deterministic fixture provider.

use crate::host_contract::redact_secrets_with_extra;
use anyhow::{Context, Result, anyhow};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
}

/// Input payload for updating provider settings at runtime via CLI or
/// authenticated `POST /v1/provider`.
#[derive(Clone, Deserialize)]
pub struct ProviderUpdateRequest {
    #[serde(alias = "provider")]
    pub provider_name: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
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
            .finish()
    }
}

impl ProviderConfig {
    /// Detect provider configuration from environment variables and optional
    /// user-level `~/.config/pincher/provider.json`.
    pub fn from_env() -> Option<Self> {
        let model_override = std::env::var("PINCHER_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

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
                return Some(Self {
                    provider_name: "custom-openai-compatible".to_string(),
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
                });
            }
        }

        // 2. NVIDIA_API_KEY -> NVIDIA NIM endpoint.
        if let Ok(key) = std::env::var("NVIDIA_API_KEY") {
            let trimmed = key.trim().to_string();
            if !trimmed.is_empty() {
                return Some(Self {
                    provider_name: "nvidia".to_string(),
                    base_url: "https://integrate.api.nvidia.com/v1".to_string(),
                    model: model_override
                        .clone()
                        .unwrap_or_else(|| "mistralai/mistral-large-4-1t-a52b".to_string()),
                    api_key: Some(SecretString::new(trimmed)),
                    key_source: "env:NVIDIA_API_KEY".to_string(),
                    timeout_secs: 90,
                    stream: true,
                });
            }
        }

        // 3. OPENAI_API_KEY -> OpenAI endpoint.
        if let Ok(key) = std::env::var("OPENAI_API_KEY") {
            let trimmed = key.trim().to_string();
            if !trimmed.is_empty() {
                return Some(Self {
                    provider_name: "openai".to_string(),
                    base_url: "https://api.openai.com/v1".to_string(),
                    model: model_override
                        .clone()
                        .unwrap_or_else(|| "gpt-4.1".to_string()),
                    api_key: Some(SecretString::new(trimmed)),
                    key_source: "env:OPENAI_API_KEY".to_string(),
                    timeout_secs: 90,
                    stream: true,
                });
            }
        }

        // 4. OPENROUTER_API_KEY -> OpenRouter endpoint.
        if let Ok(key) = std::env::var("OPENROUTER_API_KEY") {
            let trimmed = key.trim().to_string();
            if !trimmed.is_empty() {
                return Some(Self {
                    provider_name: "openrouter".to_string(),
                    base_url: "https://openrouter.ai/api/v1".to_string(),
                    model: model_override
                        .clone()
                        .unwrap_or_else(|| "anthropic/claude-sonnet-4".to_string()),
                    api_key: Some(SecretString::new(trimmed)),
                    key_source: "env:OPENROUTER_API_KEY".to_string(),
                    timeout_secs: 90,
                    stream: true,
                });
            }
        }

        // 5. Local Ollama fallback ONLY when explicitly requested.
        if let Ok(provider) = std::env::var("PINCHER_PROVIDER")
            && provider.trim().eq_ignore_ascii_case("ollama")
        {
            return Some(Self {
                provider_name: "ollama".to_string(),
                base_url: "http://127.0.0.1:11434/v1".to_string(),
                model: model_override.unwrap_or_else(|| "qwen2.5-coder:14b".to_string()),
                api_key: None,
                key_source: "local:ollama".to_string(),
                timeout_secs: 120,
                stream: true,
            });
        }

        // 6. Optional persisted user config (~/.config/pincher/provider.json).
        Self::load_user_config().ok().flatten()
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
        Ok(Some(Self {
            provider_name: persisted.provider_name,
            base_url: persisted.base_url,
            model: persisted.model,
            api_key: persisted
                .api_key
                .filter(|k| !k.trim().is_empty())
                .map(SecretString::new),
            key_source: "user_config".to_string(),
            timeout_secs: 90,
            stream: true,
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
        let configured =
            self.provider_name == "ollama" || self.api_key.as_ref().is_some_and(|k| !k.is_empty());
        ProviderStatus {
            configured,
            provider_name: self.provider_name.clone(),
            model: self.model.clone(),
            endpoint_host: extract_endpoint_host(&self.base_url),
            key_source: self.key_source.clone(),
            is_fixture: false,
        }
    }

    pub fn apply_update(&mut self, update: ProviderUpdateRequest) -> Result<()> {
        if let Some(name) = update.provider_name
            && !name.trim().is_empty()
        {
            self.provider_name = name.trim().to_string();
        }
        if let Some(url) = update.base_url
            && !url.trim().is_empty()
        {
            self.base_url = url.trim().trim_end_matches('/').to_string();
        }
        if let Some(model) = update.model
            && !model.trim().is_empty()
        {
            self.model = model.trim().to_string();
        }
        if let Some(key) = update.api_key
            && !key.trim().is_empty()
        {
            self.api_key = Some(SecretString::new(key.trim().to_string()));
            self.key_source = "runtime_session".to_string();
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
            tool_call_id: None,
            name: None,
            tool_calls: Vec::new(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(content.into()),
            tool_call_id: None,
            name: None,
            tool_calls: Vec::new(),
        }
    }

    pub fn assistant(content: Option<String>, tool_calls: Vec<ModelToolCall>) -> Self {
        Self {
            role: "assistant".to_string(),
            content,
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
            tool_call_id: Some(tool_call_id.into()),
            name: Some(name.into()),
            tool_calls: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCompletion {
    pub content: String,
    pub tool_calls: Vec<ModelToolCall>,
    pub finish_reason: Option<String>,
    pub model: String,
}

pub type DeltaCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub type ProviderFuture<'a> = Pin<Box<dyn Future<Output = Result<ModelCompletion>> + Send + 'a>>;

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
}

/// Live OpenAI-compatible HTTP + SSE streaming provider (NVIDIA NIM, OpenAI,
/// OpenRouter, custom OpenAI-compatible endpoints, or explicit Ollama).
#[derive(Clone)]
pub struct OpenAiCompatibleProvider {
    config: Arc<Mutex<ProviderConfig>>,
    http: reqwest::Client,
}

impl OpenAiCompatibleProvider {
    pub fn new(config: ProviderConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .context("failed to build HTTP client for provider")?;
        Ok(Self {
            config: Arc::new(Mutex::new(config)),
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
        Ok(guard.status())
    }

    pub fn snapshot_config(&self) -> ProviderConfig {
        self.config.lock().expect("provider config lock").clone()
    }
}

impl ModelProvider for OpenAiCompatibleProvider {
    fn status(&self) -> ProviderStatus {
        self.snapshot_config().status()
    }

    fn complete<'a>(
        &'a self,
        messages: &'a [ChatMessage],
        tools: &'a [ToolDefinition],
        cancelled: &'a AtomicBool,
        on_delta: Option<DeltaCallback>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            if cancelled.load(Ordering::Acquire) {
                return Err(anyhow!("provider request cancelled"));
            }

            let cfg = self.snapshot_config();
            if cfg.provider_name != "ollama"
                && cfg.api_key.as_ref().is_none_or(SecretString::is_empty)
            {
                return Err(anyhow!(
                    "model provider is not configured: set NVIDIA_API_KEY, OPENAI_API_KEY, OPENROUTER_API_KEY, PINCHER_PROVIDER_URL+PINCHER_API_KEY, or configure via POST /v1/provider"
                ));
            }

            let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));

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
                "model": cfg.model,
                "messages": serialized_messages,
                "stream": cfg.stream,
                "temperature": 0.1,
            });
            if !serialized_tools.is_empty() {
                body["tools"] = serde_json::Value::Array(serialized_tools);
                body["tool_choice"] = serde_json::Value::String("auto".to_string());
            }

            let secret_slice: Vec<&str> = cfg
                .api_key
                .as_ref()
                .map(|k| vec![k.expose_secret()])
                .unwrap_or_default();

            let mut req = self.http.post(&endpoint).json(&body);
            if let Some(ref key) = cfg.api_key {
                req = req.bearer_auth(key.expose_secret());
            }

            let response = req.send().await.map_err(|e| {
                anyhow!(
                    "provider HTTP request failed: {}",
                    redact_secrets_with_extra(&e.to_string(), &secret_slice)
                )
            })?;

            let status = response.status();
            if !status.is_success() {
                let err_body = response.text().await.unwrap_or_default();
                let safe_body: String = redact_secrets_with_extra(&err_body, &secret_slice)
                    .chars()
                    .take(1024)
                    .collect();
                return Err(anyhow!(
                    "provider returned HTTP {}: {}",
                    status.as_u16(),
                    safe_body
                ));
            }

            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if cfg.stream && content_type.contains("text/event-stream") {
                parse_sse_stream(response, &cfg.model, cancelled, on_delta, &secret_slice).await
            } else {
                let raw = response.text().await.map_err(|e| {
                    anyhow!(
                        "failed to read provider response body: {}",
                        redact_secrets_with_extra(&e.to_string(), &secret_slice)
                    )
                })?;
                if raw.trim_start().starts_with("data:") {
                    parse_sse_text_buffer(&raw, &cfg.model, on_delta.as_ref())
                } else {
                    parse_non_streaming_json(&raw, &cfg.model, on_delta.as_ref(), &secret_slice)
                }
            }
        })
    }
}

fn serialize_openai_message(msg: &ChatMessage) -> serde_json::Value {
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
    let mut model_name = default_model.to_string();

    while let Some(chunk_res) = stream.next().await {
        if cancelled.load(Ordering::Acquire) {
            return Err(anyhow!("provider stream cancelled"));
        }
        let bytes = chunk_res.map_err(|e| {
            anyhow!(
                "provider stream error: {}",
                redact_secrets_with_extra(&e.to_string(), secret_slice)
            )
        })?;
        buffer.push_str(&String::from_utf8_lossy(&bytes));

        while let Some(newline_pos) = buffer.find('\n') {
            let line = buffer[..newline_pos].trim_end_matches('\r').to_string();
            buffer.drain(..=newline_pos);
            process_sse_line(
                &line,
                &mut content,
                &mut partials,
                &mut finish_reason,
                &mut model_name,
                on_delta.as_ref(),
            );
        }
    }

    if !buffer.trim().is_empty() {
        process_sse_line(
            buffer.trim(),
            &mut content,
            &mut partials,
            &mut finish_reason,
            &mut model_name,
            on_delta.as_ref(),
        );
    }

    Ok(finalize_completion(
        content,
        partials,
        finish_reason,
        model_name,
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

    for line in raw.lines() {
        process_sse_line(
            line.trim_end_matches('\r'),
            &mut content,
            &mut partials,
            &mut finish_reason,
            &mut model_name,
            on_delta,
        );
    }
    Ok(finalize_completion(
        content,
        partials,
        finish_reason,
        model_name,
    ))
}

fn process_sse_line(
    line: &str,
    content: &mut String,
    partials: &mut BTreeMap<usize, PartialToolCall>,
    finish_reason: &mut Option<String>,
    model_name: &mut String,
    on_delta: Option<&DeltaCallback>,
) {
    let Some(data) = line.strip_prefix("data:") else {
        return;
    };
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return;
    };
    if let Some(m) = val.get("model").and_then(|v| v.as_str())
        && !m.is_empty()
    {
        *model_name = m.to_string();
    }
    let Some(choice) = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
    else {
        return;
    };
    if let Some(fr) = choice.get("finish_reason").and_then(|v| v.as_str()) {
        *finish_reason = Some(fr.to_string());
    }
    let Some(delta) = choice.get("delta") else {
        return;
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
}

fn finalize_completion(
    content: String,
    partials: BTreeMap<usize, PartialToolCall>,
    finish_reason: Option<String>,
    model: String,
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
    }
}

fn parse_non_streaming_json(
    raw: &str,
    default_model: &str,
    on_delta: Option<&DeltaCallback>,
    secret_slice: &[&str],
) -> Result<ModelCompletion> {
    let val: serde_json::Value = serde_json::from_str(raw).map_err(|e| {
        anyhow!(
            "invalid JSON from provider: {} (body: {})",
            e,
            redact_secrets_with_extra(raw, secret_slice)
                .chars()
                .take(512)
                .collect::<String>()
        )
    })?;
    let model = val
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or(default_model)
        .to_string();
    let choice = val
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|arr| arr.first())
        .ok_or_else(|| anyhow!("provider response contained no choices"))?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let message = choice
        .get("message")
        .ok_or_else(|| anyhow!("provider choice contained no message"))?;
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
}

impl ScriptedProvider {
    pub fn new(turns: Vec<ScriptedTurn>) -> Self {
        Self {
            turns: Arc::new(Mutex::new(turns)),
            seen_messages: Arc::new(Mutex::new(Vec::new())),
        }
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
                });
            };

            match turn {
                ScriptedTurn::Error(msg) => Err(anyhow!("{msg}")),
                ScriptedTurn::Response { deltas, tool_calls } => {
                    let mut content = String::new();
                    for delta in deltas {
                        if cancelled.load(Ordering::Acquire) {
                            return Err(anyhow!("provider request cancelled"));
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
                            return Err(anyhow!("provider request cancelled"));
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    let mut content = String::new();
                    for delta in deltas {
                        if cancelled.load(Ordering::Acquire) {
                            return Err(anyhow!("provider request cancelled"));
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
                    })
                }
            }
        })
    }
}
