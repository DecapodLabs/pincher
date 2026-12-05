//! Canonical host protocol (`pincher.host.v1`) and bounded non-authoritative
//! runtime observation log.
//!
//! Runtime event logs persisted by [`RunEventStore`] are strictly
//! non-authoritative observations used for streaming, replay, and UI continuity.
//! Authoritative repository custody, task ownership, validation, and proof
//! always live in Decapod and are reconciled on load/resume.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Canonical schema version for all `pincher.host.v1` envelopes.
pub const HOST_CONTRACT_SCHEMA_VERSION: &str = "pincher.host.v1";

/// Maximum bounded event payload size persisted per observation line (64 KiB).
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 64 * 1024;

/// Maximum bounded events retained per run log before oldest-ring compaction.
pub const MAX_EVENTS_PER_RUN: usize = 4_096;

/// Canonical `pincher.host.v1` event type names.
pub mod event_types {
    pub const INTENT_CREATED: &str = "intent.created";
    pub const RUN_STARTED: &str = "run.started";
    pub const RUN_STATE_CHANGED: &str = "run.state.changed";
    pub const CONTEXT_RESOLVED: &str = "context.resolved";
    pub const ASSISTANT_DELTA: &str = "assistant.delta";
    pub const ASSISTANT_MESSAGE: &str = "assistant.message";
    pub const TOOL_PROPOSED: &str = "tool.proposed";
    pub const ACTION_ADMITTED: &str = "action.admitted";
    pub const ACTION_DENIED: &str = "action.denied";
    pub const TOOL_STARTED: &str = "tool.started";
    pub const TOOL_FINISHED: &str = "tool.finished";
    pub const APPROVAL_REQUESTED: &str = "approval.requested";
    pub const APPROVAL_GRANTED: &str = "approval.granted";
    pub const APPROVAL_DENIED: &str = "approval.denied";
    pub const VALIDATION_STARTED: &str = "validation.started";
    pub const VALIDATION_FAILED: &str = "validation.failed";
    pub const VALIDATION_PASSED: &str = "validation.passed";
    pub const PROOF_PENDING: &str = "proof.pending";
    pub const PROOF_VERIFIED: &str = "proof.verified";
    pub const PROOF_FAILED: &str = "proof.failed";
    pub const RUN_INTERRUPTED: &str = "run.interrupted";
    pub const RUN_RESUMED: &str = "run.resumed";
    pub const RUN_READY: &str = "run.ready";
    pub const RUN_FAILED: &str = "run.failed";
    pub const HANDOFF_REQUESTED: &str = "handoff.requested";
    pub const HANDOFF_ACCEPTED: &str = "handoff.accepted";
    pub const HANDOFF_REJECTED: &str = "handoff.rejected";
    pub const SOURCE_UNAVAILABLE: &str = "source.unavailable";
    pub const PROVIDER_TOKEN: &str = "provider.token";
    pub const COMMAND_OUTPUT: &str = "command.output";

    pub const ALL: &[&str] = &[
        INTENT_CREATED,
        RUN_STARTED,
        RUN_STATE_CHANGED,
        CONTEXT_RESOLVED,
        ASSISTANT_DELTA,
        ASSISTANT_MESSAGE,
        TOOL_PROPOSED,
        ACTION_ADMITTED,
        ACTION_DENIED,
        TOOL_STARTED,
        TOOL_FINISHED,
        APPROVAL_REQUESTED,
        APPROVAL_GRANTED,
        APPROVAL_DENIED,
        VALIDATION_STARTED,
        VALIDATION_FAILED,
        VALIDATION_PASSED,
        PROOF_PENDING,
        PROOF_VERIFIED,
        PROOF_FAILED,
        RUN_INTERRUPTED,
        RUN_RESUMED,
        RUN_READY,
        RUN_FAILED,
        HANDOFF_REQUESTED,
        HANDOFF_ACCEPTED,
        HANDOFF_REJECTED,
        SOURCE_UNAVAILABLE,
        PROVIDER_TOKEN,
        COMMAND_OUTPUT,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostSourceType {
    Pincher,
    Decapod,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostFreshness {
    Fresh,
    Stale,
    Unavailable,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostRunState {
    Created,
    Active,
    AwaitingApproval,
    Blocked,
    Verifying,
    Ready,
    Failed,
    Interrupted,
    HandedOff,
}

impl HostRunState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Active => "active",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Blocked => "blocked",
            Self::Verifying => "verifying",
            Self::Ready => "ready",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::HandedOff => "handed_off",
        }
    }
}

/// Canonical host event envelope for `pincher.host.v1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostEvent {
    pub schema_version: String,
    pub event_id: String,
    pub sequence: u64,
    pub event_type: String,
    pub source_timestamp: DateTime<Utc>,
    pub source_type: HostSourceType,
    pub freshness: HostFreshness,
    pub intent_id: String,
    pub run_id: String,
    pub correlation_id: String,
    pub decapod_session_id: Option<String>,
    pub agent_id: String,
    pub todo_id: Option<String>,
    pub work_unit_id: Option<String>,
    pub transport: String,
    pub payload: serde_json::Value,
}

