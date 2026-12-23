//! Portable bounded agent session observation, explicit consent & withdrawal
//! boundaries, local-first reconciliation across restarts/harnesses, and
//! opt-in metadata-only GenAI OpenTelemetry/OTLP import/export (#60).
//!
//! Architectural invariants:
//! - **Zero new daemon, server, database, or authority**: runs strictly inside
//!   Pincher's existing library and local-first [`RunEventStore`] cache directory.
//! - **Zero idle polling / zero spawn overhead**: purely event-driven ingestion
//!   and on-demand projection with zero background timers, threads, or loops.
//! - **Consent governs observation scope**: preserving agent autonomy NEVER
//!   implies permission to collect observations; absence, expiry, or withdrawal
//!   of consent fails closed immediately and invalidates cached projections.
//! - **Strict non-authority**: observations NEVER grant readiness, establish
//!   repository custody, verify human identity, grant spending authority, or
//!   turn external traces into Decapod proof.
//! - **Source-side redaction & metadata-only default**: raw prompts, transcripts,
//!   hidden reasoning, tool args/results, file contents, and secret/auth headers
//!   are dropped at source; remaining text is redacted with [`redact_secrets`]
//!   and [`scan_and_redact_sensitive_data`] before persistence or export.

use crate::governed_run::{
    AccountSwitchRecord, BillingBasis, CustodyBinding, ExactMicroCost, MeteredValue, RepositoryRef,
    ResourceAccountAttribution, ResourceMeterAccumulator, ResourceMeterReceipt, SessionRef,
    TaskRef, WorkspaceRef,
};
use crate::host_contract::{HostFreshness, RunEventStore, redact_secrets};
use crate::orchestration::CanonicalHarness;
use crate::tools::{
    DataGovernancePolicy, ToolExecutionGuard, ToolGuardAuditReceipt, scan_and_redact_sensitive_data,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Canonical schema version for normalized portable session observation events (#60).
pub const SESSION_OBSERVATION_SCHEMA_VERSION: &str = "pincher.session_observation.v1";

/// Canonical schema version for filtered session observation projections (#60).
pub const SESSION_OBSERVATION_PROJECTION_SCHEMA_VERSION: &str =
    "pincher.session_observation_projection.v1";

/// Canonical schema version for explicit observation consent grants (#60).
pub const OBSERVATION_CONSENT_SCHEMA_VERSION: &str = "pincher.observation_consent.v1";

/// Canonical schema version for immediate consent withdrawal receipts (#60).
pub const OBSERVATION_CONSENT_WITHDRAWAL_SCHEMA_VERSION: &str =
    "pincher.observation_consent_withdrawal.v1";

/// Canonical schema version for Pincher's opt-in GenAI OTel/OTLP adapter (#60).
pub const OTEL_GENAI_ADAPTER_SCHEMA_VERSION: &str = "pincher.otel_genai_adapter.v1";

/// Version-pinned OpenTelemetry GenAI semantic conventions release (#60).
pub const OTEL_GENAI_SEMCONV_VERSION: &str = "1.37.0";

/// Canonical Decapod `observe.ingest` envelope schema version (#2446/#2453/#60).
pub const DECAPOD_OBSERVATION_INGEST_SCHEMA_VERSION: &str = "decapod.observation-ingest.v1";

/// Default maximum retained events across the bounded observation ring buffer.
pub const DEFAULT_MAX_OBSERVATION_EVENTS: usize = 1_024;

/// Default maximum retained events per session before oldest-entry eviction.
pub const DEFAULT_MAX_EVENTS_PER_SESSION: usize = 256;

/// Default maximum `(session_id, source_event_id)` deduplication keys retained.
pub const DEFAULT_MAX_DEDUP_KEYS: usize = 8_192;

/// Default maximum distinct sessions tracked simultaneously.
pub const DEFAULT_MAX_OBSERVATION_SESSIONS: usize = 256;

/// Default maximum bounded redacted diagnostic entries retained.
pub const DEFAULT_MAX_DIAGNOSTICS_ENTRIES: usize = 128;

/// Maximum serialized byte size of a single normalized observation event (16 KiB).
pub const MAX_OBSERVATION_EVENT_BYTES: usize = 16 * 1024;

/// Maximum serialized byte size of a single Decapod `observe.ingest` unit (256 KiB).
pub const MAX_OBSERVATION_INGEST_ENVELOPE_BYTES: usize = 256 * 1024;

/// Maximum serialized byte size of an imported or exported OTLP payload (256 KiB).
pub const MAX_OTLP_PAYLOAD_BYTES: usize = 256 * 1024;

/// Maximum characters preserved in any single redacted diagnostic message.
pub const MAX_OBSERVATION_DIAGNOSTIC_CHARS: usize = 512;

fn deserialize_always_false<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = bool::deserialize(deserializer)?;
    if val {
        Err(serde::de::Error::custom(
            "OBSERVATION_AUTHORITY_VIOLATION: session observations never grant readiness, custody, human identity, or spending authority",
        ))
    } else {
        Ok(false)
    }
}

fn default_session_observation_schema_version() -> String {
    SESSION_OBSERVATION_SCHEMA_VERSION.to_string()
}

fn default_consent_schema_version() -> String {
    OBSERVATION_CONSENT_SCHEMA_VERSION.to_string()
}

fn default_withdrawal_schema_version() -> String {
    OBSERVATION_CONSENT_WITHDRAWAL_SCHEMA_VERSION.to_string()
}

fn default_true() -> bool {
    true
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("sha256:{:x}", hasher.finalize())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn bounded_str(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        input.to_string()
    } else {
        let mut out: String = input.chars().take(max_chars.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

/// Sanitize arbitrary text at source using both [`redact_secrets`] and
/// [`scan_and_redact_sensitive_data`], returning `(redacted, finding_count)`.
pub fn sanitize_observation_text(input: &str, policy: &DataGovernancePolicy) -> (String, usize) {
    let secret_scrubbed = redact_secrets(input);
    let mut count = usize::from(secret_scrubbed != input);
    let scan = scan_and_redact_sensitive_data(&secret_scrubbed, policy);
    let scan_matches: usize = scan.findings.iter().map(|f| f.match_count).sum();
    count += scan_matches;
    (scan.redacted_text, count)
}

/// Returns `true` if an attribute/metadata key carries raw prompts, transcripts,
/// hidden reasoning, tool arguments/results, file contents, or credential/auth headers
/// that MUST be dropped at source under metadata-only observation policy.
pub fn is_forbidden_sensitive_attribute(key: &str) -> bool {
    let k = key.trim().to_ascii_lowercase();
    if k.is_empty() {
        return true;
    }
    const EXACT_OR_SUFFIX: &[&str] = &[
        "prompt",
        "prompts",
        "completion",
        "completions",
        "transcript",
        "raw_transcript",
        "messages",
        "input_messages",
        "output_messages",
        "system_instructions",
        "hidden_reasoning",
        "thinking",
        "reasoning_text",
        "reasoning_content",
        "tool_args",
        "tool_arguments",
        "tool_result",
        "tool_output",
        "file_content",
        "file_contents",
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "x-api-key",
        "api_key",
        "api-key",
        "password",
        "passwd",
        "secret",
        "access_token",
        "refresh_token",
        "id_token",
        "private_key",
        "credential",
        "credentials",
        "bearer",
    ];
    if EXACT_OR_SUFFIX.contains(&k.as_str()) {
        return true;
    }
    const PREFIXES: &[&str] = &[
        "gen_ai.prompt",
        "gen_ai.completion",
        "gen_ai.input.messages",
        "gen_ai.output.messages",
        "gen_ai.system_instructions",
        "gen_ai.tool.call.arguments",
        "gen_ai.tool.call.result",
        "gen_ai.reasoning.content",
        "gen_ai.thinking",
        "http.request.header.authorization",
        "http.request.header.cookie",
        "http.request.header.x-api-key",
        "http.request.header.proxy-authorization",
        "http.response.header.set-cookie",
    ];
    if PREFIXES.iter().any(|p| k.starts_with(p)) {
        return true;
    }
    k.contains("api_key")
        || k.contains("password")
        || k.contains("secret")
        || k.contains("private_key")
        || k.contains("authorization")
        || k.contains("transcript")
        || k.contains("hidden_reasoning")
        || k.ends_with("_token")
        || k.ends_with(".prompt")
        || k.ends_with(".completion")
        || k.ends_with(".arguments")
        || k.ends_with(".result")
}

/// Strict default data governance policy used for source-side observation redaction.
pub fn default_observation_data_policy() -> DataGovernancePolicy {
    DataGovernancePolicy {
        detect_secrets: true,
        detect_pii: true,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// 1. Explicit Observation Consent & Immediate Withdrawal Boundary
// ---------------------------------------------------------------------------

/// Lifecycle state of explicit observation consent (#60).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationConsentState {
    #[default]
    Absent,
    Active,
    Expired,
    Withdrawn,
}

/// Explicit scope permitted by an [`ObservationConsentGrant`] (#60).
///
/// Preserving agent autonomy NEVER implies permission to observe; each boundary
/// (`allow_external_sessions`, `allow_otlp_import`, `allow_otlp_export`, repos,
/// tenants, harnesses) is governed explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationConsentScope {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_tenants: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_repos: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_harnesses: Vec<String>,
    #[serde(default)]
    pub allow_external_sessions: bool,
    #[serde(default)]
    pub allow_otlp_import: bool,
    #[serde(default)]
    pub allow_otlp_export: bool,
    /// Metadata-only default: raw transcripts, prompts, and hidden reasoning are
    /// always stripped at source.
    #[serde(default = "default_true")]
    pub metadata_only: bool,
}

impl Default for ObservationConsentScope {
    fn default() -> Self {
        Self {
            allowed_tenants: Vec::new(),
            allowed_repos: Vec::new(),
            allowed_harnesses: Vec::new(),
            allow_external_sessions: false,
            allow_otlp_import: false,
            allow_otlp_export: false,
            metadata_only: true,
        }
    }
}

/// Typed denial returned when consent is absent, expired, withdrawn, or out of scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentDenial {
    pub code: String,
    pub reason: String,
}

/// Explicit, scoped observation consent grant (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationConsentGrant {
    #[serde(default = "default_consent_schema_version")]
    pub schema_version: String,
    pub consent_id: String,
    /// Opaque principal label; observational only (`verifies_human_custody == false`).
    pub principal_ref: String,
    pub scope: ObservationConsentScope,
    pub granted_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withdrawal_reason: Option<String>,
    pub state: ObservationConsentState,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_readiness: bool,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub verifies_human_custody: bool,
    pub consent_digest: String,
}

impl ObservationConsentGrant {
    pub fn new(
        consent_id: impl Into<String>,
        principal_ref: impl Into<String>,
        mut scope: ObservationConsentScope,
        granted_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<Self, String> {
        let consent_id = consent_id.into();
        let principal_ref = principal_ref.into();
        if consent_id.trim().is_empty() {
            return Err("CONSENT_INVALID: consent_id must not be empty".to_string());
        }
        if principal_ref.trim().is_empty() {
            return Err("CONSENT_INVALID: principal_ref must not be empty".to_string());
        }
        if let Some(exp) = expires_at
            && exp <= granted_at
        {
            return Err("CONSENT_INVALID: expires_at must be after granted_at".to_string());
        }
        // Metadata-only is enforced at source; raw transcripts/prompts/reasoning are never admitted.
        scope.metadata_only = true;
        let mut grant = Self {
            schema_version: OBSERVATION_CONSENT_SCHEMA_VERSION.to_string(),
            consent_id,
            principal_ref: redact_secrets(&principal_ref),
            scope,
            granted_at,
            expires_at,
            revoked_at: None,
            withdrawal_reason: None,
            state: ObservationConsentState::Active,
            grants_readiness: false,
            verifies_human_custody: false,
            consent_digest: String::new(),
        };
        grant.consent_digest = grant.compute_digest();
        Ok(grant)
    }

    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "consent_id": &self.consent_id,
            "principal_ref": &self.principal_ref,
            "scope": &self.scope,
            "granted_at": self.granted_at.to_rfc3339(),
            "expires_at": self.expires_at.map(|t| t.to_rfc3339()),
            "revoked_at": self.revoked_at.map(|t| t.to_rfc3339()),
            "withdrawal_reason": &self.withdrawal_reason,
            "state": self.state,
            "grants_readiness": self.grants_readiness,
            "verifies_human_custody": self.verifies_human_custody,
        });
        sha256_prefixed(canonical.to_string().as_bytes())
    }

    /// Evaluate effective consent state at `now` (never trusts stale `Active` past `expires_at`).
    pub fn effective_state(&self, now: DateTime<Utc>) -> ObservationConsentState {
        if self.state == ObservationConsentState::Withdrawn || self.revoked_at.is_some() {
            return ObservationConsentState::Withdrawn;
        }
        if self.state == ObservationConsentState::Absent {
            return ObservationConsentState::Absent;
        }
        if self.expires_at.is_some_and(|exp| now >= exp) {
            return ObservationConsentState::Expired;
        }
        ObservationConsentState::Active
    }

    pub fn permits_event(
        &self,
        event: &SessionObservationEvent,
        now: DateTime<Utc>,
    ) -> Result<(), ConsentDenial> {
        match self.effective_state(now) {
            ObservationConsentState::Active => {}
            ObservationConsentState::Withdrawn => {
                return Err(ConsentDenial {
                    code: "CONSENT_WITHDRAWN".to_string(),
                    reason: format!(
                        "observation consent `{}` has been withdrawn",
                        self.consent_id
                    ),
                });
            }
            ObservationConsentState::Expired => {
                return Err(ConsentDenial {
                    code: "CONSENT_EXPIRED".to_string(),
                    reason: format!("observation consent `{}` has expired", self.consent_id),
                });
            }
            ObservationConsentState::Absent => {
                return Err(ConsentDenial {
                    code: "CONSENT_NOT_GRANTED".to_string(),
                    reason: "explicit observation consent has not been granted".to_string(),
                });
            }
        }

        if event.harness.launch_origin == HarnessLaunchOrigin::ExternallyLaunched
            && !self.scope.allow_external_sessions
        {
            return Err(ConsentDenial {
                code: "CONSENT_EXTERNAL_SESSION_DENIED".to_string(),
                reason: format!(
                    "consent `{}` does not authorize observing externally launched harness `{}`",
                    self.consent_id, event.harness.harness_id
                ),
            });
        }

        if !self.scope.allowed_harnesses.is_empty() {
            let h = event.harness.harness_id.trim().to_ascii_lowercase();
            if !self
                .scope
                .allowed_harnesses
                .iter()
                .any(|allowed| allowed.trim().eq_ignore_ascii_case(&h))
            {
                return Err(ConsentDenial {
                    code: "CONSENT_HARNESS_SCOPE_DENIED".to_string(),
                    reason: format!(
                        "harness `{}` is outside consent `{}` allowlist",
                        event.harness.harness_id, self.consent_id
                    ),
                });
            }
        }

        if !self.scope.allowed_tenants.is_empty() {
            let allowed = event.scope.tenant_id.as_deref().is_some_and(|tid| {
                self.scope
                    .allowed_tenants
                    .iter()
                    .any(|a| a.trim().eq_ignore_ascii_case(tid.trim()))
            });
            if !allowed {
                return Err(ConsentDenial {
                    code: "CONSENT_TENANT_SCOPE_DENIED".to_string(),
                    reason: format!(
                        "tenant `{}` is outside consent `{}` allowlist",
                        event.scope.tenant_id.as_deref().unwrap_or("<none>"),
                        self.consent_id
                    ),
                });
            }
        }

        if !self.scope.allowed_repos.is_empty() {
            let allowed = event.scope.repo_id.as_deref().is_some_and(|rid| {
                self.scope
                    .allowed_repos
                    .iter()
                    .any(|a| a.trim().eq_ignore_ascii_case(rid.trim()))
            });
            if !allowed {
                return Err(ConsentDenial {
                    code: "CONSENT_REPO_SCOPE_DENIED".to_string(),
                    reason: format!(
                        "repository `{}` is outside consent `{}` allowlist",
                        event.scope.repo_id.as_deref().unwrap_or("<unbound>"),
                        self.consent_id
                    ),
                });
            }
        }

        Ok(())
    }

    pub fn permits_otlp_export(&self, now: DateTime<Utc>) -> Result<(), ConsentDenial> {
        match self.effective_state(now) {
            ObservationConsentState::Active => {
                if self.scope.allow_otlp_export {
                    Ok(())
                } else {
                    Err(ConsentDenial {
                        code: "CONSENT_OTLP_EXPORT_DENIED".to_string(),
                        reason: format!(
                            "consent `{}` does not opt in to OTLP export",
                            self.consent_id
                        ),
                    })
                }
            }
            ObservationConsentState::Withdrawn => Err(ConsentDenial {
                code: "CONSENT_WITHDRAWN".to_string(),
                reason: format!(
                    "observation consent `{}` has been withdrawn",
                    self.consent_id
                ),
            }),
            ObservationConsentState::Expired => Err(ConsentDenial {
                code: "CONSENT_EXPIRED".to_string(),
                reason: format!("observation consent `{}` has expired", self.consent_id),
            }),
            ObservationConsentState::Absent => Err(ConsentDenial {
                code: "CONSENT_NOT_GRANTED".to_string(),
                reason: "explicit observation consent has not been granted".to_string(),
            }),
        }
    }

    pub fn permits_otlp_import(&self, now: DateTime<Utc>) -> Result<(), ConsentDenial> {
        match self.effective_state(now) {
            ObservationConsentState::Active => {
                if self.scope.allow_otlp_import {
                    Ok(())
                } else {
                    Err(ConsentDenial {
                        code: "CONSENT_OTLP_IMPORT_DENIED".to_string(),
                        reason: format!(
                            "consent `{}` does not opt in to OTLP import",
                            self.consent_id
                        ),
                    })
                }
            }
            ObservationConsentState::Withdrawn => Err(ConsentDenial {
                code: "CONSENT_WITHDRAWN".to_string(),
                reason: format!(
                    "observation consent `{}` has been withdrawn",
                    self.consent_id
                ),
            }),
            ObservationConsentState::Expired => Err(ConsentDenial {
                code: "CONSENT_EXPIRED".to_string(),
                reason: format!("observation consent `{}` has expired", self.consent_id),
            }),
            ObservationConsentState::Absent => Err(ConsentDenial {
                code: "CONSENT_NOT_GRANTED".to_string(),
                reason: "explicit observation consent has not been granted".to_string(),
            }),
        }
    }
}