impl HostEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        sequence: u64,
        event_type: impl Into<String>,
        source_type: HostSourceType,
        freshness: HostFreshness,
        intent_id: impl Into<String>,
        run_id: impl Into<String>,
        correlation_id: impl Into<String>,
        decapod_session_id: Option<String>,
        agent_id: impl Into<String>,
        todo_id: Option<String>,
        work_unit_id: Option<String>,
        transport: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            event_id: format!("evt_{}", ulid::Ulid::new().to_string().to_lowercase()),
            sequence,
            event_type: event_type.into(),
            source_timestamp: Utc::now(),
            source_type,
            freshness,
            intent_id: intent_id.into(),
            run_id: run_id.into(),
            correlation_id: correlation_id.into(),
            decapod_session_id,
            agent_id: agent_id.into(),
            todo_id,
            work_unit_id,
            transport: transport.into(),
            payload: bound_and_redact_payload(payload),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationMessage {
    pub message_id: String,
    pub role: String,
    pub content: String,
    pub timestamp: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingDecision {
    pub decision_id: String,
    pub run_id: String,
    pub title: String,
    pub rationale: String,
    pub category: String,
    pub options: Vec<DecisionOption>,
    pub requested_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
    pub resolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionReceipt {
    pub receipt_id: String,
    pub decision_id: String,
    pub run_id: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub actor: String,
    pub decided_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeniedActionRecord {
    pub denial_id: String,
    pub tool: String,
    pub code: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub occurred_at: DateTime<Utc>,
    pub source_type: HostSourceType,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCheckResult {
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub output_excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationRecord {
    pub validation_id: String,
    pub passed: bool,
    pub candidate_sha: String,
    pub pass_count: u32,
    pub fail_count: u32,
    pub failures: Vec<String>,
    pub checks: Vec<CommandCheckResult>,
    pub source_type: HostSourceType,
    pub freshness: HostFreshness,
    pub validated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRecord {
    pub proof_id: String,
    pub verified: bool,
    pub candidate_sha: String,
    pub checkpoint_id: Option<String>,
    pub evidence_refs: Vec<String>,
    pub source_type: HostSourceType,
    pub freshness: HostFreshness,
    pub verified_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSummary {
    pub schema_version: String,
    pub run_id: String,
    pub intent_id: String,
    pub intent: String,
    pub state: HostRunState,
    pub source_type: HostSourceType,
    pub freshness: HostFreshness,
    pub authoritative: bool,
    pub repo_path: String,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub agent_id: String,
    pub todo_id: Option<String>,
    pub work_unit_id: Option<String>,
    pub transport: String,
    pub pending_decisions: usize,
    pub denied_actions: usize,
    pub validation_passed: Option<bool>,
    pub proof_verified: Option<bool>,
    pub event_count: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunDetail {
    pub summary: RunSummary,
    pub messages: Vec<ConversationMessage>,
    pub pending_decisions: Vec<PendingDecision>,
    pub decision_receipts: Vec<DecisionReceipt>,
    pub denied_actions: Vec<DeniedActionRecord>,
    pub validations: Vec<ValidationRecord>,
    pub proofs: Vec<ProofRecord>,
    pub modified_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_assistant_message: Option<String>,
}

/// Deterministic fixture bundle published under `fixtures/host_contract_v1/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostContractFixture {
    pub schema_version: String,
    pub fixture_name: String,
    pub description: String,
    pub summary: RunSummary,
    pub events: Vec<HostEvent>,
}

/// Redact well-known credential patterns from arbitrary text before logging,
/// emitting events, or surfacing errors.
pub fn redact_secrets(input: &str) -> String {
    redact_secrets_with_extra(input, &[])
}

/// Redact well-known credential patterns plus caller-provided exact secrets.
pub fn redact_secrets_with_extra(input: &str, extra_secrets: &[&str]) -> String {
    let mut out = input.to_string();
    for secret in extra_secrets {
        let trimmed = secret.trim();
        if trimmed.len() >= 6 {
            out = out.replace(trimmed, "[REDACTED]");
        }
    }

    // Scrub env-style secret values from the current process if present.
    for env_key in [
        "PINCHER_API_KEY",
        "NVIDIA_API_KEY",
        "OPENAI_API_KEY",
        "OPENROUTER_API_KEY",
        "ANTHROPIC_API_KEY",
        "DECAPOD_SESSION_PASSWORD",
        "GITHUB_TOKEN",
        "GH_TOKEN",
    ] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if trimmed.len() >= 6 {
                out = out.replace(trimmed, "[REDACTED]");
            }
        }
    }

    // Scrub common token prefixes token-by-token.
    let prefixes = [
        "nvapi-",
        "sk-proj-",
        "sk-or-v1-",
        "sk-ant-",
        "sk-",
        "ghp_",
        "gho_",
        "github_pat_",
        "decapod_sess_",
    ];
    for prefix in prefixes {
        out = redact_token_prefix(&out, prefix);
    }

    // Scrub `Bearer <token>` patterns case-insensitively.
    out = redact_bearer_tokens(&out);
    out
}

fn redact_token_prefix(input: &str, prefix: &str) -> String {
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(pos) = input[cursor..].find(prefix) {
        let start = cursor + pos;
        result.push_str(&input[cursor..start]);
        let after = &input[start + prefix.len()..];
        let token_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            .count();
        if token_len >= 6 {
            result.push_str("[REDACTED]");
            cursor = start + prefix.len() + token_len;
        } else {
            result.push_str(prefix);
            cursor = start + prefix.len();
        }
    }
    result.push_str(&input[cursor..]);
    result
}

fn redact_bearer_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let needle = "bearer ";
    let mut result = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(pos) = lower[cursor..].find(needle) {
        let start = cursor + pos;
        result.push_str(&input[cursor..start + needle.len()]);
        let after = &input[start + needle.len()..];
        let token_len = after
            .bytes()
            .take_while(|b| !b.is_ascii_whitespace() && !matches!(b, b'"' | b'\'' | b',' | b'}'))
            .count();
        if token_len > 0 {
            result.push_str("[REDACTED]");
            cursor = start + needle.len() + token_len;
        } else {
            cursor = start + needle.len();
        }
    }
    result.push_str(&input[cursor..]);
    result
}

/// Recursively redact secrets and scrub sensitive keys from JSON payloads.
pub fn redact_json_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(redact_secrets(&s)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(redact_json_value).collect())
        }
        serde_json::Value::Object(map) => {
            let mut clean = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let kl = k.to_ascii_lowercase();
                if kl.contains("api_key")
                    || kl.contains("password")
                    || kl.contains("secret")
                    || kl == "token"
                    || kl.ends_with("_token")
                    || kl == "authorization"
                {
                    clean.insert(k, serde_json::Value::String("[REDACTED]".to_string()));
                } else {
                    clean.insert(k, redact_json_value(v));
                }
            }
            serde_json::Value::Object(clean)
        }
        other => other,
    }
}