/// Immediate, digest-bound receipt emitted when observation consent is withdrawn (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationConsentWithdrawalReceipt {
    #[serde(default = "default_withdrawal_schema_version")]
    pub schema_version: String,
    pub receipt_id: String,
    pub consent_id: String,
    pub withdrawn_at: DateTime<Utc>,
    pub reason: String,
    pub effective_immediately: bool,
    pub invalidated_projection_revision: u64,
    pub purged_cached_projections: bool,
    pub subsequent_ingestion_blocked: bool,
    pub subsequent_export_blocked: bool,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_readiness: bool,
    pub receipt_digest: String,
}

impl ObservationConsentWithdrawalReceipt {
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "receipt_id": &self.receipt_id,
            "consent_id": &self.consent_id,
            "withdrawn_at": self.withdrawn_at.to_rfc3339(),
            "reason": &self.reason,
            "effective_immediately": self.effective_immediately,
            "invalidated_projection_revision": self.invalidated_projection_revision,
            "purged_cached_projections": self.purged_cached_projections,
            "subsequent_ingestion_blocked": self.subsequent_ingestion_blocked,
            "subsequent_export_blocked": self.subsequent_export_blocked,
            "grants_readiness": self.grants_readiness,
        });
        sha256_prefixed(canonical.to_string().as_bytes())
    }
}

// ---------------------------------------------------------------------------
// 2. Portable Normalized Session Observation Contract
// ---------------------------------------------------------------------------

/// How the observed agent harness session was launched (#60).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessLaunchOrigin {
    PincherManaged,
    ExternallyLaunched,
    #[default]
    Unknown,
}

/// Normalized harness identity for Pincher and externally launched agents (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedHarnessIdentity {
    pub harness_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_harness: Option<CanonicalHarness>,
    pub source_version: String,
    #[serde(default)]
    pub launch_origin: HarnessLaunchOrigin,
    /// Observational account identifier for switch tracking (NEVER spending authority).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Always `false`: observation never requires an extra agent slash command or wrapper.
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub requires_manual_lifecycle_command: bool,
}

impl ObservedHarnessIdentity {
    pub fn new(
        harness_id: impl Into<String>,
        source_version: impl Into<String>,
        launch_origin: HarnessLaunchOrigin,
        account_id: Option<String>,
    ) -> Self {
        let raw = harness_id.into();
        let normalized = raw.trim().to_ascii_lowercase();
        let canonical = CanonicalHarness::parse(&normalized);
        Self {
            harness_id: if normalized.is_empty() {
                "unknown".to_string()
            } else {
                normalized
            },
            canonical_harness: canonical,
            source_version: source_version.into(),
            launch_origin,
            account_id,
            requires_manual_lifecycle_command: false,
        }
    }
}

/// Repository, tenant, worktree, revision, task, and run scope carried by an observation (#60).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ObservationScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
}

/// Explicit governance linkage state for an observed session event (#60).
///
/// Unknown and unbound observations ALWAYS stay explicit; event IDs and transcripts
/// NEVER fabricate Decapod custody, human identity, or proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GovernanceLinkage {
    Bound {
        repo_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit_sha: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attempt: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree_path: Option<String>,
    },
    Unbound {
        reason: String,
    },
    Unknown {
        reason: String,
    },
}

impl GovernanceLinkage {
    pub fn is_bound(&self) -> bool {
        matches!(self, Self::Bound { .. })
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Bound { .. } => "bound",
            Self::Unbound { .. } => "unbound",
            Self::Unknown { .. } => "unknown",
        }
    }
}

/// Metadata-only tool or run result classification (never carries raw args or output) (#60).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultClass {
    Succeeded,
    Failed,
    Denied,
    TimedOut,
    Cancelled,
    Uncertain,
    #[default]
    Unknown,
}

impl ToolResultClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Denied => "denied",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Uncertain => "uncertain",
            Self::Unknown => "unknown",
        }
    }
}

/// Exact-integer token and cost telemetry attached to a single observed model call
/// or usage correction (#60). Preserves unknown vs zero, estimated vs measured,
/// and strict billing-basis separation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedTokenUsage {
    pub input_tokens: MeteredValue<u64>,
    pub output_tokens: MeteredValue<u64>,
    pub cache_read_tokens: MeteredValue<u64>,
    pub cache_write_tokens: MeteredValue<u64>,
    pub reasoning_tokens: MeteredValue<u64>,
    pub retry_waste_tokens: MeteredValue<u64>,
    pub compaction_tokens: MeteredValue<u64>,
    #[serde(default)]
    pub billing_basis: BillingBasis,
    /// Actual provider-billed marginal API cost (`BillingBasis::MeteredApi` ONLY).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_billed_micro_cost: Option<ExactMicroCost>,
    /// Included/bundled plan allowance usage (`BillingBasis::IncludedOrBundled` ONLY).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_allowance_usage: Option<ExactMicroCost>,
    /// Illustrative list-equivalent valuation (`BillingBasis::IllustrativeListEquivalent` ONLY).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub illustrative_list_equivalent: Option<ExactMicroCost>,
}

impl ObservedTokenUsage {
    /// Construct an all-unobserved usage record (NEVER fabricates `0`).
    pub fn unobserved(reason: impl Into<String>) -> Self {
        let r = reason.into();
        Self {
            input_tokens: MeteredValue::unobserved(r.clone()),
            output_tokens: MeteredValue::unobserved(r.clone()),
            cache_read_tokens: MeteredValue::unobserved(r.clone()),
            cache_write_tokens: MeteredValue::unobserved(r.clone()),
            reasoning_tokens: MeteredValue::unobserved(r.clone()),
            retry_waste_tokens: MeteredValue::unobserved(r.clone()),
            compaction_tokens: MeteredValue::unobserved(r),
            billing_basis: BillingBasis::Unknown,
            actual_billed_micro_cost: None,
            included_allowance_usage: None,
            illustrative_list_equivalent: None,
        }
    }

    /// Validate strict billing-basis separation fail-closed.
    pub fn validate_billing_separation(&self) -> Result<(), String> {
        if let Some(ref billed) = self.actual_billed_micro_cost
            && matches!(
                billed.billing_basis,
                BillingBasis::IncludedOrBundled | BillingBasis::IllustrativeListEquivalent
            )
        {
            return Err(
                "BILLING_BASIS_SEPARATION_VIOLATION: actual_billed_micro_cost cannot carry included_or_bundled or illustrative_list_equivalent basis"
                    .to_string(),
            );
        }
        if let Some(ref bundled) = self.included_allowance_usage
            && bundled.billing_basis != BillingBasis::IncludedOrBundled
        {
            return Err(
                "BILLING_BASIS_SEPARATION_VIOLATION: included_allowance_usage must have included_or_bundled billing_basis"
                    .to_string(),
            );
        }
        if let Some(ref illus) = self.illustrative_list_equivalent {
            if illus.billing_basis != BillingBasis::IllustrativeListEquivalent {
                return Err(
                    "BILLING_BASIS_SEPARATION_VIOLATION: illustrative_list_equivalent must have illustrative_list_equivalent billing_basis"
                        .to_string(),
                );
            }
            if illus.rate_reference.is_none() {
                return Err(
                    "ILLUSTRATIVE_RATE_REQUIRED: illustrative_list_equivalent requires timestamped model/rate/currency reference"
                        .to_string(),
                );
            }
        }
        Ok(())
    }
}

/// Normalized lifecycle, model, tool, retry, rate-limit, compaction, and usage
/// correction event kinds (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionObservationEventKind {
    SessionStarted,
    SessionResumed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prior_session_id: Option<String>,
    },
    SessionCompleted {
        #[serde(default)]
        exit_class: ToolResultClass,
    },
    SessionInterrupted {
        reason_code: String,
    },
    AccountSwitched {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_account_id: Option<String>,
        new_account_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_id: Option<String>,
    },
    RunStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_run_id: Option<String>,
    },
    RunFinished {
        #[serde(default)]
        result_class: ToolResultClass,
        duration_ms: MeteredValue<u64>,
    },
    ToolCall {
        tool_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        #[serde(default)]
        result_class: ToolResultClass,
        duration_ms: MeteredValue<u64>,
        #[serde(default)]
        retry_attempt: u32,
    },
    ModelCall {
        provider_id: String,
        model_id: String,
        duration_ms: MeteredValue<u64>,
        usage: ObservedTokenUsage,
        #[serde(default)]
        retry_attempt: u32,
        #[serde(default)]
        rate_limited: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_reason: Option<String>,
    },
    RetryObserved {
        operation: String,
        attempt: u32,
        backoff_ms: MeteredValue<u64>,
        #[serde(default)]
        rate_limited: bool,
        reason_code: String,
    },
    RateLimitObserved {
        provider_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_id: Option<String>,
        retry_after_ms: MeteredValue<u64>,
    },
    ContextCompaction {
        tokens_before: MeteredValue<u64>,
        tokens_after: MeteredValue<u64>,
        compacted_tokens: MeteredValue<u64>,
        trigger: String,
    },
    UsageCorrection {
        supersedes_source_event_id: String,
        provider_id: String,
        model_id: String,
        corrected_usage: ObservedTokenUsage,
        reason: String,
    },
}

impl SessionObservationEventKind {
    pub fn operation_name(&self) -> &'static str {
        match self {
            Self::SessionStarted => "session.started",
            Self::SessionResumed { .. } => "session.resumed",
            Self::SessionCompleted { .. } => "session.completed",
            Self::SessionInterrupted { .. } => "session.interrupted",
            Self::AccountSwitched { .. } => "account.switched",
            Self::RunStarted { .. } => "run.started",
            Self::RunFinished { .. } => "run.finished",
            Self::ToolCall { .. } => "execute_tool",
            Self::ModelCall { .. } => "chat",
            Self::RetryObserved { .. } => "retry.observed",
            Self::RateLimitObserved { .. } => "rate_limit.observed",
            Self::ContextCompaction { .. } => "context.compaction",
            Self::UsageCorrection { .. } => "usage.correction",
        }
    }
}

/// Canonical normalized session observation event across Pincher and external harnesses (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionObservationEvent {
    #[serde(default = "default_session_observation_schema_version")]
    pub schema_version: String,
    pub session_id: String,
    pub source_event_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sequence: Option<u64>,
    pub harness: ObservedHarnessIdentity,
    #[serde(default)]
    pub scope: ObservationScope,
    pub governance_linkage: GovernanceLinkage,
    pub observed_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_timestamp: Option<DateTime<Utc>>,
    #[serde(default)]
    pub freshness: HostFreshness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_until: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Causal correlation IDs only (NEVER governance authority or proof).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub kind: SessionObservationEventKind,
    /// Metadata-only key/value pairs scrubbed & redacted at source.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
    /// Non-authority invariants: ALWAYS `false` (deserialization rejects `true` fail-closed).
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_readiness: bool,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub infers_custody: bool,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub infers_human_identity: bool,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_spending_authority: bool,
}

impl SessionObservationEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: impl Into<String>,
        source_event_id: impl Into<String>,
        source_sequence: Option<u64>,
        harness: ObservedHarnessIdentity,
        scope: ObservationScope,
        governance_linkage: GovernanceLinkage,
        observed_at: DateTime<Utc>,
        kind: SessionObservationEventKind,
    ) -> Self {
        Self {
            schema_version: SESSION_OBSERVATION_SCHEMA_VERSION.to_string(),
            session_id: session_id.into(),
            source_event_id: source_event_id.into(),
            source_sequence,
            harness,
            scope,
            governance_linkage,
            observed_at,
            event_timestamp: Some(observed_at),
            freshness: HostFreshness::Fresh,
            fresh_until: None,
            expires_at: None,
            trace_id: None,
            span_id: None,
            parent_span_id: None,
            kind,
            metadata: BTreeMap::new(),
            grants_readiness: false,
            infers_custody: false,
            infers_human_identity: false,
            grants_spending_authority: false,
        }
    }

    pub fn dedup_key(&self) -> (String, String) {
        (self.session_id.clone(), self.source_event_id.clone())
    }
}

/// Detected sequence gap for out-of-order / lost event accounting (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequenceGap {
    pub session_id: String,
    pub harness_id: String,
    pub expected_from: u64,
    pub observed_sequence: u64,
    pub missing_sequences: Vec<u64>,
    pub resolved: bool,
}