fn bound_and_redact_payload(payload: serde_json::Value) -> serde_json::Value {
    let redacted = redact_json_value(payload);
    let encoded = serde_json::to_string(&redacted).unwrap_or_default();
    if encoded.len() <= MAX_EVENT_PAYLOAD_BYTES {
        redacted
    } else {
        let excerpt: String = encoded.chars().take(4096).collect();
        serde_json::json!({
            "truncated": true,
            "original_bytes": encoded.len(),
            "excerpt": excerpt,
        })
    }
}

/// Compute a stable 16-hex-char directory hash for a canonical repository path.
pub fn repo_cache_hash(repo_root: &Path) -> String {
    let canonical = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    format!("{:x}", digest)[..16].to_string()
}

/// Resolve the base directory for Pincher's non-authoritative runtime cache.
/// Respects `PINCHER_STATE_DIR` override; otherwise `~/.cache/pincher`.
pub fn pincher_state_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("PINCHER_STATE_DIR") {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join(".cache").join("pincher");
        }
    }
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("pincher")
}

/// Bounded, non-authoritative runtime event log stored under
/// `~/.cache/pincher/runs/<repo-hash>/<run-id>.jsonl` (or `PINCHER_STATE_DIR`).
#[derive(Debug, Clone)]
pub struct RunEventStore {
    base_dir: PathBuf,
}

impl RunEventStore {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    pub fn from_env() -> Self {
        Self::new(pincher_state_dir())
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn repo_runs_dir(&self, repo_root: &Path) -> PathBuf {
        self.base_dir.join("runs").join(repo_cache_hash(repo_root))
    }

    pub fn event_log_path(&self, repo_root: &Path, run_id: &str) -> PathBuf {
        self.repo_runs_dir(repo_root)
            .join(format!("{}.jsonl", sanitize_filename(run_id)))
    }

    pub fn detail_cache_path(&self, repo_root: &Path, run_id: &str) -> PathBuf {
        self.repo_runs_dir(repo_root)
            .join(format!("{}.observation.json", sanitize_filename(run_id)))
    }

    pub fn append_event(&self, repo_root: &Path, event: &HostEvent) -> Result<()> {
        let dir = self.repo_runs_dir(repo_root);
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create event cache dir {}", dir.display()))?;
        let path = self.event_log_path(repo_root, &event.run_id);

        // Enforce bounded event retention if file grows beyond limit.
        if path.exists() {
            let existing = self.read_events(repo_root, &event.run_id, None)?;
            if existing.len() >= MAX_EVENTS_PER_RUN {
                let keep_from = existing.len().saturating_sub(MAX_EVENTS_PER_RUN - 1);
                let mut tmp = String::new();
                for ev in &existing[keep_from..] {
                    tmp.push_str(&serde_json::to_string(ev)?);
                    tmp.push('\n');
                }
                tmp.push_str(&serde_json::to_string(event)?);
                tmp.push('\n');
                fs::write(&path, tmp)?;
                return Ok(());
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("failed to open event log {}", path.display()))?;
        let line = serde_json::to_string(event)?;
        writeln!(file, "{line}")?;
        Ok(())
    }

    pub fn read_events(
        &self,
        repo_root: &Path,
        run_id: &str,
        after_seq: Option<u64>,
    ) -> Result<Vec<HostEvent>> {
        let path = self.event_log_path(repo_root, run_id);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let file = fs::File::open(&path)
            .with_context(|| format!("failed to open event log {}", path.display()))?;
        let reader = BufReader::new(file);
        let mut events = Vec::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(event) = serde_json::from_str::<HostEvent>(trimmed)
                && after_seq.is_none_or(|seq| event.sequence > seq)
            {
                events.push(event);
            }
        }
        Ok(events)
    }

    pub fn save_observation_snapshot(&self, repo_root: &Path, detail: &RunDetail) -> Result<()> {
        let dir = self.repo_runs_dir(repo_root);
        fs::create_dir_all(&dir)?;
        let path = self.detail_cache_path(repo_root, &detail.summary.run_id);
        let mut safe_detail = detail.clone();
        // Persisted snapshots are ALWAYS non-authoritative observations until
        // reconciled against Decapod on load/resume.
        safe_detail.summary.authoritative = false;
        let tmp_path = path.with_extension("observation.json.tmp");
        let body = serde_json::to_string_pretty(&safe_detail)?;
        fs::write(&tmp_path, body)?;
        fs::rename(&tmp_path, &path)?;
        Ok(())
    }

    pub fn load_observation_snapshot(
        &self,
        repo_root: &Path,
        run_id: &str,
    ) -> Result<Option<RunDetail>> {
        let path = self.detail_cache_path(repo_root, run_id);
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let mut detail: RunDetail = serde_json::from_str(&raw)?;
        detail.summary.authoritative = false;
        detail.summary.freshness = HostFreshness::Stale;
        Ok(Some(detail))
    }