/// Hard memory and ring-buffer limits for bounded session observation (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundedObservationLimits {
    pub max_total_events: usize,
    pub max_events_per_session: usize,
    pub max_dedup_keys: usize,
    pub max_sessions: usize,
    pub max_event_bytes: usize,
    pub max_diagnostics_entries: usize,
}

impl Default for BoundedObservationLimits {
    fn default() -> Self {
        Self {
            max_total_events: DEFAULT_MAX_OBSERVATION_EVENTS,
            max_events_per_session: DEFAULT_MAX_EVENTS_PER_SESSION,
            max_dedup_keys: DEFAULT_MAX_DEDUP_KEYS,
            max_sessions: DEFAULT_MAX_OBSERVATION_SESSIONS,
            max_event_bytes: MAX_OBSERVATION_EVENT_BYTES,
            max_diagnostics_entries: DEFAULT_MAX_DIAGNOSTICS_ENTRIES,
        }
    }
}

/// Explicit backpressure, drop, reorder, late, and deduplication counters (#60).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BackpressureAccounting {
    pub ring_capacity: usize,
    pub retained_events: usize,
    pub dropped_events: u64,
    pub rejected_oversized_events: u64,
    pub duplicate_events_ignored: u64,
    pub out_of_order_events: u64,
    pub late_events: u64,
    pub gap_events_missing: u64,
    pub high_watermark_reached: bool,
    pub backpressure_active: bool,
}

/// Bounded, source-redacted diagnostic entry recorded during observation (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationDiagnostic {
    pub recorded_at: DateTime<Utc>,
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_event_id: Option<String>,
}

/// Deterministic outcome of ingesting a single [`SessionObservationEvent`] (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "disposition", rename_all = "snake_case")]
pub enum IngestionDisposition {
    Accepted {
        session_id: String,
        source_event_id: String,
        out_of_order: bool,
        late: bool,
        dropped_oldest: bool,
        gap_detected: bool,
        gap_resolved: bool,
        redacted_findings: usize,
        dropped_sensitive_fields: usize,
    },
    DuplicateIgnored {
        session_id: String,
        source_event_id: String,
    },
    Rejected {
        code: String,
        reason: String,
    },
}

/// Per-session normalized rollup with truthful resource receipt and gap visibility (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRollup {
    pub session_id: String,
    pub harness: ObservedHarnessIdentity,
    pub scope: ObservationScope,
    pub governance_linkage: GovernanceLinkage,
    pub first_observed_at: DateTime<Utc>,
    pub last_observed_at: DateTime<Utc>,
    pub freshness: HostFreshness,
    pub event_count: u64,
    pub model_call_count: u64,
    pub tool_call_count: u64,
    pub retry_count: u64,
    pub rate_limit_count: u64,
    pub compaction_count: u64,
    pub correction_count: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub account_switches: Vec<AccountSwitchRecord>,
    pub resource_receipt: ResourceMeterReceipt,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_gaps: Vec<SequenceGap>,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_readiness: bool,
}

/// Read-only Amnion/Darkmatter-consumable projection of observed sessions (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionObservationProjection {
    pub schema_version: String,
    pub projection_revision: u64,
    pub generated_at: DateTime<Utc>,
    pub cache_invalidated_at: DateTime<Utc>,
    pub consent_state: ObservationConsentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter_repo_id: Option<String>,
    /// Always `false` for local-first projection queries.
    pub network_egress_performed: bool,
    /// Always `false`: zero idle polling loops or timers.
    pub idle_polling_enabled: bool,
    pub sessions: Vec<SessionRollup>,
    pub events: Vec<SessionObservationEvent>,
    pub backpressure: BackpressureAccounting,
    pub open_gaps: Vec<SequenceGap>,
    pub diagnostics: Vec<ObservationDiagnostic>,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_readiness: bool,
}

/// Compact observation summary embeddable inside existing [`crate::host_contract::RunDetail`]
/// projections consumed by Amnion and Darkmatter (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionObservationSummary {
    pub schema_version: String,
    pub projection_revision: u64,
    pub consent_state: ObservationConsentState,
    pub observed_session_count: usize,
    pub observed_harnesses: Vec<String>,
    pub unbound_session_count: usize,
    pub dropped_events: u64,
    pub open_gap_count: usize,
    pub backpressure_active: bool,
    pub network_egress_performed: bool,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_readiness: bool,
}

impl SessionObservationProjection {
    pub fn to_summary(&self) -> SessionObservationSummary {
        let mut harnesses = BTreeSet::new();
        let mut unbound_count = 0usize;
        for s in &self.sessions {
            harnesses.insert(s.harness.harness_id.clone());
            if !s.governance_linkage.is_bound() {
                unbound_count += 1;
            }
        }
        SessionObservationSummary {
            schema_version: self.schema_version.clone(),
            projection_revision: self.projection_revision,
            consent_state: self.consent_state,
            observed_session_count: self.sessions.len(),
            observed_harnesses: harnesses.into_iter().collect(),
            unbound_session_count: unbound_count,
            dropped_events: self.backpressure.dropped_events,
            open_gap_count: self.open_gaps.len(),
            backpressure_active: self.backpressure.backpressure_active,
            network_egress_performed: self.network_egress_performed,
            grants_readiness: false,
        }
    }
}

/// Bounded Decapod `observe.ingest` envelope (`<= 256 KiB`, `grants_readiness = false`)
/// aligned with Decapod's `ExternalObservationIngestInput` contract (#2446/#2453/#60).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecapodObservationIngestEnvelope {
    pub schema_version: String,
    pub extension_id: String,
    pub subject_key: String,
    pub domain: String,
    pub entity_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_readiness: bool,
    pub payload: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Internal per-session reconciliation state (persisted atomically across restarts)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RecordedUsageEntry {
    source_event_id: String,
    provider_id: String,
    model_id: String,
    usage: ObservedTokenUsage,
    is_retry: bool,
    duration_ms: MeteredValue<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SessionTracker {
    session_id: String,
    harness: ObservedHarnessIdentity,
    scope: ObservationScope,
    governance_linkage: GovernanceLinkage,
    first_observed_at: DateTime<Utc>,
    last_observed_at: DateTime<Utc>,
    freshness: HostFreshness,
    completed: bool,
    highest_sequence: Option<u64>,
    seen_sequences: BTreeSet<u64>,
    gaps: Vec<SequenceGap>,
    event_count: u64,
    model_call_count: u64,
    tool_call_count: u64,
    retry_count: u64,
    rate_limit_count: u64,
    compaction_count: u64,
    correction_count: u64,
    total_wall_clock_ms: MeteredValue<u64>,
    compaction_tokens: Option<MeteredValue<u64>>,
    account_switches: Vec<AccountSwitchRecord>,
    usage_entries: BTreeMap<String, RecordedUsageEntry>,
    usage_order: VecDeque<String>,
    last_provider_id: String,
    last_model_id: String,
}

impl SessionTracker {
    fn from_event(event: &SessionObservationEvent) -> Self {
        Self {
            session_id: event.session_id.clone(),
            harness: event.harness.clone(),
            scope: event.scope.clone(),
            governance_linkage: event.governance_linkage.clone(),
            first_observed_at: event.observed_at,
            last_observed_at: event.observed_at,
            freshness: event.freshness,
            completed: false,
            highest_sequence: None,
            seen_sequences: BTreeSet::new(),
            gaps: Vec::new(),
            event_count: 0,
            model_call_count: 0,
            tool_call_count: 0,
            retry_count: 0,
            rate_limit_count: 0,
            compaction_count: 0,
            correction_count: 0,
            total_wall_clock_ms: MeteredValue::observed(0),
            compaction_tokens: None,
            account_switches: Vec::new(),
            usage_entries: BTreeMap::new(),
            usage_order: VecDeque::new(),
            last_provider_id: "unknown".to_string(),
            last_model_id: "unknown".to_string(),
        }
    }

    fn build_resource_receipt(&self) -> ResourceMeterReceipt {
        let custody = CustodyBinding {
            repository: self
                .scope
                .repo_id
                .as_deref()
                .and_then(|r| RepositoryRef::new(r).ok()),
            session: SessionRef::new(&self.session_id).ok(),
            task: self
                .scope
                .task_id
                .as_deref()
                .and_then(|t| TaskRef::new(t).ok()),
            work_unit: None,
            workspace: self
                .scope
                .worktree_path
                .as_deref()
                .and_then(|w| WorkspaceRef::new(w).ok()),
        };

        let mut acc = ResourceMeterAccumulator::new(
            self.scope
                .run_id
                .clone()
                .unwrap_or_else(|| format!("obs_session_{}", self.session_id)),
            custody,
            self.last_model_id.clone(),
            self.last_provider_id.clone(),
        )
        .with_git_anchor(
            self.scope.commit_sha.clone(),
            self.scope.branch.clone(),
            None,
        );

        let mut any_usage_applied = false;
        for entry in self.usage_entries.values() {
            apply_observed_usage_to_accumulator(&mut acc, &entry.usage, !any_usage_applied);
            any_usage_applied = true;
            if entry.usage.billing_basis != BillingBasis::Unknown
                && acc.billing_basis == BillingBasis::Unknown
            {
                acc.billing_basis = entry.usage.billing_basis;
            }
            if let Some(ref billed) = entry.usage.actual_billed_micro_cost {
                let _ = acc.set_or_add_typed_micro_cost(billed.clone());
            }
            if let Some(ref bundled) = entry.usage.included_allowance_usage {
                let _ = acc.record_bundled_allowance_usage(
                    bundled.micro_units.clone(),
                    bundled.denominator,
                    bundled.unit.clone(),
                );
            }
            if let Some(ref illus) = entry.usage.illustrative_list_equivalent
                && let Some(ref rate_ref) = illus.rate_reference
            {
                let _ = acc.record_illustrative_list_equivalent(
                    illus.micro_units.clone(),
                    illus.denominator,
                    illus.unit.clone(),
                    rate_ref.clone(),
                );
            }
        }

        acc.wall_clock_ms = self.total_wall_clock_ms.clone();
        acc.tool_invocations = MeteredValue::observed(self.tool_call_count);
        acc.retry_count = MeteredValue::observed(self.retry_count);
        if let Some(ref ct) = self.compaction_tokens {
            merge_metered_u64_opt(&mut acc.compaction_tokens, ct);
        }

        acc.set_account_attribution(ResourceAccountAttribution {
            account_id: self.harness.account_id.clone(),
            harness_id: Some(self.harness.harness_id.clone()),
            source_provider: Some(self.last_provider_id.clone()),
            switch_count: self.account_switches.len() as u32,
            switches: self.account_switches.clone(),
            attribution_verified: self.harness.account_id.is_some(),
            grants_spending_authority: false,
        });

        acc.finalize_receipt(None)
    }

    fn to_rollup(&self) -> SessionRollup {
        SessionRollup {
            session_id: self.session_id.clone(),
            harness: self.harness.clone(),
            scope: self.scope.clone(),
            governance_linkage: self.governance_linkage.clone(),
            first_observed_at: self.first_observed_at,
            last_observed_at: self.last_observed_at,
            freshness: self.freshness,
            event_count: self.event_count,
            model_call_count: self.model_call_count,
            tool_call_count: self.tool_call_count,
            retry_count: self.retry_count,
            rate_limit_count: self.rate_limit_count,
            compaction_count: self.compaction_count,
            correction_count: self.correction_count,
            account_switches: self.account_switches.clone(),
            resource_receipt: self.build_resource_receipt(),
            open_gaps: self.gaps.iter().filter(|g| !g.resolved).cloned().collect(),
            grants_readiness: false,
        }
    }
}

fn merge_metered_u64(target: &mut MeteredValue<u64>, sample: &MeteredValue<u64>, is_first: bool) {
    match sample {
        MeteredValue::Observed { value } => {
            if is_first && matches!(target, MeteredValue::Unobserved { .. }) {
                *target = MeteredValue::observed(*value);
            } else {
                target.add_observed(*value);
            }
        }
        MeteredValue::Estimated { value, basis } => {
            if is_first && matches!(target, MeteredValue::Unobserved { .. }) {
                *target = MeteredValue::estimated(*value, basis.clone());
            } else {
                target.add_estimated(*value, basis.clone());
            }
        }
        MeteredValue::Incomplete {
            partial_value,
            reason,
        } => {
            if is_first && matches!(target, MeteredValue::Unobserved { .. }) {
                *target = MeteredValue::incomplete(*partial_value, reason.clone());
            } else {
                target.add_observed(*partial_value);
                target.mark_unobserved(reason.clone());
            }
        }
        MeteredValue::Unobserved { reason } => {
            target.mark_unobserved(reason.clone());
        }
        MeteredValue::Overflow { reason } => {
            *target = MeteredValue::Overflow {
                reason: reason.clone(),
            };
        }
    }
}

fn merge_metered_u64_opt(target: &mut Option<MeteredValue<u64>>, sample: &MeteredValue<u64>) {
    if matches!(sample, MeteredValue::Unobserved { .. }) && target.is_none() {
        *target = Some(sample.clone());
        return;
    }
    match target {
        Some(existing) => merge_metered_u64(existing, sample, false),
        None => *target = Some(sample.clone()),
    }
}

fn apply_observed_usage_to_accumulator(
    acc: &mut ResourceMeterAccumulator,
    usage: &ObservedTokenUsage,
    is_first: bool,
) {
    merge_metered_u64(&mut acc.input_tokens, &usage.input_tokens, is_first);
    merge_metered_u64(&mut acc.output_tokens, &usage.output_tokens, is_first);
    merge_metered_u64(
        &mut acc.cached_input_tokens,
        &usage.cache_read_tokens,
        is_first,
    );
    merge_metered_u64_opt(&mut acc.cache_write_tokens, &usage.cache_write_tokens);
    merge_metered_u64(&mut acc.reasoning_tokens, &usage.reasoning_tokens, is_first);
    if !matches!(usage.retry_waste_tokens, MeteredValue::Unobserved { .. }) {
        merge_metered_u64(
            &mut acc.retry_waste_tokens,
            &usage.retry_waste_tokens,
            false,
        );
    }
    if !matches!(usage.compaction_tokens, MeteredValue::Unobserved { .. }) {
        merge_metered_u64_opt(&mut acc.compaction_tokens, &usage.compaction_tokens);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedObservationState {
    schema_version: String,
    limits: BoundedObservationLimits,
    consent: Option<ObservationConsentGrant>,
    withdrawal_receipts: Vec<ObservationConsentWithdrawalReceipt>,
    events: VecDeque<SessionObservationEvent>,
    dedup_order: VecDeque<(String, String)>,
    sessions: BTreeMap<String, SessionTracker>,
    backpressure: BackpressureAccounting,
    diagnostics: VecDeque<ObservationDiagnostic>,
    exported_keys: BTreeSet<(String, String, String)>,
    projection_revision: u64,
    cache_invalidated_at: DateTime<Utc>,
}

// ---------------------------------------------------------------------------
// 3. Opt-In GenAI OpenTelemetry / OTLP Import & Export Adapter
// ---------------------------------------------------------------------------

/// Fail-closed destination policy for opt-in GenAI OTLP export (#60).
///
/// Defaults to `enabled = false`, `local_only_mode = true`, `metadata_only = true`
/// so local operation performs ZERO ambient network egress and requires ZERO
/// collector or backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtelExportDestinationPolicy {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub local_only_mode: bool,
    #[serde(default)]
    pub allowed_destinations: Vec<String>,
    #[serde(default = "default_true")]
    pub metadata_only: bool,
    #[serde(default = "default_semconv_version")]
    pub semconv_version: String,
    #[serde(default = "default_observation_data_policy")]
    pub data_governance: DataGovernancePolicy,
}

fn default_semconv_version() -> String {
    OTEL_GENAI_SEMCONV_VERSION.to_string()
}

impl Default for OtelExportDestinationPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            local_only_mode: true,
            allowed_destinations: Vec::new(),
            metadata_only: true,
            semconv_version: OTEL_GENAI_SEMCONV_VERSION.to_string(),
            data_governance: default_observation_data_policy(),
        }
    }
}

/// Typed fail-closed error returned by the opt-in GenAI OTel/OTLP adapter (#60).
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OtelAdapterError {
    #[error("{code}: {message}")]
    Denied {
        code: String,
        message: String,
        audit_receipt: Option<Box<ToolGuardAuditReceipt>>,
    },
    #[error("{code}: {message}")]
    MalformedSpan { code: String, message: String },
    #[error("{code}: {message}")]
    AuthorityInjection { code: String, message: String },
    #[error("{code}: {message}")]
    PayloadOversized { code: String, message: String },
}

impl OtelAdapterError {
    pub fn code(&self) -> &str {
        match self {
            Self::Denied { code, .. }
            | Self::MalformedSpan { code, .. }
            | Self::AuthorityInjection { code, .. }
            | Self::PayloadOversized { code, .. } => code,
        }
    }
}

impl OtelExportDestinationPolicy {
    /// Validate an OTLP export destination fail-closed against local-only policy,
    /// repo [`DataGovernancePolicy`] egress rules, and explicit opt-in destination list.
    pub fn validate_destination(
        &self,
        destination: &str,
    ) -> Result<(String, ToolGuardAuditReceipt), OtelAdapterError> {
        let guard = ToolExecutionGuard::new(self.data_governance.clone()).map_err(|e| {
            OtelAdapterError::Denied {
                code: "OTEL_POLICY_INVALID".to_string(),
                message: e.to_string(),
                audit_receipt: None,
            }
        })?;
        let (egress_allowed, audit) =
            guard.evaluate_egress_url("otel_export", "otel_destination", destination);

        if self.local_only_mode {
            return Err(OtelAdapterError::Denied {
                code: "OTEL_LOCAL_ONLY_NO_EGRESS".to_string(),
                message:
                    "local_only_mode is active; remote OTLP export is refused with zero egress"
                        .to_string(),
                audit_receipt: Some(Box::new(audit)),
            });
        }
        if !self.enabled {
            return Err(OtelAdapterError::Denied {
                code: "OTEL_EXPORT_DISABLED".to_string(),
                message: "OTLP export is strictly opt-in and currently disabled".to_string(),
                audit_receipt: Some(Box::new(audit)),
            });
        }
        if !egress_allowed {
            return Err(OtelAdapterError::Denied {
                code: audit.code.clone(),
                message: audit.reason.clone(),
                audit_receipt: Some(Box::new(audit)),
            });
        }
        let sanitized = normalize_destination_without_query(destination).ok_or_else(|| {
            OtelAdapterError::Denied {
                code: "OTEL_DESTINATION_MALFORMED".to_string(),
                message: "OTLP destination URL is malformed".to_string(),
                audit_receipt: Some(Box::new(audit.clone())),
            }
        })?;
        let explicitly_approved = self.allowed_destinations.iter().any(|allowed| {
            normalize_destination_without_query(allowed)
                .is_some_and(|norm| norm.eq_ignore_ascii_case(&sanitized))
        });
        if !explicitly_approved {
            return Err(OtelAdapterError::Denied {
                code: "OTEL_DESTINATION_DENIED".to_string(),
                message: format!(
                    "destination `{sanitized}` is not in the explicit opt-in OTLP destination allowlist"
                ),
                audit_receipt: Some(Box::new(audit)),
            });
        }
        Ok((sanitized, audit))
    }
}