    pub fn list_run_ids(&self, repo_root: &Path) -> Result<Vec<String>> {
        let dir = self.repo_runs_dir(repo_root);
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(stem) = name.strip_suffix(".observation.json") {
                ids.push(stem.to_string());
            } else if let Some(stem) = name.strip_suffix(".jsonl")
                && !ids.iter().any(|existing| existing == stem)
            {
                ids.push(stem.to_string());
            }
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }
}

fn sanitize_filename(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Generate the canonical set of deterministic compatibility fixtures for
/// `pincher.host.v1`.
pub fn canonical_v1_fixtures() -> Vec<HostContractFixture> {
    let ts = DateTime::parse_from_rfc3339("2026-01-15T12:00:00Z")
        .expect("static timestamp")
        .with_timezone(&Utc);

    let make_event = |seq: u64,
                      event_type: &str,
                      source_type: HostSourceType,
                      freshness: HostFreshness,
                      run_id: &str,
                      payload: serde_json::Value| HostEvent {
        schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
        event_id: format!("evt_fixture_{run_id}_{seq:04}"),
        sequence: seq,
        event_type: event_type.to_string(),
        source_timestamp: ts + chrono::Duration::seconds(seq as i64),
        source_type,
        freshness,
        intent_id: format!("intent_{run_id}"),
        run_id: run_id.to_string(),
        correlation_id: format!("corr_{run_id}"),
        decapod_session_id: Some("sess_fixture_01".to_string()),
        agent_id: "pincher-fixture".to_string(),
        todo_id: Some(format!("code_{run_id}")),
        work_unit_id: Some(format!("wu_{run_id}")),
        transport: "native-library".to_string(),
        payload,
    };

    let make_summary = |run_id: &str,
                        state: HostRunState,
                        source_type: HostSourceType,
                        freshness: HostFreshness,
                        authoritative: bool,
                        pending_decisions: usize,
                        denied_actions: usize,
                        validation_passed: Option<bool>,
                        proof_verified: Option<bool>,
                        event_count: u64,
                        error_message: Option<String>| RunSummary {
        schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
        run_id: run_id.to_string(),
        intent_id: format!("intent_{run_id}"),
        intent: format!("Fixture intent for {run_id}"),
        state,
        source_type,
        freshness,
        authoritative,
        repo_path: "/workspace/example-repo".to_string(),
        worktree_path: Some(format!(
            "/workspace/example-repo/.decapod/workspaces/pincher-{run_id}"
        )),
        branch: Some(format!("agent/pincher-fixture/{run_id}")),
        head_sha: Some("1111111111111111111111111111111111111111".to_string()),
        agent_id: "pincher-fixture".to_string(),
        todo_id: Some(format!("code_{run_id}")),
        work_unit_id: Some(format!("wu_{run_id}")),
        transport: "native-library".to_string(),
        pending_decisions,
        denied_actions,
        validation_passed,
        proof_verified,
        event_count,
        created_at: ts,
        updated_at: ts + chrono::Duration::seconds(event_count as i64),
        error_message,
    };

    vec![
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "active".to_string(),
            description: "Active governed run streaming model tokens inside an isolated worktree"
                .to_string(),
            summary: make_summary(
                "run_active",
                HostRunState::Active,
                HostSourceType::Pincher,
                HostFreshness::Fresh,
                false,
                0,
                0,
                None,
                None,
                4,
                None,
            ),
            events: vec![
                make_event(
                    1,
                    event_types::INTENT_CREATED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    "run_active",
                    serde_json::json!({"intent": "Add greeting helper"}),
                ),
                make_event(
                    2,
                    event_types::RUN_STARTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_active",
                    serde_json::json!({"branch": "agent/pincher-fixture/run_active"}),
                ),
                make_event(
                    3,
                    event_types::CONTEXT_RESOLVED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_active",
                    serde_json::json!({"files_indexed": 12}),
                ),
                make_event(
                    4,
                    event_types::ASSISTANT_DELTA,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    "run_active",
                    serde_json::json!({"delta": "Inspecting src/lib.rs..."}),
                ),
            ],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "awaiting_approval".to_string(),
            description: "Run paused awaiting an explicit human decision receipt".to_string(),
            summary: make_summary(
                "run_awaiting_approval",
                HostRunState::AwaitingApproval,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                true,
                1,
                0,
                None,
                None,
                3,
                None,
            ),
            events: vec![
                make_event(
                    1,
                    event_types::RUN_STARTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_awaiting_approval",
                    serde_json::json!({}),
                ),
                make_event(
                    2,
                    event_types::APPROVAL_REQUESTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_awaiting_approval",
                    serde_json::json!({
                        "decision_id": "dec_fixture_01",
                        "title": "Approve dependency upgrade",
                        "rationale": "Requires human sign-off before modifying Cargo.lock"
                    }),
                ),
                make_event(
                    3,
                    event_types::RUN_STATE_CHANGED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_awaiting_approval",
                    serde_json::json!({"from": "active", "to": "awaiting_approval"}),
                ),
            ],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "blocked".to_string(),
            description: "Run blocked by prompt admission or human denial".to_string(),
            summary: make_summary(
                "run_blocked",
                HostRunState::Blocked,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                true,
                0,
                1,
                None,
                None,
                2,
                Some("Prompt rejected by Decapod prompt safety gate".to_string()),
            ),
            events: vec![
                make_event(
                    1,
                    event_types::ACTION_DENIED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_blocked",
                    serde_json::json!({
                        "code": "PROMPT_BLOCKED",
                        "reason": "Prompt injection marker detected"
                    }),
                ),
                make_event(
                    2,
                    event_types::RUN_STATE_CHANGED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_blocked",
                    serde_json::json!({"from": "created", "to": "blocked"}),
                ),
            ],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "denied_action".to_string(),
            description: "Confined tool execution denies path escape outside isolated worktree"
                .to_string(),
            summary: make_summary(
                "run_denied_action",
                HostRunState::Active,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                false,
                0,
                1,
                None,
                None,
                3,
                None,
            ),
            events: vec![
                make_event(
                    1,
                    event_types::TOOL_PROPOSED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    "run_denied_action",
                    serde_json::json!({"tool": "write_file", "target": "../../etc/hosts"}),
                ),
                make_event(
                    2,
                    event_types::ACTION_DENIED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_denied_action",
                    serde_json::json!({
                        "tool": "write_file",
                        "code": "PATH_ESCAPE_DENIED",
                        "reason": "Target escapes isolated worktree boundary"
                    }),
                ),
                make_event(
                    3,
                    event_types::ASSISTANT_MESSAGE,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    "run_denied_action",
                    serde_json::json!({"content": "Switching to an allowed path inside worktree."}),
                ),
            ],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "validation_failed_then_repaired".to_string(),
            description: "Validation fails, agent repairs root cause, and re-validation passes"
                .to_string(),
            summary: make_summary(
                "run_val_repair",
                HostRunState::Ready,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                true,
                0,
                0,
                Some(true),
                Some(true),
                6,
                None,
            ),
            events: vec![
                make_event(
                    1,
                    event_types::VALIDATION_STARTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_val_repair",
                    serde_json::json!({"candidate_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}),
                ),
                make_event(
                    2,
                    event_types::VALIDATION_FAILED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_val_repair",
                    serde_json::json!({"failures": ["test_add failed: expected 4, got 5"]}),
                ),
                make_event(
                    3,
                    event_types::TOOL_FINISHED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    "run_val_repair",
                    serde_json::json!({"tool": "edit_file", "path": "src/lib.rs", "ok": true}),
                ),
                make_event(
                    4,
                    event_types::VALIDATION_PASSED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_val_repair",
                    serde_json::json!({"candidate_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}),
                ),
                make_event(
                    5,
                    event_types::PROOF_VERIFIED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_val_repair",
                    serde_json::json!({"proof_id": "proof_fixture_01", "candidate_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}),
                ),
                make_event(
                    6,
                    event_types::RUN_READY,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_val_repair",
                    serde_json::json!({"candidate_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}),
                ),
            ],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "interrupted_then_resumed".to_string(),
            description: "Run interrupted cooperatively and resumed with custody intact"
                .to_string(),
            summary: make_summary(
                "run_interrupted_resumed",
                HostRunState::Active,
                HostSourceType::Pincher,
                HostFreshness::Fresh,
                false,
                0,
                0,
                None,
                None,
                3,
                None,
            ),
            events: vec![
                make_event(
                    1,
                    event_types::RUN_STARTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_interrupted_resumed",
                    serde_json::json!({}),
                ),
                make_event(
                    2,
                    event_types::RUN_INTERRUPTED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    "run_interrupted_resumed",
                    serde_json::json!({"reason": "user_cancelled", "custody_preserved": true}),
                ),
                make_event(
                    3,
                    event_types::RUN_RESUMED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_interrupted_resumed",
                    serde_json::json!({"worktree_verified": true}),
                ),
            ],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "ready_authoritative".to_string(),
            description: "Run reached Ready with authoritative Decapod validation and proof"
                .to_string(),
            summary: make_summary(
                "run_ready_auth",
                HostRunState::Ready,
                HostSourceType::Decapod,
                HostFreshness::Fresh,
                true,
                0,
                0,
                Some(true),
                Some(true),
                3,
                None,
            ),
            events: vec![
                make_event(
                    1,
                    event_types::VALIDATION_PASSED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_ready_auth",
                    serde_json::json!({"candidate_sha": "1111111111111111111111111111111111111111"}),
                ),
                make_event(
                    2,
                    event_types::PROOF_VERIFIED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_ready_auth",
                    serde_json::json!({"candidate_sha": "1111111111111111111111111111111111111111"}),
                ),
                make_event(
                    3,
                    event_types::RUN_READY,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_ready_auth",
                    serde_json::json!({"authoritative": true}),
                ),
            ],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "failed".to_string(),
            description: "Run failed with typed non-secret error details".to_string(),
            summary: make_summary(
                "run_failed",
                HostRunState::Failed,
                HostSourceType::Pincher,
                HostFreshness::Fresh,
                false,
                0,
                0,
                Some(false),
                Some(false),
                2,
                Some("Provider request timed out after 60s".to_string()),
            ),
            events: vec![
                make_event(
                    1,
                    event_types::RUN_STARTED,
                    HostSourceType::Decapod,
                    HostFreshness::Fresh,
                    "run_failed",
                    serde_json::json!({}),
                ),
                make_event(
                    2,
                    event_types::RUN_FAILED,
                    HostSourceType::Pincher,
                    HostFreshness::Fresh,
                    "run_failed",
                    serde_json::json!({"error": "Provider request timed out after 60s"}),
                ),
            ],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "stale".to_string(),
            description: "Cached observation loaded prior to Decapod authority reconciliation"
                .to_string(),
            summary: make_summary(
                "run_stale",
                HostRunState::Ready,
                HostSourceType::Pincher,
                HostFreshness::Stale,
                false,
                0,
                0,
                Some(true),
                Some(true),
                1,
                None,
            ),
            events: vec![make_event(
                1,
                event_types::RUN_STATE_CHANGED,
                HostSourceType::Pincher,
                HostFreshness::Stale,
                "run_stale",
                serde_json::json!({"note": "Reconcile with Decapod before trusting readiness"}),
            )],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "unavailable".to_string(),
            description: "Underlying runtime or Decapod source temporarily unavailable".to_string(),
            summary: make_summary(
                "run_unavailable",
                HostRunState::Interrupted,
                HostSourceType::Pincher,
                HostFreshness::Unavailable,
                false,
                0,
                0,
                None,
                None,
                1,
                Some("Decapod store unavailable".to_string()),
            ),
            events: vec![make_event(
                1,
                event_types::SOURCE_UNAVAILABLE,
                HostSourceType::Pincher,
                HostFreshness::Unavailable,
                "run_unavailable",
                serde_json::json!({"source": "decapod", "reason": "store unreachable"}),
            )],
        },
        HostContractFixture {
            schema_version: HOST_CONTRACT_SCHEMA_VERSION.to_string(),
            fixture_name: "unknown_future_event".to_string(),
            description: "Forward-compatibility envelope with an unknown future event type"
                .to_string(),
            summary: make_summary(
                "run_future_evt",
                HostRunState::Active,
                HostSourceType::Pincher,
                HostFreshness::Unknown,
                false,
                0,
                0,
                None,
                None,
                1,
                None,
            ),
            events: vec![make_event(
                1,
                "future.extension.telemetry_v2",
                HostSourceType::Pincher,
                HostFreshness::Unknown,
                "run_future_evt",
                serde_json::json!({"opaque": {"version": 2}}),
            )],
        },
    ]
}

/// Write all canonical `pincher.host.v1` compatibility fixtures to `dir`.
pub fn write_v1_fixtures(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    for fixture in canonical_v1_fixtures() {
        let path = dir.join(format!("{}.json", fixture.fixture_name));
        let mut body = serde_json::to_string_pretty(&fixture)?;
        body.push('\n');
        fs::write(path, body)?;
    }
    Ok(())
}