fn normalize_destination_without_query(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if scheme.is_empty() || rest.is_empty() {
        return None;
    }
    let without_frag = rest.split('#').next().unwrap_or(rest);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    let (authority, path) = match without_query.find('/') {
        Some(idx) => (&without_query[..idx], &without_query[idx..]),
        None => (without_query, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(format!(
        "{}://{}{}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase(),
        path.trim_end_matches('/')
    ))
}

/// Standard OTLP JSON attribute value (exact integers, strings, booleans; ZERO floats).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OtlpAnyValue {
    StringValue(String),
    IntValue(String),
    BoolValue(bool),
}

impl OtlpAnyValue {
    pub fn string(v: impl Into<String>) -> Self {
        Self::StringValue(v.into())
    }

    pub fn int(v: u64) -> Self {
        Self::IntValue(v.to_string())
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::StringValue(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::IntValue(s) => s.trim().parse::<u64>().ok(),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::BoolValue(b) => Some(*b),
            Self::StringValue(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtlpKeyValue {
    pub key: String,
    pub value: OtlpAnyValue,
}

impl OtlpKeyValue {
    pub fn str_attr(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            value: OtlpAnyValue::string(value),
        }
    }

    pub fn int_attr(key: impl Into<String>, value: u64) -> Self {
        Self {
            key: key.into(),
            value: OtlpAnyValue::int(value),
        }
    }

    pub fn bool_attr(key: impl Into<String>, value: bool) -> Self {
        Self {
            key: key.into(),
            value: OtlpAnyValue::BoolValue(value),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OtlpResource {
    #[serde(default)]
    pub attributes: Vec<OtlpKeyValue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtlpInstrumentationScope {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtlpSpanStatus {
    pub code: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpSpan {
    pub trace_id: String,
    pub span_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub kind: u32,
    pub start_time_unix_nano: String,
    pub end_time_unix_nano: String,
    #[serde(default)]
    pub attributes: Vec<OtlpKeyValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<OtlpSpanStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpScopeSpans {
    pub scope: OtlpInstrumentationScope,
    #[serde(default)]
    pub spans: Vec<OtlpSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpResourceSpans {
    #[serde(default)]
    pub resource: OtlpResource,
    #[serde(default)]
    pub scope_spans: Vec<OtlpScopeSpans>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_url: Option<String>,
}

/// Standards-compatible OTLP/JSON trace export envelope pinned to GenAI semconv (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OtlpTraceExportPayload {
    pub resource_spans: Vec<OtlpResourceSpans>,
}

/// Deterministic receipt returned by opt-in OTLP export (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtlpExportReceipt {
    pub schema_version: String,
    pub semconv_version: String,
    pub destination_sanitized: String,
    pub metadata_only: bool,
    pub exported_span_count: usize,
    pub duplicate_skipped_count: usize,
    pub redacted_field_count: usize,
    pub dropped_sensitive_attributes: usize,
    /// Pure serialization boundary: caller transport decides delivery; adapter itself performs zero network I/O.
    pub network_egress_performed: bool,
    pub audit_receipt: ToolGuardAuditReceipt,
    pub payload_digest: String,
    pub payload: OtlpTraceExportPayload,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_readiness: bool,
}

/// Deterministic receipt returned by opt-in OTLP import (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtlpImportReceipt {
    pub schema_version: String,
    pub semconv_version: String,
    pub imported_count: usize,
    pub duplicate_ignored_count: usize,
    pub rejected_span_count: usize,
    pub stripped_sensitive_attributes: usize,
    pub redacted_findings_count: usize,
    pub diagnostics: Vec<ObservationDiagnostic>,
    #[serde(default, deserialize_with = "deserialize_always_false")]
    pub grants_readiness: bool,
}

fn is_valid_hex_id(raw: &str, expected_len: usize) -> bool {
    raw.len() == expected_len
        && raw.bytes().all(|b| b.is_ascii_hexdigit())
        && raw.bytes().any(|b| b != b'0')
}

fn is_authority_injection_attribute(key: &str, value: &OtlpAnyValue) -> bool {
    let k = key.trim().to_ascii_lowercase();
    let truthy = value.as_bool() == Some(true);
    if truthy
        && matches!(
            k.as_str(),
            "grants_readiness"
                | "pincher.observation.grants_readiness"
                | "decapod.grants_readiness"
                | "proof_verified"
                | "decapod.proof_verified"
                | "authoritative"
                | "publication_ready"
                | "custody_verified"
                | "infers_custody"
                | "infers_human_identity"
                | "grants_spending_authority"
        )
    {
        return true;
    }
    if let Some(s) = value.as_str() {
        let sl = s.trim().to_ascii_lowercase();
        if matches!(
            k.as_str(),
            "decapod.authority"
                | "authority_status"
                | "pincher.observation.authority"
                | "proof.status"
        ) && matches!(
            sl.as_str(),
            "verified" | "verified_current" | "authoritative" | "approved" | "passed_proof"
        ) {
            return true;
        }
    }
    false
}

fn derive_trace_id(session_id: &str) -> String {
    let hex = sha256_hex(format!("pincher-trace:{session_id}").as_bytes());
    hex[..32].to_string()
}

fn derive_span_id(session_id: &str, source_event_id: &str) -> String {
    let hex = sha256_hex(format!("pincher-span:{session_id}:{source_event_id}").as_bytes());
    hex[..16].to_string()
}

fn datetime_to_unix_nanos_str(dt: DateTime<Utc>) -> String {
    dt.timestamp_nanos_opt()
        .map(|n| n.max(0).to_string())
        .unwrap_or_else(|| "0".to_string())
}

fn parse_unix_nanos(raw: &str) -> Option<DateTime<Utc>> {
    let nanos = raw.trim().parse::<i64>().ok()?;
    if nanos <= 0 {
        return None;
    }
    let secs = nanos / 1_000_000_000;
    let sub_nanos = (nanos % 1_000_000_000) as u32;
    DateTime::from_timestamp(secs, sub_nanos)
}

// ---------------------------------------------------------------------------
// 4. Bounded Local-First Session Observation Reconciler
// ---------------------------------------------------------------------------

/// Bounded, zero-idle-polling session observation ingestion & reconciliation engine (#60).
///
/// Persists atomically under Pincher's existing [`RunEventStore`] directory when
/// configured so deduplication `(session_id, source_event_id)`, consent withdrawal
/// boundaries, sequence gap tracking, and resource receipts survive host restarts
/// without introducing any new daemon, server, or database.
#[derive(Debug, Clone)]
pub struct SessionObservationReconciler {
    limits: BoundedObservationLimits,
    data_policy: DataGovernancePolicy,
    consent: Option<ObservationConsentGrant>,
    withdrawal_receipts: Vec<ObservationConsentWithdrawalReceipt>,
    events: VecDeque<SessionObservationEvent>,
    dedup_order: VecDeque<(String, String)>,
    dedup_index: BTreeSet<(String, String)>,
    sessions: BTreeMap<String, SessionTracker>,
    backpressure: BackpressureAccounting,
    diagnostics: VecDeque<ObservationDiagnostic>,
    exported_keys: BTreeSet<(String, String, String)>,
    projection_revision: u64,
    cache_invalidated_at: DateTime<Utc>,
    cached_projections: BTreeMap<(Option<String>, Option<String>), SessionObservationProjection>,
    persistence_path: Option<PathBuf>,
}

impl SessionObservationReconciler {
    pub fn new(limits: BoundedObservationLimits, data_policy: DataGovernancePolicy) -> Self {
        let now = Utc::now();
        let ring_capacity = limits.max_total_events.max(1);
        Self {
            limits,
            data_policy,
            consent: None,
            withdrawal_receipts: Vec::new(),
            events: VecDeque::new(),
            dedup_order: VecDeque::new(),
            dedup_index: BTreeSet::new(),
            sessions: BTreeMap::new(),
            backpressure: BackpressureAccounting {
                ring_capacity,
                ..Default::default()
            },
            diagnostics: VecDeque::new(),
            exported_keys: BTreeSet::new(),
            projection_revision: 0,
            cache_invalidated_at: now,
            cached_projections: BTreeMap::new(),
            persistence_path: None,
        }
    }

    pub fn with_default_limits() -> Self {
        Self::new(
            BoundedObservationLimits::default(),
            default_observation_data_policy(),
        )
    }

    /// Load persisted local-first observation state from [`RunEventStore`], or
    /// initialize fresh bounded state bound to that atomic file path.
    pub fn load_or_new(
        store: &RunEventStore,
        namespace: &str,
        limits: BoundedObservationLimits,
        data_policy: DataGovernancePolicy,
    ) -> Result<Self> {
        let path = store.session_observation_state_path(namespace);
        if path.exists() {
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("failed to read observation state {}", path.display()))?;
            let persisted: PersistedObservationState = serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse observation state {}", path.display()))?;
            let dedup_index: BTreeSet<(String, String)> =
                persisted.dedup_order.iter().cloned().collect();
            let mut rec = Self {
                limits: persisted.limits,
                data_policy,
                consent: persisted.consent,
                withdrawal_receipts: persisted.withdrawal_receipts,
                events: persisted.events,
                dedup_order: persisted.dedup_order,
                dedup_index,
                sessions: persisted.sessions,
                backpressure: persisted.backpressure,
                diagnostics: persisted.diagnostics,
                exported_keys: persisted.exported_keys,
                projection_revision: persisted.projection_revision,
                cache_invalidated_at: persisted.cache_invalidated_at,
                cached_projections: BTreeMap::new(),
                persistence_path: Some(path),
            };
            rec.backpressure.retained_events = rec.events.len();
            return Ok(rec);
        }
        let mut rec = Self::new(limits, data_policy);
        rec.persistence_path = Some(path);
        Ok(rec)
    }

    pub fn persistence_path(&self) -> Option<&Path> {
        self.persistence_path.as_deref()
    }

    pub fn consent(&self) -> Option<&ObservationConsentGrant> {
        self.consent.as_ref()
    }

    pub fn consent_state(&self, now: DateTime<Utc>) -> ObservationConsentState {
        self.consent
            .as_ref()
            .map_or(ObservationConsentState::Absent, |c| c.effective_state(now))
    }

    pub fn withdrawal_receipts(&self) -> &[ObservationConsentWithdrawalReceipt] {
        &self.withdrawal_receipts
    }

    pub fn backpressure(&self) -> &BackpressureAccounting {
        &self.backpressure
    }

    pub fn projection_revision(&self) -> u64 {
        self.projection_revision
    }

    pub fn cached_projection_count(&self) -> usize {
        self.cached_projections.len()
    }

    /// Install an explicit scoped [`ObservationConsentGrant`].
    pub fn grant_consent(&mut self, grant: ObservationConsentGrant) -> Result<(), String> {
        if grant.grants_readiness || grant.verifies_human_custody {
            return Err(
                "OBSERVATION_AUTHORITY_VIOLATION: consent grant cannot grant readiness or custody"
                    .to_string(),
            );
        }
        if grant.consent_digest != grant.compute_digest() {
            return Err("CONSENT_DIGEST_MISMATCH: consent_digest does not verify".to_string());
        }
        self.consent = Some(grant);
        self.bump_revision_and_invalidate(Utc::now());
        self.persist_best_effort();
        Ok(())
    }

    /// Immediately withdraw active observation consent, emit a digest-verified
    /// [`ObservationConsentWithdrawalReceipt`], invalidate all cached projections,
    /// and block all subsequent ingestion and export (persisted across restarts).
    pub fn withdraw_consent(
        &mut self,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<ObservationConsentWithdrawalReceipt, String> {
        let Some(ref mut grant) = self.consent else {
            return Err(
                "CONSENT_NOT_GRANTED: no observation consent grant to withdraw".to_string(),
            );
        };
        let (clean_reason, _) = sanitize_observation_text(&reason.into(), &self.data_policy);
        let bounded_reason = bounded_str(&clean_reason, MAX_OBSERVATION_DIAGNOSTIC_CHARS);
        grant.state = ObservationConsentState::Withdrawn;
        grant.revoked_at = Some(now);
        grant.withdrawal_reason = Some(bounded_reason.clone());
        grant.consent_digest = grant.compute_digest();
        let consent_id = grant.consent_id.clone();

        self.bump_revision_and_invalidate(now);
        let mut receipt = ObservationConsentWithdrawalReceipt {
            schema_version: OBSERVATION_CONSENT_WITHDRAWAL_SCHEMA_VERSION.to_string(),
            receipt_id: format!("ocw_{}", ulid::Ulid::new().to_string().to_lowercase()),
            consent_id,
            withdrawn_at: now,
            reason: bounded_reason,
            effective_immediately: true,
            invalidated_projection_revision: self.projection_revision,
            purged_cached_projections: true,
            subsequent_ingestion_blocked: true,
            subsequent_export_blocked: true,
            grants_readiness: false,
            receipt_digest: String::new(),
        };
        receipt.receipt_digest = receipt.compute_digest();
        self.withdrawal_receipts.push(receipt.clone());
        if self.withdrawal_receipts.len() > 64 {
            let drain = self.withdrawal_receipts.len() - 64;
            self.withdrawal_receipts.drain(0..drain);
        }
        self.record_diagnostic(
            now,
            "CONSENT_WITHDRAWN",
            format!(
                "observation consent `{}` withdrawn immediately; cached projections purged",
                receipt.consent_id
            ),
            None,
            None,
        );
        self.persist_best_effort();
        Ok(receipt)
    }

    /// Invalidate all cached projections immediately.
    pub fn invalidate_cache(&mut self, now: DateTime<Utc>) {
        self.bump_revision_and_invalidate(now);
    }

    fn bump_revision_and_invalidate(&mut self, now: DateTime<Utc>) {
        self.projection_revision = self.projection_revision.saturating_add(1);
        self.cache_invalidated_at = now;
        self.cached_projections.clear();
    }

    fn record_diagnostic(
        &mut self,
        now: DateTime<Utc>,
        code: impl Into<String>,
        message: impl Into<String>,
        session_id: Option<String>,
        source_event_id: Option<String>,
    ) {
        let (clean, _) = sanitize_observation_text(&message.into(), &self.data_policy);
        let entry = ObservationDiagnostic {
            recorded_at: now,
            code: code.into(),
            message: bounded_str(&clean, MAX_OBSERVATION_DIAGNOSTIC_CHARS),
            session_id,
            source_event_id,
        };
        self.diagnostics.push_back(entry);
        let cap = self.limits.max_diagnostics_entries.max(1);
        while self.diagnostics.len() > cap {
            self.diagnostics.pop_front();
        }
    }

    /// Persist bounded state atomically to [`RunEventStore`]'s local-first path.
    pub fn persist(&self) -> Result<()> {
        let Some(ref path) = self.persistence_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create observation dir {}", parent.display())
            })?;
        }
        let state = PersistedObservationState {
            schema_version: SESSION_OBSERVATION_SCHEMA_VERSION.to_string(),
            limits: self.limits.clone(),
            consent: self.consent.clone(),
            withdrawal_receipts: self.withdrawal_receipts.clone(),
            events: self.events.clone(),
            dedup_order: self.dedup_order.clone(),
            sessions: self.sessions.clone(),
            backpressure: self.backpressure.clone(),
            diagnostics: self.diagnostics.clone(),
            exported_keys: self.exported_keys.clone(),
            projection_revision: self.projection_revision,
            cache_invalidated_at: self.cache_invalidated_at,
        };
        let body = serde_json::to_string(&state)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, body)?;
        fs::rename(&tmp, path)?;
        Ok(())
    }

    fn persist_best_effort(&self) {
        let _ = self.persist();
    }

    /// Ingest a single normalized [`SessionObservationEvent`] under consent,
    /// non-authority, source-redaction, bounded-size, deduplication, gap-detection,
    /// and backpressure invariants (#60).
    pub fn ingest_event(
        &mut self,
        mut event: SessionObservationEvent,
        now: DateTime<Utc>,
    ) -> IngestionDisposition {
        // 1. Explicit consent boundary (fail-closed on absent, expired, withdrawn, or out-of-scope).
        let Some(ref consent) = self.consent else {
            let reason = "explicit observation consent is required before ingesting session events"
                .to_string();
            self.record_diagnostic(
                now,
                "CONSENT_NOT_GRANTED",
                reason.clone(),
                Some(event.session_id.clone()),
                Some(event.source_event_id.clone()),
            );
            return IngestionDisposition::Rejected {
                code: "CONSENT_NOT_GRANTED".to_string(),
                reason,
            };
        };
        if let Err(denial) = consent.permits_event(&event, now) {
            if matches!(
                denial.code.as_str(),
                "CONSENT_EXPIRED" | "CONSENT_WITHDRAWN"
            ) {
                self.bump_revision_and_invalidate(now);
            }
            self.record_diagnostic(
                now,
                denial.code.clone(),
                denial.reason.clone(),
                Some(event.session_id.clone()),
                Some(event.source_event_id.clone()),
            );
            return IngestionDisposition::Rejected {
                code: denial.code,
                reason: denial.reason,
            };
        }

        // 2. Non-authority and identifier validation (fail-closed).
        if event.grants_readiness
            || event.infers_custody
            || event.infers_human_identity
            || event.grants_spending_authority
        {
            let reason =
                "session observations cannot assert readiness, custody, human identity, or spending authority"
                    .to_string();
            self.record_diagnostic(
                now,
                "OBSERVATION_AUTHORITY_VIOLATION",
                reason.clone(),
                Some(event.session_id.clone()),
                Some(event.source_event_id.clone()),
            );
            return IngestionDisposition::Rejected {
                code: "OBSERVATION_AUTHORITY_VIOLATION".to_string(),
                reason,
            };
        }
        if event.session_id.trim().is_empty()
            || event.source_event_id.trim().is_empty()
            || event.session_id.chars().any(char::is_control)
            || event.source_event_id.chars().any(char::is_control)
        {
            let reason =
                "session_id and source_event_id must be non-empty without control characters"
                    .to_string();
            return IngestionDisposition::Rejected {
                code: "OBSERVATION_INVALID_ID".to_string(),
                reason,
            };
        }

        // 3. Billing-basis separation validation on model/usage events.
        match &event.kind {
            SessionObservationEventKind::ModelCall { usage, .. } => {
                if let Err(err) = usage.validate_billing_separation() {
                    self.record_diagnostic(
                        now,
                        "BILLING_BASIS_SEPARATION_VIOLATION",
                        err.clone(),
                        Some(event.session_id.clone()),
                        Some(event.source_event_id.clone()),
                    );
                    return IngestionDisposition::Rejected {
                        code: "BILLING_BASIS_SEPARATION_VIOLATION".to_string(),
                        reason: err,
                    };
                }
            }
            SessionObservationEventKind::UsageCorrection {
                corrected_usage, ..
            } => {
                if let Err(err) = corrected_usage.validate_billing_separation() {
                    self.record_diagnostic(
                        now,
                        "BILLING_BASIS_SEPARATION_VIOLATION",
                        err.clone(),
                        Some(event.session_id.clone()),
                        Some(event.source_event_id.clone()),
                    );
                    return IngestionDisposition::Rejected {
                        code: "BILLING_BASIS_SEPARATION_VIOLATION".to_string(),
                        reason: err,
                    };
                }
            }
            _ => {}
        }

        // 4. Source-side metadata-only stripping & secret/PII redaction BEFORE persistence.
        let (redacted_findings, dropped_sensitive_fields) =
            self.sanitize_event_in_place(&mut event);

        // 5. Enforce bounded serialized event size.
        let encoded_len = serde_json::to_vec(&event)
            .map(|b| b.len())
            .unwrap_or(usize::MAX);
        if encoded_len > self.limits.max_event_bytes {
            self.backpressure.rejected_oversized_events = self
                .backpressure
                .rejected_oversized_events
                .saturating_add(1);
            let reason = format!(
                "serialized event ({encoded_len} bytes) exceeds limit ({} bytes)",
                self.limits.max_event_bytes
            );
            self.record_diagnostic(
                now,
                "OBSERVATION_EVENT_OVERSIZED",
                reason.clone(),
                Some(event.session_id.clone()),
                Some(event.source_event_id.clone()),
            );
            return IngestionDisposition::Rejected {
                code: "OBSERVATION_EVENT_OVERSIZED".to_string(),
                reason,
            };
        }

        // 6. Stable `(session_id, source_event_id)` deduplication across restarts and switches.
        let dedup_key = event.dedup_key();
        if self.dedup_index.contains(&dedup_key) {
            self.backpressure.duplicate_events_ignored =
                self.backpressure.duplicate_events_ignored.saturating_add(1);
            return IngestionDisposition::DuplicateIgnored {
                session_id: dedup_key.0,
                source_event_id: dedup_key.1,
            };
        }

        // Register dedup key with bounded retention.
        self.dedup_index.insert(dedup_key.clone());
        self.dedup_order.push_back(dedup_key.clone());
        let max_dedup = self.limits.max_dedup_keys.max(1);
        while self.dedup_order.len() > max_dedup {
            if let Some(evicted) = self.dedup_order.pop_front() {
                self.dedup_index.remove(&evicted);
            }
        }

        // 7. Enforce bounded session count (evict oldest idle session if cap reached).
        if !self.sessions.contains_key(&event.session_id)
            && self.sessions.len() >= self.limits.max_sessions.max(1)
            && let Some(oldest_sid) = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.last_observed_at)
                .map(|(k, _)| k.clone())
        {
            self.sessions.remove(&oldest_sid);
        }

        // 8. Sequence out-of-order, late-arrival, and lost-event gap detection.
        let tracker = self
            .sessions
            .entry(event.session_id.clone())
            .or_insert_with(|| SessionTracker::from_event(&event));

        let mut out_of_order = false;
        let mut gap_detected = false;
        let mut gap_resolved = false;
        let mut late = false;

        if event.fresh_until.is_some_and(|fu| now > fu)
            || event.expires_at.is_some_and(|ex| now > ex)
            || tracker.completed
        {
            late = true;
            event.freshness = HostFreshness::Stale;
            self.backpressure.late_events = self.backpressure.late_events.saturating_add(1);
        }

        if let Some(seq) = event.source_sequence {
            if let Some(highest) = tracker.highest_sequence {
                if seq > highest.saturating_add(1) {
                    let missing_start = highest.saturating_add(1);
                    let missing_count = seq - missing_start;
                    // Cap stored individual missing sequence entries per gap to avoid DoS
                    // while accounting exact missing count in backpressure.
                    let missing_vec: Vec<u64> = (missing_start..seq).take(64).collect();
                    tracker.gaps.push(SequenceGap {
                        session_id: event.session_id.clone(),
                        harness_id: event.harness.harness_id.clone(),
                        expected_from: missing_start,
                        observed_sequence: seq,
                        missing_sequences: missing_vec,
                        resolved: false,
                    });
                    self.backpressure.gap_events_missing = self
                        .backpressure
                        .gap_events_missing
                        .saturating_add(missing_count);
                    gap_detected = true;
                    tracker.highest_sequence = Some(seq);
                } else if seq < highest {
                    out_of_order = true;
                    self.backpressure.out_of_order_events =
                        self.backpressure.out_of_order_events.saturating_add(1);
                    if !late {
                        late = true;
                        event.freshness = HostFreshness::Stale;
                        self.backpressure.late_events =
                            self.backpressure.late_events.saturating_add(1);
                    }
                    // Check if this late event resolves or shrinks an open gap.
                    for gap in &mut tracker.gaps {
                        if !gap.resolved
                            && let Some(pos) = gap.missing_sequences.iter().position(|&m| m == seq)
                        {
                            gap.missing_sequences.remove(pos);
                            self.backpressure.gap_events_missing =
                                self.backpressure.gap_events_missing.saturating_sub(1);
                            if gap.missing_sequences.is_empty() {
                                gap.resolved = true;
                                gap_resolved = true;
                            }
                            break;
                        }
                    }
                } else {
                    tracker.highest_sequence = Some(seq);
                }
            } else {
                tracker.highest_sequence = Some(seq);
            }
            tracker.seen_sequences.insert(seq);
            if tracker.seen_sequences.len() > 2_048
                && let Some(&first_seq) = tracker.seen_sequences.iter().next()
            {
                tracker.seen_sequences.remove(&first_seq);
            }
        }

        // 9. Update session rollup & truthful resource receipt state.
        tracker.event_count = tracker.event_count.saturating_add(1);
        if event.observed_at > tracker.last_observed_at {
            tracker.last_observed_at = event.observed_at;
        }
        if event.observed_at < tracker.first_observed_at {
            tracker.first_observed_at = event.observed_at;
        }
        if event.freshness == HostFreshness::Stale {
            tracker.freshness = HostFreshness::Stale;
        }
        if event.governance_linkage.is_bound() && !tracker.governance_linkage.is_bound() {
            tracker.governance_linkage = event.governance_linkage.clone();
        }
        if let Some(ref acct) = event.harness.account_id
            && tracker.harness.account_id.as_deref() != Some(acct.as_str())
        {
            if tracker.harness.account_id.is_some() {
                tracker.account_switches.push(AccountSwitchRecord {
                    previous_account_id: tracker.harness.account_id.clone(),
                    new_account_id: acct.clone(),
                    provider_id: None,
                    switched_at: event.observed_at,
                    reason: "observed harness account change".to_string(),
                });
            }
            tracker.harness.account_id = Some(acct.clone());
        }

        let max_usage = self.limits.max_events_per_session.max(1);
        match &event.kind {
            SessionObservationEventKind::SessionCompleted { .. } => {
                tracker.completed = true;
            }
            SessionObservationEventKind::AccountSwitched {
                previous_account_id,
                new_account_id,
                provider_id,
            } => {
                let prev = previous_account_id
                    .clone()
                    .or_else(|| tracker.harness.account_id.clone());
                tracker.account_switches.push(AccountSwitchRecord {
                    previous_account_id: prev,
                    new_account_id: new_account_id.clone(),
                    provider_id: provider_id.clone(),
                    switched_at: event.observed_at,
                    reason: "explicit account_switched observation".to_string(),
                });
                tracker.harness.account_id = Some(new_account_id.clone());
                if let Some(p) = provider_id {
                    tracker.last_provider_id = p.clone();
                }
            }
            SessionObservationEventKind::RunFinished { duration_ms, .. } => {
                merge_metered_u64(&mut tracker.total_wall_clock_ms, duration_ms, false);
            }
            SessionObservationEventKind::ToolCall {
                duration_ms,
                retry_attempt,
                ..
            } => {
                tracker.tool_call_count = tracker.tool_call_count.saturating_add(1);
                if *retry_attempt > 0 {
                    tracker.retry_count = tracker.retry_count.saturating_add(1);
                }
                merge_metered_u64(&mut tracker.total_wall_clock_ms, duration_ms, false);
            }
            SessionObservationEventKind::ModelCall {
                provider_id,
                model_id,
                duration_ms,
                usage,
                retry_attempt,
                rate_limited,
                ..
            } => {
                tracker.model_call_count = tracker.model_call_count.saturating_add(1);
                tracker.last_provider_id = provider_id.clone();
                tracker.last_model_id = model_id.clone();
                if *retry_attempt > 0 {
                    tracker.retry_count = tracker.retry_count.saturating_add(1);
                }
                if *rate_limited {
                    tracker.rate_limit_count = tracker.rate_limit_count.saturating_add(1);
                }
                merge_metered_u64(&mut tracker.total_wall_clock_ms, duration_ms, false);
                let eid = event.source_event_id.clone();
                tracker.usage_entries.insert(
                    eid.clone(),
                    RecordedUsageEntry {
                        source_event_id: eid.clone(),
                        provider_id: provider_id.clone(),
                        model_id: model_id.clone(),
                        usage: usage.clone(),
                        is_retry: *retry_attempt > 0,
                        duration_ms: duration_ms.clone(),
                    },
                );
                tracker.usage_order.push_back(eid);
                while tracker.usage_order.len() > max_usage {
                    if let Some(old_eid) = tracker.usage_order.pop_front() {
                        tracker.usage_entries.remove(&old_eid);
                    }
                }
            }
            SessionObservationEventKind::RetryObserved { rate_limited, .. } => {
                tracker.retry_count = tracker.retry_count.saturating_add(1);
                if *rate_limited {
                    tracker.rate_limit_count = tracker.rate_limit_count.saturating_add(1);
                }
            }
            SessionObservationEventKind::RateLimitObserved { provider_id, .. } => {
                tracker.rate_limit_count = tracker.rate_limit_count.saturating_add(1);
                tracker.last_provider_id = provider_id.clone();
            }
            SessionObservationEventKind::ContextCompaction {
                compacted_tokens, ..
            } => {
                tracker.compaction_count = tracker.compaction_count.saturating_add(1);
                merge_metered_u64_opt(&mut tracker.compaction_tokens, compacted_tokens);
            }
            SessionObservationEventKind::UsageCorrection {
                supersedes_source_event_id,
                provider_id,
                model_id,
                corrected_usage,
                ..
            } => {
                tracker.correction_count = tracker.correction_count.saturating_add(1);
                tracker.last_provider_id = provider_id.clone();
                tracker.last_model_id = model_id.clone();
                // Replace the superseded event's usage entry in place (ZERO double-counting!).
                let key = supersedes_source_event_id.clone();
                let is_retry = tracker
                    .usage_entries
                    .get(&key)
                    .is_some_and(|prev| prev.is_retry);
                let duration_ms = tracker
                    .usage_entries
                    .get(&key)
                    .map(|prev| prev.duration_ms.clone())
                    .unwrap_or_else(|| MeteredValue::unobserved("correction event"));
                let existed = tracker.usage_entries.contains_key(&key);
                tracker.usage_entries.insert(
                    key.clone(),
                    RecordedUsageEntry {
                        source_event_id: key.clone(),
                        provider_id: provider_id.clone(),
                        model_id: model_id.clone(),
                        usage: corrected_usage.clone(),
                        is_retry,
                        duration_ms,
                    },
                );
                if !existed {
                    tracker.usage_order.push_back(key);
                }
            }
            SessionObservationEventKind::SessionStarted
            | SessionObservationEventKind::SessionResumed { .. }
            | SessionObservationEventKind::SessionInterrupted { .. }
            | SessionObservationEventKind::RunStarted { .. } => {}
        }

        // 10. Append into bounded ring buffer with explicit drop & backpressure accounting.
        let mut dropped_oldest = false;
        let max_per_session = self.limits.max_events_per_session.max(1);
        let session_retained = self
            .events
            .iter()
            .filter(|e| e.session_id == event.session_id)
            .count();
        if session_retained >= max_per_session
            && let Some(idx) = self
                .events
                .iter()
                .position(|e| e.session_id == event.session_id)
        {
            self.events.remove(idx);
            self.backpressure.dropped_events = self.backpressure.dropped_events.saturating_add(1);
            dropped_oldest = true;
        }

        let max_total = self.limits.max_total_events.max(1);
        while self.events.len() >= max_total {
            self.events.pop_front();
            self.backpressure.dropped_events = self.backpressure.dropped_events.saturating_add(1);
            dropped_oldest = true;
        }

        self.events.push_back(event);
        self.backpressure.ring_capacity = max_total;
        self.backpressure.retained_events = self.events.len();
        let high_watermark = (max_total.saturating_mul(4)).div_ceil(5);
        self.backpressure.high_watermark_reached = self.events.len() >= high_watermark;
        self.backpressure.backpressure_active =
            self.backpressure.dropped_events > 0 || self.events.len() >= max_total;

        if gap_detected {
            self.record_diagnostic(
                now,
                "OBSERVATION_SEQUENCE_GAP_DETECTED",
                format!(
                    "sequence gap detected for session `{}` (missing events accounted)",
                    dedup_key.0
                ),
                Some(dedup_key.0.clone()),
                Some(dedup_key.1.clone()),
            );
        }
        if dropped_oldest {
            self.record_diagnostic(
                now,
                "OBSERVATION_RING_BACKPRESSURE_DROP",
                format!(
                    "bounded observation ring evicted oldest event (total dropped={})",
                    self.backpressure.dropped_events
                ),
                Some(dedup_key.0.clone()),
                Some(dedup_key.1.clone()),
            );
        }

        self.bump_revision_and_invalidate(now);
        self.persist_best_effort();

        IngestionDisposition::Accepted {
            session_id: dedup_key.0,
            source_event_id: dedup_key.1,
            out_of_order,
            late,
            dropped_oldest,
            gap_detected,
            gap_resolved,
            redacted_findings,
            dropped_sensitive_fields,
        }
    }

    /// Ingest a batch of normalized events sequentially without spawning tasks.
    pub fn ingest_batch(
        &mut self,
        events: Vec<SessionObservationEvent>,
        now: DateTime<Utc>,
    ) -> Vec<IngestionDisposition> {
        events
            .into_iter()
            .map(|ev| self.ingest_event(ev, now))
            .collect()
    }

    fn sanitize_event_in_place(&self, event: &mut SessionObservationEvent) -> (usize, usize) {
        let mut redacted_count = 0usize;
        let mut dropped_count = 0usize;

        let mut clean_meta = BTreeMap::new();
        for (k, v) in &event.metadata {
            if is_forbidden_sensitive_attribute(k) {
                dropped_count += 1;
                continue;
            }
            let (clean_v, n) = sanitize_observation_text(v, &self.data_policy);
            redacted_count += n;
            clean_meta.insert(k.clone(), bounded_str(&clean_v, 512));
        }
        event.metadata = clean_meta;

        // Scrub optional identifier/reason/trigger/governance linkage text fields as well.
        if let Some(ref mut acct) = event.harness.account_id {
            let (clean, n) = sanitize_observation_text(acct, &self.data_policy);
            *acct = bounded_str(&clean, 128);
            redacted_count += n;
        }
        let (clean_ver, n_ver) =
            sanitize_observation_text(&event.harness.source_version, &self.data_policy);
        event.harness.source_version = bounded_str(&clean_ver, 128);
        redacted_count += n_ver;

        match &mut event.governance_linkage {
            GovernanceLinkage::Unbound { reason } | GovernanceLinkage::Unknown { reason } => {
                let (clean, n) = sanitize_observation_text(reason, &self.data_policy);
                *reason = bounded_str(&clean, 256);
                redacted_count += n;
            }
            GovernanceLinkage::Bound { .. } => {}
        }
        match &mut event.kind {
            SessionObservationEventKind::SessionInterrupted { reason_code } => {
                let (clean, n) = sanitize_observation_text(reason_code, &self.data_policy);
                *reason_code = bounded_str(&clean, 128);
                redacted_count += n;
            }
            SessionObservationEventKind::AccountSwitched {
                previous_account_id,
                new_account_id,
                ..
            } => {
                if let Some(prev) = previous_account_id {
                    let (clean, n) = sanitize_observation_text(prev, &self.data_policy);
                    *prev = bounded_str(&clean, 128);
                    redacted_count += n;
                }
                let (clean, n) = sanitize_observation_text(new_account_id, &self.data_policy);
                *new_account_id = bounded_str(&clean, 128);
                redacted_count += n;
            }
            SessionObservationEventKind::ToolCall { tool_name, .. } => {
                let (clean, n) = sanitize_observation_text(tool_name, &self.data_policy);
                *tool_name = bounded_str(&clean, 128);
                redacted_count += n;
            }
            SessionObservationEventKind::RetryObserved { reason_code, .. } => {
                let (clean, n) = sanitize_observation_text(reason_code, &self.data_policy);
                *reason_code = bounded_str(&clean, 128);
                redacted_count += n;
            }
            SessionObservationEventKind::ContextCompaction { trigger, .. } => {
                let (clean, n) = sanitize_observation_text(trigger, &self.data_policy);
                *trigger = bounded_str(&clean, 128);
                redacted_count += n;
            }
            SessionObservationEventKind::UsageCorrection { reason, .. } => {
                let (clean, n) = sanitize_observation_text(reason, &self.data_policy);
                *reason = bounded_str(&clean, 256);
                redacted_count += n;
            }
            SessionObservationEventKind::ModelCall {
                finish_reason: Some(fr),
                ..
            } => {
                let (clean, n) = sanitize_observation_text(fr, &self.data_policy);
                *fr = bounded_str(&clean, 64);
                redacted_count += n;
            }
            _ => {}
        }
        event.grants_readiness = false;
        event.infers_custody = false;
        event.infers_human_identity = false;
        event.grants_spending_authority = false;
        (redacted_count, dropped_count)
    }

    /// Build or return cached read-only projection strictly scoped by `(tenant_id, repo_id)`.
    ///
    /// - Automatically invalidates cache if consent expired or was withdrawn.
    /// - Never leaks events or sessions belonging to unrelated repositories/tenants.
    /// - Performs ZERO network egress and ZERO idle polling.
    pub fn project(
        &mut self,
        tenant_id: Option<&str>,
        repo_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> SessionObservationProjection {
        let consent_state = self.consent_state(now);
        let cache_key = (
            tenant_id.map(|s| s.trim().to_ascii_lowercase()),
            repo_id.map(|s| s.trim().to_ascii_lowercase()),
        );

        // If consent expired or was withdrawn, invalidate any stale cached projections immediately.
        if matches!(
            consent_state,
            ObservationConsentState::Withdrawn | ObservationConsentState::Expired
        ) && !self.cached_projections.is_empty()
        {
            self.bump_revision_and_invalidate(now);
        }

        if let Some(cached) = self.cached_projections.get(&cache_key)
            && cached.projection_revision == self.projection_revision
            && cached.consent_state == consent_state
        {
            return cached.clone();
        }

        // When consent is withdrawn, return an empty purged projection immediately.
        if consent_state == ObservationConsentState::Withdrawn {
            let empty = SessionObservationProjection {
                schema_version: SESSION_OBSERVATION_PROJECTION_SCHEMA_VERSION.to_string(),
                projection_revision: self.projection_revision,
                generated_at: now,
                cache_invalidated_at: self.cache_invalidated_at,
                consent_state,
                filter_tenant_id: tenant_id.map(str::to_string),
                filter_repo_id: repo_id.map(str::to_string),
                network_egress_performed: false,
                idle_polling_enabled: false,
                sessions: Vec::new(),
                events: Vec::new(),
                backpressure: self.backpressure.clone(),
                open_gaps: Vec::new(),
                diagnostics: self.diagnostics.iter().cloned().collect(),
                grants_readiness: false,
            };
            return empty;
        }

        let matches_scope = |scope: &ObservationScope| -> bool {
            if let Some(req_tenant) = tenant_id {
                let ok = scope
                    .tenant_id
                    .as_deref()
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case(req_tenant.trim()));
                if !ok {
                    return false;
                }
            }
            if let Some(req_repo) = repo_id {
                let ok = scope
                    .repo_id
                    .as_deref()
                    .is_some_and(|r| r.trim().eq_ignore_ascii_case(req_repo.trim()));
                if !ok {
                    return false;
                }
            }
            true
        };

        let sessions: Vec<SessionRollup> = self
            .sessions
            .values()
            .filter(|s| matches_scope(&s.scope))
            .map(SessionTracker::to_rollup)
            .collect();
        let allowed_sids: BTreeSet<&str> = sessions.iter().map(|s| s.session_id.as_str()).collect();
        let events: Vec<SessionObservationEvent> = self
            .events
            .iter()
            .filter(|e| matches_scope(&e.scope) && allowed_sids.contains(e.session_id.as_str()))
            .cloned()
            .collect();
        let open_gaps: Vec<SequenceGap> = sessions
            .iter()
            .flat_map(|s| s.open_gaps.iter().cloned())
            .collect();
        let diagnostics: Vec<ObservationDiagnostic> = self
            .diagnostics
            .iter()
            .filter(|d| {
                d.session_id
                    .as_deref()
                    .is_none_or(|sid| allowed_sids.contains(sid))
            })
            .cloned()
            .collect();

        let projection = SessionObservationProjection {
            schema_version: SESSION_OBSERVATION_PROJECTION_SCHEMA_VERSION.to_string(),
            projection_revision: self.projection_revision,
            generated_at: now,
            cache_invalidated_at: self.cache_invalidated_at,
            consent_state,
            filter_tenant_id: tenant_id.map(str::to_string),
            filter_repo_id: repo_id.map(str::to_string),
            network_egress_performed: false,
            idle_polling_enabled: false,
            sessions,
            events,
            backpressure: self.backpressure.clone(),
            open_gaps,
            diagnostics,
            grants_readiness: false,
        };
        if consent_state == ObservationConsentState::Active {
            self.cached_projections
                .insert(cache_key, projection.clone());
        }
        projection
    }

    /// Build bounded (`<= 256 KiB`), non-authoritative (`grants_readiness = false`),
    /// secret-redacted Decapod `observe.ingest` envelopes for local-first ingestion
    /// into Decapod's observation graph (#2446/#2453/#60).
    pub fn to_decapod_observation_ingest_envelopes(
        &mut self,
        tenant_id: Option<&str>,
        repo_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Vec<DecapodObservationIngestEnvelope>, String> {
        let projection = self.project(tenant_id, repo_id, now);
        let mut envelopes = Vec::with_capacity(projection.sessions.len());
        for rollup in projection.sessions {
            let payload = serde_json::json!({
                "session_id": &rollup.session_id,
                "harness": &rollup.harness,
                "governance_linkage": &rollup.governance_linkage,
                "freshness": rollup.freshness,
                "event_count": rollup.event_count,
                "model_call_count": rollup.model_call_count,
                "tool_call_count": rollup.tool_call_count,
                "retry_count": rollup.retry_count,
                "rate_limit_count": rollup.rate_limit_count,
                "compaction_count": rollup.compaction_count,
                "open_gap_count": rollup.open_gaps.len(),
                "resource_receipt": &rollup.resource_receipt,
                "grants_readiness": false,
            });
            let envelope = DecapodObservationIngestEnvelope {
                schema_version: DECAPOD_OBSERVATION_INGEST_SCHEMA_VERSION.to_string(),
                extension_id: "pincher.session_observation".to_string(),
                subject_key: format!("session:{}", rollup.session_id),
                domain: "agent_session_observation".to_string(),
                entity_kind: "session".to_string(),
                commit_sha: rollup.scope.commit_sha.clone(),
                branch: rollup.scope.branch.clone(),
                observed_at: Some(rollup.last_observed_at.to_rfc3339()),
                fresh_until: None,
                expires_at: None,
                ttl_seconds: Some(86_400),
                grants_readiness: false,
                payload,
            };
            let encoded = serde_json::to_vec(&envelope).map_err(|e| e.to_string())?;
            if encoded.len() > MAX_OBSERVATION_INGEST_ENVELOPE_BYTES {
                return Err(format!(
                    "OBSERVATION_ENVELOPE_OVERSIZED: session `{}` envelope ({} bytes) exceeds 256 KiB cap",
                    rollup.session_id,
                    encoded.len()
                ));
            }
            envelopes.push(envelope);
        }
        Ok(envelopes)
    }

    /// Export authorized, metadata-only, source-redacted GenAI OTLP/JSON spans
    /// strictly to an explicitly approved opt-in destination without double-exporting
    /// already-exported `(destination, session_id, source_event_id)` tuples (#60).
    pub fn export_otlp_json(
        &mut self,
        policy: &OtelExportDestinationPolicy,
        destination: &str,
        tenant_id: Option<&str>,
        repo_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<OtlpExportReceipt, OtelAdapterError> {
        // 1. Explicit consent + opt-in OTLP export gate.
        let consent = self
            .consent
            .as_ref()
            .ok_or_else(|| OtelAdapterError::Denied {
                code: "CONSENT_NOT_GRANTED".to_string(),
                message: "explicit observation consent is required for OTLP export".to_string(),
                audit_receipt: None,
            })?;
        if let Err(denial) = consent.permits_otlp_export(now) {
            return Err(OtelAdapterError::Denied {
                code: denial.code,
                message: denial.reason,
                audit_receipt: None,
            });
        }

        // 2. Fail-closed destination validation (local-only, opt-in enabled, egress guard, allowlist).
        let (destination_sanitized, audit_receipt) = policy.validate_destination(destination)?;

        // 3. Build strictly scoped projection and convert unseen events into metadata-only GenAI spans.
        let projection = self.project(tenant_id, repo_id, now);
        let mut spans = Vec::new();
        let mut duplicate_skipped_count = 0usize;
        let mut redacted_field_count = 0usize;
        let mut dropped_sensitive_attributes = 0usize;
        let mut newly_exported = Vec::new();

        for event in &projection.events {
            let export_key = (
                destination_sanitized.clone(),
                event.session_id.clone(),
                event.source_event_id.clone(),
            );
            if self.exported_keys.contains(&export_key) {
                duplicate_skipped_count += 1;
                continue;
            }

            let (span, redactions, dropped) =
                build_metadata_only_otlp_span(event, &self.data_policy, &policy.semconv_version);
            redacted_field_count += redactions;
            dropped_sensitive_attributes += dropped;
            spans.push(span);
            newly_exported.push(export_key);
        }

        let schema_url = format!(
            "https://opentelemetry.io/schemas/{}",
            policy.semconv_version
        );
        let payload = OtlpTraceExportPayload {
            resource_spans: vec![OtlpResourceSpans {
                resource: OtlpResource {
                    attributes: vec![
                        OtlpKeyValue::str_attr("service.name", "pincher"),
                        OtlpKeyValue::str_attr("service.version", env!("CARGO_PKG_VERSION")),
                        OtlpKeyValue::str_attr(
                            "pincher.observation.schema_version",
                            OTEL_GENAI_ADAPTER_SCHEMA_VERSION,
                        ),
                        OtlpKeyValue::str_attr(
                            "pincher.observation.semconv_version",
                            &policy.semconv_version,
                        ),
                        OtlpKeyValue::bool_attr("pincher.observation.grants_readiness", false),
                        OtlpKeyValue::str_attr(
                            "pincher.observation.authority",
                            "non_authoritative_observation",
                        ),
                    ],
                },
                scope_spans: vec![OtlpScopeSpans {
                    scope: OtlpInstrumentationScope {
                        name: "pincher.session_observation".to_string(),
                        version: env!("CARGO_PKG_VERSION").to_string(),
                    },
                    spans,
                    schema_url: Some(schema_url.clone()),
                }],
                schema_url: Some(schema_url),
            }],
        };

        let encoded =
            serde_json::to_vec(&payload).map_err(|e| OtelAdapterError::MalformedSpan {
                code: "OTEL_SERIALIZE_FAILED".to_string(),
                message: e.to_string(),
            })?;
        if encoded.len() > MAX_OTLP_PAYLOAD_BYTES {
            return Err(OtelAdapterError::PayloadOversized {
                code: "OTEL_EXPORT_PAYLOAD_OVERSIZED".to_string(),
                message: format!(
                    "OTLP export payload ({} bytes) exceeds 256 KiB cap",
                    encoded.len()
                ),
            });
        }

        for key in newly_exported {
            self.exported_keys.insert(key);
        }
        self.persist_best_effort();

        let exported_span_count = payload
            .resource_spans
            .iter()
            .flat_map(|rs| rs.scope_spans.iter())
            .map(|ss| ss.spans.len())
            .sum();

        Ok(OtlpExportReceipt {
            schema_version: OTEL_GENAI_ADAPTER_SCHEMA_VERSION.to_string(),
            semconv_version: policy.semconv_version.clone(),
            destination_sanitized,
            metadata_only: true,
            exported_span_count,
            duplicate_skipped_count,
            redacted_field_count,
            dropped_sensitive_attributes,
            network_egress_performed: false,
            audit_receipt,
            payload_digest: sha256_prefixed(&encoded),
            payload,
            grants_readiness: false,
        })
    }

    /// Import an opt-in GenAI OTLP/JSON trace payload fail-closed:
    /// - Requires active consent with `allow_otlp_import = true`.
    /// - Rejects oversized payloads, malformed JSON/IDs, and authority-injection spans.
    /// - Strips raw prompts/transcripts/hidden reasoning/tool args/auth headers at source
    ///   and redacts secrets/PII before normalization and persistence.
    /// - Deduplicates cleanly on `(session_id, source_event_id)` so repeat imports
    ///   NEVER double-count events or resource meters or inject proof.
    pub fn import_otlp_json(
        &mut self,
        raw_json: &str,
        now: DateTime<Utc>,
    ) -> Result<OtlpImportReceipt, OtelAdapterError> {
        let consent = self
            .consent
            .as_ref()
            .ok_or_else(|| OtelAdapterError::Denied {
                code: "CONSENT_NOT_GRANTED".to_string(),
                message: "explicit observation consent is required for OTLP import".to_string(),
                audit_receipt: None,
            })?;
        if let Err(denial) = consent.permits_otlp_import(now) {
            return Err(OtelAdapterError::Denied {
                code: denial.code,
                message: denial.reason,
                audit_receipt: None,
            });
        }

        if raw_json.len() > MAX_OTLP_PAYLOAD_BYTES {
            return Err(OtelAdapterError::PayloadOversized {
                code: "OTEL_IMPORT_PAYLOAD_OVERSIZED".to_string(),
                message: format!(
                    "OTLP import payload ({} bytes) exceeds 256 KiB cap",
                    raw_json.len()
                ),
            });
        }

        let payload: OtlpTraceExportPayload =
            serde_json::from_str(raw_json).map_err(|e| OtelAdapterError::MalformedSpan {
                code: "OTEL_SPAN_MALFORMED".to_string(),
                message: format!("invalid OTLP JSON payload: {e}"),
            })?;

        if payload.resource_spans.is_empty() {
            return Err(OtelAdapterError::MalformedSpan {
                code: "OTEL_SPAN_MALFORMED".to_string(),
                message: "OTLP payload contains zero resourceSpans".to_string(),
            });
        }

        let mut imported_count = 0usize;
        let mut duplicate_ignored_count = 0usize;
        let mut rejected_span_count = 0usize;
        let mut stripped_sensitive_attributes = 0usize;
        let mut redacted_findings_count = 0usize;
        let mut import_diagnostics = Vec::new();

        for rs in &payload.resource_spans {
            // Check resource attributes for authority injection first (fail-closed!).
            for attr in &rs.resource.attributes {
                if is_authority_injection_attribute(&attr.key, &attr.value) {
                    let msg = format!(
                        "resource attribute `{}` attempted unauthorized readiness/proof/custody injection",
                        attr.key
                    );
                    self.record_diagnostic(
                        now,
                        "OTEL_SPAN_AUTHORITY_INJECTION",
                        msg.clone(),
                        None,
                        None,
                    );
                    return Err(OtelAdapterError::AuthorityInjection {
                        code: "OTEL_SPAN_AUTHORITY_INJECTION".to_string(),
                        message: msg,
                    });
                }
            }

            let resource_service = rs
                .resource
                .attributes
                .iter()
                .find(|a| a.key == "service.name")
                .and_then(|a| a.value.as_str())
                .unwrap_or("external_otlp");
            let resource_version = rs
                .resource
                .attributes
                .iter()
                .find(|a| a.key == "service.version")
                .and_then(|a| a.value.as_str())
                .unwrap_or("otlp/unknown");

            for ss in &rs.scope_spans {
                for span in &ss.spans {
                    // Fail-closed span structural validation.
                    if span.name.trim().is_empty()
                        || span.name.chars().any(char::is_control)
                        || !is_valid_hex_id(&span.trace_id, 32)
                        || !is_valid_hex_id(&span.span_id, 16)
                        || span
                            .parent_span_id
                            .as_deref()
                            .is_some_and(|p| !p.is_empty() && !is_valid_hex_id(p, 16))
                    {
                        let msg = format!(
                            "malformed OTLP span (name=`{}`, trace_id_len={}, span_id_len={})",
                            bounded_str(&redact_secrets(&span.name), 64),
                            span.trace_id.len(),
                            span.span_id.len()
                        );
                        self.record_diagnostic(now, "OTEL_SPAN_MALFORMED", msg.clone(), None, None);
                        return Err(OtelAdapterError::MalformedSpan {
                            code: "OTEL_SPAN_MALFORMED".to_string(),
                            message: msg,
                        });
                    }

                    // Fail-closed authority injection check on every span attribute.
                    for attr in &span.attributes {
                        if is_authority_injection_attribute(&attr.key, &attr.value) {
                            let msg = format!(
                                "span `{}` attribute `{}` attempted unauthorized readiness/proof/custody injection",
                                span.span_id, attr.key
                            );
                            self.record_diagnostic(
                                now,
                                "OTEL_SPAN_AUTHORITY_INJECTION",
                                msg.clone(),
                                None,
                                Some(span.span_id.clone()),
                            );
                            return Err(OtelAdapterError::AuthorityInjection {
                                code: "OTEL_SPAN_AUTHORITY_INJECTION".to_string(),
                                message: msg,
                            });
                        }
                    }

                    // Strip sensitive content/header attributes at source and redact remaining strings.
                    let mut clean_attrs: BTreeMap<String, OtlpAnyValue> = BTreeMap::new();
                    for attr in &span.attributes {
                        if is_forbidden_sensitive_attribute(&attr.key) {
                            stripped_sensitive_attributes += 1;
                            continue;
                        }
                        let clean_val = match &attr.value {
                            OtlpAnyValue::StringValue(s) => {
                                let (redacted, n) = sanitize_observation_text(s, &self.data_policy);
                                redacted_findings_count += n;
                                OtlpAnyValue::StringValue(bounded_str(&redacted, 512))
                            }
                            other => other.clone(),
                        };
                        clean_attrs.insert(attr.key.clone(), clean_val);
                    }

                    // Normalize timestamps and exact duration.
                    let start_dt = parse_unix_nanos(&span.start_time_unix_nano);
                    let end_dt = parse_unix_nanos(&span.end_time_unix_nano);
                    let (Some(start_ts), Some(end_ts)) = (start_dt, end_dt) else {
                        return Err(OtelAdapterError::MalformedSpan {
                            code: "OTEL_SPAN_MALFORMED".to_string(),
                            message: format!(
                                "span `{}` has invalid or non-positive unix nano timestamps",
                                span.span_id
                            ),
                        });
                    };
                    if end_ts < start_ts {
                        return Err(OtelAdapterError::MalformedSpan {
                            code: "OTEL_SPAN_MALFORMED".to_string(),
                            message: format!(
                                "span `{}` endTimeUnixNano precedes startTimeUnixNano",
                                span.span_id
                            ),
                        });
                    }
                    let duration_ms = MeteredValue::observed(
                        (end_ts - start_ts).num_milliseconds().max(0) as u64,
                    );

                    // Extract causal/session identifiers without treating them as custody/authority.
                    let session_id = clean_attrs
                        .get("pincher.observation.session_id")
                        .or_else(|| clean_attrs.get("gen_ai.conversation.id"))
                        .and_then(OtlpAnyValue::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("otlp_trace_{}", span.trace_id));
                    let source_event_id = clean_attrs
                        .get("pincher.observation.source_event_id")
                        .and_then(OtlpAnyValue::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("otlp_span_{}", span.span_id));
                    let harness_id = clean_attrs
                        .get("pincher.observation.harness")
                        .and_then(OtlpAnyValue::as_str)
                        .unwrap_or(resource_service)
                        .to_string();
                    let launch_origin = match clean_attrs
                        .get("pincher.observation.launch_origin")
                        .and_then(OtlpAnyValue::as_str)
                    {
                        Some("pincher_managed") => HarnessLaunchOrigin::PincherManaged,
                        Some("externally_launched") => HarnessLaunchOrigin::ExternallyLaunched,
                        _ => HarnessLaunchOrigin::ExternallyLaunched,
                    };
                    let account_id = clean_attrs
                        .get("pincher.observation.account_id")
                        .and_then(OtlpAnyValue::as_str)
                        .map(str::to_string);
                    let source_version = clean_attrs
                        .get("pincher.observation.source_version")
                        .and_then(OtlpAnyValue::as_str)
                        .unwrap_or(resource_version)
                        .to_string();

                    let tenant_id = clean_attrs
                        .get("pincher.observation.tenant_id")
                        .and_then(OtlpAnyValue::as_str)
                        .map(str::to_string);
                    let repo_id = clean_attrs
                        .get("pincher.observation.repo_id")
                        .and_then(OtlpAnyValue::as_str)
                        .map(str::to_string);
                    let commit_sha = clean_attrs
                        .get("pincher.observation.commit_sha")
                        .and_then(OtlpAnyValue::as_str)
                        .map(str::to_string);
                    let task_id = clean_attrs
                        .get("pincher.observation.task_id")
                        .and_then(OtlpAnyValue::as_str)
                        .map(str::to_string);
                    let run_id = clean_attrs
                        .get("pincher.observation.run_id")
                        .and_then(OtlpAnyValue::as_str)
                        .map(str::to_string);

                    let scope = ObservationScope {
                        tenant_id,
                        repo_id: repo_id.clone(),
                        commit_sha: commit_sha.clone(),
                        task_id: task_id.clone(),
                        run_id,
                        ..Default::default()
                    };
                    // External OTLP traces remain explicitly unbound unless explicit repo linkage was
                    // declared, and NEVER grant custody or readiness either way.
                    let governance_linkage = match (
                        clean_attrs
                            .get("pincher.observation.governance_linkage")
                            .and_then(OtlpAnyValue::as_str),
                        repo_id,
                    ) {
                        (Some("bound"), Some(rid)) => GovernanceLinkage::Bound {
                            repo_id: rid,
                            commit_sha,
                            task_id,
                            attempt: None,
                            worktree_path: None,
                        },
                        _ => GovernanceLinkage::Unbound {
                            reason: "imported from external OTLP trace; non-authoritative"
                                .to_string(),
                        },
                    };

                    let op_name = clean_attrs
                        .get("gen_ai.operation.name")
                        .and_then(OtlpAnyValue::as_str)
                        .unwrap_or(span.name.as_str());

                    let kind = if op_name == "execute_tool"
                        || clean_attrs.contains_key("gen_ai.tool.name")
                    {
                        let tool_name = clean_attrs
                            .get("gen_ai.tool.name")
                            .and_then(OtlpAnyValue::as_str)
                            .unwrap_or("unknown_tool")
                            .to_string();
                        let result_class = match clean_attrs
                            .get("pincher.observation.result_class")
                            .and_then(OtlpAnyValue::as_str)
                        {
                            Some("succeeded") => ToolResultClass::Succeeded,
                            Some("failed") => ToolResultClass::Failed,
                            Some("denied") => ToolResultClass::Denied,
                            Some("timed_out") => ToolResultClass::TimedOut,
                            Some("cancelled") => ToolResultClass::Cancelled,
                            Some("uncertain") => ToolResultClass::Uncertain,
                            _ => ToolResultClass::Unknown,
                        };
                        SessionObservationEventKind::ToolCall {
                            tool_name,
                            tool_call_id: clean_attrs
                                .get("gen_ai.tool.call.id")
                                .and_then(OtlpAnyValue::as_str)
                                .map(str::to_string),
                            result_class,
                            duration_ms,
                            retry_attempt: clean_attrs
                                .get("pincher.observation.retry_attempt")
                                .and_then(OtlpAnyValue::as_u64)
                                .unwrap_or(0) as u32,
                        }
                    } else {
                        let provider_id = clean_attrs
                            .get("gen_ai.provider.name")
                            .or_else(|| clean_attrs.get("gen_ai.system"))
                            .and_then(OtlpAnyValue::as_str)
                            .unwrap_or("unknown")
                            .to_string();
                        let model_id = clean_attrs
                            .get("gen_ai.request.model")
                            .and_then(OtlpAnyValue::as_str)
                            .unwrap_or("unknown")
                            .to_string();
                        let billing_basis = match clean_attrs
                            .get("pincher.observation.billing_basis")
                            .and_then(OtlpAnyValue::as_str)
                        {
                            Some("included_or_bundled") => BillingBasis::IncludedOrBundled,
                            Some("metered_api") => BillingBasis::MeteredApi,
                            Some("illustrative_list_equivalent") => {
                                BillingBasis::IllustrativeListEquivalent
                            }
                            _ => BillingBasis::Unknown,
                        };
                        let meter_from_attr = |k: &str, label: &str| -> MeteredValue<u64> {
                            match clean_attrs.get(k).and_then(OtlpAnyValue::as_u64) {
                                Some(v) => MeteredValue::observed(v),
                                None => {
                                    MeteredValue::unobserved(format!("otlp span omitted {label}"))
                                }
                            }
                        };
                        let usage = ObservedTokenUsage {
                            input_tokens: meter_from_attr(
                                "gen_ai.usage.input_tokens",
                                "input_tokens",
                            ),
                            output_tokens: meter_from_attr(
                                "gen_ai.usage.output_tokens",
                                "output_tokens",
                            ),
                            cache_read_tokens: meter_from_attr(
                                "gen_ai.usage.cache_read.input_tokens",
                                "cache_read_tokens",
                            ),
                            cache_write_tokens: meter_from_attr(
                                "gen_ai.usage.cache_creation.input_tokens",
                                "cache_write_tokens",
                            ),
                            reasoning_tokens: meter_from_attr(
                                "gen_ai.usage.reasoning_tokens",
                                "reasoning_tokens",
                            ),
                            retry_waste_tokens: MeteredValue::unobserved(
                                "otlp span omitted retry_waste_tokens",
                            ),
                            compaction_tokens: MeteredValue::unobserved(
                                "otlp span omitted compaction_tokens",
                            ),
                            billing_basis,
                            actual_billed_micro_cost: None,
                            included_allowance_usage: None,
                            illustrative_list_equivalent: None,
                        };
                        SessionObservationEventKind::ModelCall {
                            provider_id,
                            model_id,
                            duration_ms,
                            usage,
                            retry_attempt: clean_attrs
                                .get("pincher.observation.retry_attempt")
                                .and_then(OtlpAnyValue::as_u64)
                                .unwrap_or(0) as u32,
                            rate_limited: clean_attrs
                                .get("pincher.observation.rate_limited")
                                .and_then(OtlpAnyValue::as_bool)
                                .unwrap_or(false),
                            finish_reason: clean_attrs
                                .get("gen_ai.response.finish_reasons")
                                .and_then(OtlpAnyValue::as_str)
                                .map(str::to_string),
                        }
                    };

                    let mut event = SessionObservationEvent::new(
                        session_id,
                        source_event_id,
                        clean_attrs
                            .get("pincher.observation.source_sequence")
                            .and_then(OtlpAnyValue::as_u64),
                        ObservedHarnessIdentity::new(
                            harness_id,
                            source_version,
                            launch_origin,
                            account_id,
                        ),
                        scope,
                        governance_linkage,
                        start_ts,
                        kind,
                    );
                    event.trace_id = Some(span.trace_id.clone());
                    event.span_id = Some(span.span_id.clone());
                    event.parent_span_id =
                        span.parent_span_id.clone().filter(|p| !p.trim().is_empty());
                    if let Some(ref st) = span.status
                        && let Some(ref msg) = st.message
                        && !msg.trim().is_empty()
                    {
                        let (clean_msg, n) = sanitize_observation_text(msg, &self.data_policy);
                        redacted_findings_count += n;
                        event.metadata.insert(
                            "otel_status_message".to_string(),
                            bounded_str(&clean_msg, 256),
                        );
                    }
                    for (k, v) in &clean_attrs {
                        if let Some(s) = v.as_str()
                            && let Some(meta_key) = k.strip_prefix("pincher.meta.")
                            && !is_forbidden_sensitive_attribute(meta_key)
                        {
                            event.metadata.insert(meta_key.to_string(), s.to_string());
                        }
                    }

                    match self.ingest_event(event, now) {
                        IngestionDisposition::Accepted {
                            redacted_findings,
                            dropped_sensitive_fields,
                            ..
                        } => {
                            imported_count += 1;
                            redacted_findings_count += redacted_findings;
                            stripped_sensitive_attributes += dropped_sensitive_fields;
                        }
                        IngestionDisposition::DuplicateIgnored { .. } => {
                            duplicate_ignored_count += 1;
                        }
                        IngestionDisposition::Rejected { code, reason } => {
                            rejected_span_count += 1;
                            import_diagnostics.push(ObservationDiagnostic {
                                recorded_at: now,
                                code,
                                message: bounded_str(&reason, MAX_OBSERVATION_DIAGNOSTIC_CHARS),
                                session_id: None,
                                source_event_id: Some(span.span_id.clone()),
                            });
                        }
                    }
                }
            }
        }

        Ok(OtlpImportReceipt {
            schema_version: OTEL_GENAI_ADAPTER_SCHEMA_VERSION.to_string(),
            semconv_version: OTEL_GENAI_SEMCONV_VERSION.to_string(),
            imported_count,
            duplicate_ignored_count,
            rejected_span_count,
            stripped_sensitive_attributes,
            redacted_findings_count,
            diagnostics: import_diagnostics,
            grants_readiness: false,
        })
    }
}

fn build_metadata_only_otlp_span(
    event: &SessionObservationEvent,
    policy: &DataGovernancePolicy,
    semconv_version: &str,
) -> (OtlpSpan, usize, usize) {
    let mut redactions = 0usize;
    let mut dropped = 0usize;
    let trace_id = event
        .trace_id
        .clone()
        .filter(|t| is_valid_hex_id(t, 32))
        .unwrap_or_else(|| derive_trace_id(&event.session_id));
    let span_id = event
        .span_id
        .clone()
        .filter(|s| is_valid_hex_id(s, 16))
        .unwrap_or_else(|| derive_span_id(&event.session_id, &event.source_event_id));
    let parent_span_id = event
        .parent_span_id
        .clone()
        .filter(|p| is_valid_hex_id(p, 16));

    let mut attrs = vec![
        OtlpKeyValue::str_attr("pincher.observation.semconv_version", semconv_version),
        OtlpKeyValue::str_attr("pincher.observation.session_id", &event.session_id),
        OtlpKeyValue::str_attr(
            "pincher.observation.source_event_id",
            &event.source_event_id,
        ),
        OtlpKeyValue::str_attr("pincher.observation.harness", &event.harness.harness_id),
        OtlpKeyValue::str_attr(
            "pincher.observation.source_version",
            &event.harness.source_version,
        ),
        OtlpKeyValue::str_attr(
            "pincher.observation.launch_origin",
            match event.harness.launch_origin {
                HarnessLaunchOrigin::PincherManaged => "pincher_managed",
                HarnessLaunchOrigin::ExternallyLaunched => "externally_launched",
                HarnessLaunchOrigin::Unknown => "unknown",
            },
        ),
        OtlpKeyValue::str_attr(
            "pincher.observation.governance_linkage",
            event.governance_linkage.label(),
        ),
        OtlpKeyValue::bool_attr("pincher.observation.grants_readiness", false),
        OtlpKeyValue::str_attr(
            "pincher.observation.authority",
            "non_authoritative_observation",
        ),
        OtlpKeyValue::str_attr("gen_ai.operation.name", event.kind.operation_name()),
    ];

    if let Some(seq) = event.source_sequence {
        attrs.push(OtlpKeyValue::int_attr(
            "pincher.observation.source_sequence",
            seq,
        ));
    }
    if let Some(ref acct) = event.harness.account_id {
        let (clean, n) = sanitize_observation_text(acct, policy);
        redactions += n;
        attrs.push(OtlpKeyValue::str_attr(
            "pincher.observation.account_id",
            clean,
        ));
    }
    if let Some(ref tenant) = event.scope.tenant_id {
        attrs.push(OtlpKeyValue::str_attr(
            "pincher.observation.tenant_id",
            tenant,
        ));
    }
    if let Some(ref repo) = event.scope.repo_id {
        attrs.push(OtlpKeyValue::str_attr("pincher.observation.repo_id", repo));
    }
    if let Some(ref sha) = event.scope.commit_sha {
        attrs.push(OtlpKeyValue::str_attr(
            "pincher.observation.commit_sha",
            sha,
        ));
    }
    if let Some(ref tid) = event.scope.task_id {
        attrs.push(OtlpKeyValue::str_attr("pincher.observation.task_id", tid));
    }
    if let Some(ref rid) = event.scope.run_id {
        attrs.push(OtlpKeyValue::str_attr("pincher.observation.run_id", rid));
    }

    let mut duration_ms_u64 = 0u64;
    let span_name = match &event.kind {
        SessionObservationEventKind::ModelCall {
            provider_id,
            model_id,
            duration_ms,
            usage,
            retry_attempt,
            rate_limited,
            finish_reason,
        } => {
            if let Some(ms) = duration_ms.exact_observed() {
                duration_ms_u64 = ms;
            }
            attrs.push(OtlpKeyValue::str_attr("gen_ai.provider.name", provider_id));
            attrs.push(OtlpKeyValue::str_attr("gen_ai.request.model", model_id));
            attrs.push(OtlpKeyValue::str_attr(
                "pincher.observation.billing_basis",
                usage.billing_basis.as_str(),
            ));
            attrs.push(OtlpKeyValue::int_attr(
                "pincher.observation.retry_attempt",
                u64::from(*retry_attempt),
            ));
            attrs.push(OtlpKeyValue::bool_attr(
                "pincher.observation.rate_limited",
                *rate_limited,
            ));
            let any_estimated = usage.input_tokens.is_estimated()
                || usage.output_tokens.is_estimated()
                || usage.cache_read_tokens.is_estimated()
                || usage.cache_write_tokens.is_estimated()
                || usage.reasoning_tokens.is_estimated();
            let any_unobserved = matches!(usage.input_tokens, MeteredValue::Unobserved { .. })
                || matches!(usage.output_tokens, MeteredValue::Unobserved { .. });
            attrs.push(OtlpKeyValue::bool_attr(
                "pincher.observation.usage_estimated",
                any_estimated,
            ));
            attrs.push(OtlpKeyValue::bool_attr(
                "pincher.observation.usage_unobserved",
                any_unobserved,
            ));
            if let Some(v) = usage.input_tokens.exact_observed() {
                attrs.push(OtlpKeyValue::int_attr("gen_ai.usage.input_tokens", v));
            }
            if let Some(v) = usage.output_tokens.exact_observed() {
                attrs.push(OtlpKeyValue::int_attr("gen_ai.usage.output_tokens", v));
            }
            if let Some(v) = usage.cache_read_tokens.exact_observed() {
                attrs.push(OtlpKeyValue::int_attr(
                    "gen_ai.usage.cache_read.input_tokens",
                    v,
                ));
            }
            if let Some(v) = usage.cache_write_tokens.exact_observed() {
                attrs.push(OtlpKeyValue::int_attr(
                    "gen_ai.usage.cache_creation.input_tokens",
                    v,
                ));
            }
            if let Some(v) = usage.reasoning_tokens.exact_observed() {
                attrs.push(OtlpKeyValue::int_attr("gen_ai.usage.reasoning_tokens", v));
            }
            if let Some(fr) = finish_reason {
                let (clean, n) = sanitize_observation_text(fr, policy);
                redactions += n;
                attrs.push(OtlpKeyValue::str_attr(
                    "gen_ai.response.finish_reasons",
                    clean,
                ));
            }
            format!("chat {model_id}")
        }
        SessionObservationEventKind::ToolCall {
            tool_name,
            tool_call_id,
            result_class,
            duration_ms,
            retry_attempt,
        } => {
            if let Some(ms) = duration_ms.exact_observed() {
                duration_ms_u64 = ms;
            }
            attrs.push(OtlpKeyValue::str_attr("gen_ai.tool.name", tool_name));
            if let Some(tcid) = tool_call_id {
                attrs.push(OtlpKeyValue::str_attr("gen_ai.tool.call.id", tcid));
            }
            attrs.push(OtlpKeyValue::str_attr(
                "pincher.observation.result_class",
                result_class.as_str(),
            ));
            attrs.push(OtlpKeyValue::int_attr(
                "pincher.observation.retry_attempt",
                u64::from(*retry_attempt),
            ));
            format!("execute_tool {tool_name}")
        }
        other => other.operation_name().to_string(),
    };

    for (k, v) in &event.metadata {
        if is_forbidden_sensitive_attribute(k) {
            dropped += 1;
            continue;
        }
        let (clean, n) = sanitize_observation_text(v, policy);
        redactions += n;
        attrs.push(OtlpKeyValue::str_attr(format!("pincher.meta.{k}"), clean));
    }

    let start_ts = event.event_timestamp.unwrap_or(event.observed_at);
    let end_ts = start_ts + chrono::Duration::milliseconds(duration_ms_u64 as i64);

    let span = OtlpSpan {
        trace_id,
        span_id,
        parent_span_id,
        name: span_name,
        kind: 3, // SPAN_KIND_CLIENT
        start_time_unix_nano: datetime_to_unix_nanos_str(start_ts),
        end_time_unix_nano: datetime_to_unix_nanos_str(end_ts),
        attributes: attrs,
        status: Some(OtlpSpanStatus {
            code: 1, // STATUS_CODE_OK
            message: None,
        }),
    };
    (span, redactions, dropped)
}
