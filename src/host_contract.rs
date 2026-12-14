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

/// Canonical schema version for contextual selection payloads attached to intents/messages.
pub const SELECTION_CONTEXT_SCHEMA_VERSION: &str = "selection.context.v1";

/// Canonical schema version for paired revision comparison payloads (#30 / amnion#18).
pub const COMPARISON_CONTEXT_SCHEMA_VERSION: &str = "comparison.context.v1";

/// Maximum bounded source references rendered into a prompt orientation summary (#30).
pub const MAX_COMPARISON_SOURCE_REFS_SUMMARY: usize = 16;

/// Maximum bounded characters rendered into a prompt orientation summary (#30).
pub const MAX_COMPARISON_ORIENTATION_CHARS: usize = 2048;

/// Canonical schema version for capability-driven model catalog snapshots (#15).
pub const MODEL_CATALOG_SCHEMA_VERSION: &str = "pincher.model_catalog.v1";

/// Canonical schema version for structured local repository initialization receipts (#16).
pub const INIT_REPO_RECEIPT_SCHEMA_VERSION: &str = "pincher.init_repo.v1";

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
    pub const RUN_PAUSED: &str = "run.paused";
    pub const RUN_RESUMED: &str = "run.resumed";
    pub const RUN_READY: &str = "run.ready";
    pub const RUN_FAILED: &str = "run.failed";
    pub const HANDOFF_REQUESTED: &str = "handoff.requested";
    pub const HANDOFF_ACCEPTED: &str = "handoff.accepted";
    pub const HANDOFF_REJECTED: &str = "handoff.rejected";
    pub const SOURCE_UNAVAILABLE: &str = "source.unavailable";
    pub const PROVIDER_TOKEN: &str = "provider.token";
    pub const COMMAND_OUTPUT: &str = "command.output";
    pub const REPO_INITIALIZED: &str = "repo.initialized";
    pub const RUN_NO_PROGRESS: &str = "run.no_progress";
    pub const OBSERVATION_PUBLICATION_PENDING: &str = "observation.publication.pending";
    pub const OBSERVATION_PUBLICATION_VERIFIED: &str = "observation.publication.verified";
    pub const OBSERVATION_PUBLICATION_UNKNOWN: &str = "observation.publication.unknown";
    pub const OBSERVATION_PUBLICATION_FAILED: &str = "observation.publication.failed";
    pub const OBSERVATION_PUBLICATION_RECOVERED: &str = "observation.publication.recovered";
    pub const COMPARISON_BOUND: &str = "comparison.bound";
    pub const COMPARISON_CITATIONS: &str = "comparison.citations";
    pub const PROGRESS_OBSERVED: &str = "progress.observed";
    pub const CONTEXT_RENEWED: &str = "context.renewed";
    pub const ASSESSMENT_OBSERVED: &str = "assessment.observed";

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
        RUN_PAUSED,
        RUN_RESUMED,
        RUN_READY,
        RUN_FAILED,
        HANDOFF_REQUESTED,
        HANDOFF_ACCEPTED,
        HANDOFF_REJECTED,
        SOURCE_UNAVAILABLE,
        PROVIDER_TOKEN,
        COMMAND_OUTPUT,
        REPO_INITIALIZED,
        RUN_NO_PROGRESS,
        OBSERVATION_PUBLICATION_PENDING,
        OBSERVATION_PUBLICATION_VERIFIED,
        OBSERVATION_PUBLICATION_UNKNOWN,
        OBSERVATION_PUBLICATION_FAILED,
        OBSERVATION_PUBLICATION_RECOVERED,
        COMPARISON_BOUND,
        COMPARISON_CITATIONS,
        PROGRESS_OBSERVED,
        CONTEXT_RENEWED,
        ASSESSMENT_OBSERVED,
    ];
}

/// Network egress scope for model inference routing (#15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressScope {
    /// Strictly local loopback execution (e.g., local Ollama on 127.0.0.1/localhost).
    LocalOnly,
    /// Hosted remote model endpoint.
    #[default]
    Hosted,
}

impl EgressScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalOnly => "local_only",
            Self::Hosted => "hosted",
        }
    }
}

/// Provider-native reasoning/thinking control capability mode (#15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningMode {
    /// Model/provider does not expose reasoning or thinking controls.
    #[default]
    None,
    /// Model exposes a boolean thinking toggle (`off` / `on`).
    BooleanThinking,
    /// Model exposes enumerated reasoning effort levels (e.g. `low`, `medium`, `high`).
    EffortLevels,
}

/// Observed model availability in the provider catalog (#15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelAvailability {
    #[default]
    Available,
    ManualOverride,
    Unavailable,
}

/// Typed provider failure classification with explicit retryability (#15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorKind {
    AuthRequired,
    ModelUnavailable,
    CapabilityMismatch,
    RateLimited,
    QuotaExhausted,
    Timeout,
    Cancelled,
    InvalidOutput,
    StreamIncomplete,
    UncertainEffect,
}

impl ProviderErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuthRequired => "auth_required",
            Self::ModelUnavailable => "model_unavailable",
            Self::CapabilityMismatch => "capability_mismatch",
            Self::RateLimited => "rate_limited",
            Self::QuotaExhausted => "quota_exhausted",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::InvalidOutput => "invalid_output",
            Self::StreamIncomplete => "stream_incomplete",
            Self::UncertainEffect => "uncertain_effect",
        }
    }

    /// True ONLY for transient rate-limit / timeout / transient unavailable errors.
    /// NEVER true for `UncertainEffect` or non-retryable auth/capability/quota failures.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::Timeout | Self::ModelUnavailable
        )
    }
}

/// Structured, secret-redacted provider error disposition (#15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderErrorDetail {
    pub kind: ProviderErrorKind,
    pub retryable: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

/// Typed capability descriptor for a single discovered or overridden model (#15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelDescriptor {
    pub id: String,
    pub display_label: String,
    pub provider: String,
    pub egress_scope: EgressScope,
    pub reasoning_mode: ReasoningMode,
    #[serde(default)]
    pub supported_efforts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tools: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_streaming: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    pub availability: ModelAvailability,
    pub observed_at: DateTime<Utc>,
}

/// Versioned model catalog snapshot returned by `GET /v1/models` (#15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogSnapshot {
    pub schema_version: String,
    pub provider: String,
    pub egress_scope: EgressScope,
    pub manual_override_allowed: bool,
    pub observed_freshness: HostFreshness,
    pub observed_at: DateTime<Utc>,
    pub models: Vec<ModelDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProviderErrorDetail>,
}

/// Effective inference configuration bound to a governed run/turn (#15).
/// Active runs never silently switch providers, models, or egress scopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunInferenceBinding {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    pub egress_scope: EgressScope,
    pub config_revision: String,
}

/// Inspected state of a candidate local repository directory prior to init (#16, #32).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoDirectoryState {
    Managed,
    UninitializedGit,
    NonGitDirectory,
    Absent,
    Inaccessible,
    CloudAssociated,
    InvalidConfig,
}

/// Typed classification of `.decapod/config.toml` backend selection (#32).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoBackendClassification {
    /// Explicit local backend or managed local repository with no hosted selector.
    Local,
    /// Canonical hosted selector (`[repo] backend = "darkmatter"` or `mode = "darkmatter"`).
    HostedCanonical,
    /// Legacy hosted selector (`[repo] backend = "cloud"`, `mode = "cloud"`, or `[cloud_control_plane]`).
    HostedLegacy,
    /// Conflicting or unrecognized backend/mode selectors — must fail closed before mutation.
    Ambiguous,
    /// Malformed TOML syntax or non-string selector value — must fail closed before mutation.
    Malformed,
}

impl RepoBackendClassification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::HostedCanonical => "darkmatter",
            Self::HostedLegacy => "cloud",
            Self::Ambiguous => "ambiguous",
            Self::Malformed => "malformed",
        }
    }
}

/// Canonical disposition for an authorized observation publication obligation (#33).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationPublicationDisposition {
    Pending,
    InFlight,
    PublishedUnverified,
    Verified,
    Unknown,
    Failed,
    Recovered,
}

impl ObservationPublicationDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InFlight => "in_flight",
            Self::PublishedUnverified => "published_unverified",
            Self::Verified => "verified",
            Self::Unknown => "unknown",
            Self::Failed => "failed",
            Self::Recovered => "recovered",
        }
    }

    pub fn event_type(self) -> &'static str {
        match self {
            Self::Pending | Self::InFlight | Self::PublishedUnverified => {
                event_types::OBSERVATION_PUBLICATION_PENDING
            }
            Self::Verified => event_types::OBSERVATION_PUBLICATION_VERIFIED,
            Self::Unknown => event_types::OBSERVATION_PUBLICATION_UNKNOWN,
            Self::Failed => event_types::OBSERVATION_PUBLICATION_FAILED,
            Self::Recovered => event_types::OBSERVATION_PUBLICATION_RECOVERED,
        }
    }

    /// Whether an independent persisted readback confirmed this obligation satisfied.
    pub fn is_satisfied(self) -> bool {
        matches!(self, Self::Verified | Self::Recovered)
    }
}

/// Truthful coverage status carried alongside observation publication receipts (#33).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservationCoverageStatus {
    Complete,
    Partial,
    Stale,
    Unsupported,
    #[default]
    Unknown,
}

/// Typed, canonical receipt for an authorized observation publication obligation (#33).
///
/// Kept strictly separate from source acceptance, task completion, and proof readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationPublicationReceipt {
    pub obligation_id: String,
    pub repo_id: String,
    pub commit_sha: String,
    pub tree_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predecessor_sha: Option<String>,
    pub disposition: ObservationPublicationDisposition,
    #[serde(default)]
    pub coverage: ObservationCoverageStatus,
    pub readback_verified: bool,
    pub attempt_count: u32,
    pub max_attempts: u32,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    pub observed_at: String,
}

/// Bounded reconciliation decision when resuming or advancing an observation publication obligation (#33).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ObservationPublicationTransition {
    /// Already verified for this exact `(commit_sha, tree_sha)` — do NOT replay side effects.
    SkipAlreadyVerified { obligation_id: String },
    /// Candidate context is stale relative to current accepted head — reject before acting.
    RejectStaleContext {
        obligation_id: String,
        receipt_commit_sha: String,
        accepted_commit_sha: String,
    },
    /// Obligation may be resumed automatically within bounded retries.
    ResumePublish {
        obligation_id: String,
        next_attempt: u32,
    },
    /// Obligation was published previously without readback confirmation — run readback verification only.
    VerifyReadbackOnly { obligation_id: String },
    /// Bounded retry budget exhausted or terminal blocker encountered — surface honestly without fabricating completion.
    BoundedStop {
        obligation_id: String,
        reason_code: String,
    },
}

/// Reconcile a persisted observation publication obligation at a run/resume/handoff/retirement boundary (#33).
///
/// Guarantees:
/// - Never replays an already-verified `(commit_sha, tree_sha)` obligation.
/// - Never accepts stale context when `accepted_commit_sha` moved past `receipt.commit_sha`.
/// - Never treats `PublishedUnverified` or `Unknown` as `Verified`.
/// - Enforces bounded retries and explicit cancellation/retirement stop semantics.
pub fn reconcile_observation_publication_receipt(
    receipt: &ObservationPublicationReceipt,
    accepted_commit_sha: &str,
    cancelled: bool,
) -> ObservationPublicationTransition {
    if cancelled {
        return ObservationPublicationTransition::BoundedStop {
            obligation_id: receipt.obligation_id.clone(),
            reason_code: "OBSERVATION_PUBLICATION_CANCELLED".to_string(),
        };
    }
    let accepted = accepted_commit_sha.trim();
    let receipt_commit = receipt.commit_sha.trim();
    if accepted.is_empty() || receipt_commit.is_empty() {
        return ObservationPublicationTransition::BoundedStop {
            obligation_id: receipt.obligation_id.clone(),
            reason_code: "OBSERVATION_COMMIT_MISSING".to_string(),
        };
    }
    // Check staleness BEFORE SkipAlreadyVerified so a verified receipt for an older
    // commit NEVER suppresses publication or readback for a newer accepted commit.
    if !receipt_commit.eq_ignore_ascii_case(accepted) {
        return ObservationPublicationTransition::RejectStaleContext {
            obligation_id: receipt.obligation_id.clone(),
            receipt_commit_sha: receipt.commit_sha.clone(),
            accepted_commit_sha: accepted.to_string(),
        };
    }
    if receipt.disposition.is_satisfied()
        && receipt.readback_verified
        && receipt.coverage == ObservationCoverageStatus::Complete
    {
        return ObservationPublicationTransition::SkipAlreadyVerified {
            obligation_id: receipt.obligation_id.clone(),
        };
    }
    // Enforce bounded retry budget BEFORE readback/publish branches so
    // PublishedUnverified cannot spin indefinitely.
    let max_attempts = receipt.max_attempts.max(1);
    if receipt.attempt_count >= max_attempts {
        return ObservationPublicationTransition::BoundedStop {
            obligation_id: receipt.obligation_id.clone(),
            reason_code: receipt
                .reason_code
                .clone()
                .unwrap_or_else(|| "OBSERVATION_RETRY_BUDGET_EXHAUSTED".to_string()),
        };
    }
    if matches!(
        receipt.disposition,
        ObservationPublicationDisposition::PublishedUnverified
            | ObservationPublicationDisposition::InFlight
            | ObservationPublicationDisposition::Unknown
    ) || (receipt.disposition.is_satisfied() && !receipt.readback_verified)
    {
        return ObservationPublicationTransition::VerifyReadbackOnly {
            obligation_id: receipt.obligation_id.clone(),
        };
    }
    ObservationPublicationTransition::ResumePublish {
        obligation_id: receipt.obligation_id.clone(),
        next_attempt: receipt.attempt_count.saturating_add(1),
    }
}

/// Guidance clarifying bundled Decapod inside Pincher vs global `PATH`
/// requirements when handing off to external third-party coding agents (#16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAgentHandoff {
    pub bundled_decapod_available: bool,
    pub global_decapod_on_path: bool,
    pub guidance: String,
}

/// Structured canonical receipt returned by `POST /v1/init-repo` and
/// natural-language local repository initialization (#16).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitRepoReceipt {
    pub schema_version: String,
    pub requested_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_path: Option<String>,
    pub prior_state: RepoDirectoryState,
    pub status: String,
    pub initialized: bool,
    pub local_only: bool,
    pub config_verified: bool,
    #[serde(default)]
    pub entrypoints_verified: Vec<String>,
    #[serde(default)]
    pub specs_verified: Vec<String>,
    pub message: String,
    pub external_agent_handoff: ExternalAgentHandoff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostSourceType {
    Pincher,
    Decapod,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostFreshness {
    Fresh,
    Stale,
    Unavailable,
    #[default]
    Unknown,
}

/// Strictly distinct canonical outcome state for session-native autonomous
/// engineering and recovery (#28).
///
/// Invariants:
/// - `ExternalBlocked` (genuine external permission/credential/cloud/controller
///   denial) is NEVER reinterpreted as `AutonomousRemediation`, `Pending`, or a
///   fabricated approval.
/// - `Denied` (kernel invariant, contract weakening, custody rejection, or
///   confinement violation) is NEVER bypassed by selecting a weaker verifier.
/// - `Uncertain` (competing session, stale/replayed result, base movement, or
///   post-send ambiguity) NEVER claims `Completed` without canonical readback.
/// - `Completed` requires canonical Decapod verification bound to exact current
///   candidate SHA, tree SHA, accepted base SHA, and active custody.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomousOutcomeState {
    /// In-flight, queued, paused, or awaiting optional explicit user action.
    #[default]
    Pending,
    /// Recoverable in-scope maintenance or verification failure the runtime/agent
    /// can repair autonomously under existing session authority.
    AutonomousRemediation,
    /// Refused by kernel invariant, contract-weakening guard, custody boundary,
    /// or path/command confinement; never self-waived or downgraded.
    Denied,
    /// Blocked by a genuine external authority, permission, credential, cloud,
    /// or controller boundary outside session authority; never fabricated into
    /// approval or retried as an ordinary failure.
    ExternalBlocked,
    /// Ambiguous, competing-session, stale/replayed, or drifted state requiring
    /// fresh canonical readback before advancing or claiming completion.
    Uncertain,
    /// Independently verified complete via canonical Decapod proof readback for
    /// the exact candidate commit, tree, accepted base, and active custody.
    Completed,
}

impl AutonomousOutcomeState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::AutonomousRemediation => "autonomous_remediation",
            Self::Denied => "denied",
            Self::ExternalBlocked => "external_blocked",
            Self::Uncertain => "uncertain",
            Self::Completed => "completed",
        }
    }
}

/// Authoritative governance qualification status derived strictly from Decapod
/// receipts and live repository state (never host-fabricated IDs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityStatus {
    /// Canonical Decapod receipt verified against exact current HEAD commit,
    /// tree, accepted base, and active custody with zero failed required gates.
    VerifiedCurrent,
    /// Blocked by Decapod policy, prompt safety gate, missing/revoked custody,
    /// or an unsupported execution/validation profile.
    Blocked,
    /// Partial or prerequisite-only validation, or validation not yet run.
    Incomplete,
    /// Decapod validation or required checks failed.
    Failed,
    /// A valid canonical Decapod receipt exists for an earlier commit or clean
    /// state, but HEAD moved or the working tree changed since then.
    Historical,
    /// No canonical Decapod receipt, forged/tampered receipt, or unreconciled cache.
    #[default]
    Unverified,
}

impl AuthorityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VerifiedCurrent => "verified_current",
            Self::Blocked => "blocked",
            Self::Incomplete => "incomplete",
            Self::Failed => "failed",
            Self::Historical => "historical",
            Self::Unverified => "unverified",
        }
    }
}

/// Exact-candidate applicability of canonical Decapod proof receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofApplicability {
    /// Receipt matches exact current HEAD commit SHA, tree SHA, accepted base, and custody.
    Current,
    /// Receipt is cryptographically valid for an earlier ancestor commit, not current HEAD.
    Historical,
    /// HEAD moved, working tree is dirty, accepted base shifted, or custody expired.
    Stale,
    /// No canonical Decapod proof receipt is present.
    #[default]
    Missing,
    /// Validation/admission denied or receipt failed cryptographic integrity verification.
    Denied,
    /// Repository `.decapod/` or worktree is unavailable.
    Unavailable,
}

impl ProofApplicability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Historical => "historical",
            Self::Stale => "stale",
            Self::Missing => "missing",
            Self::Denied => "denied",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Execution mode separating read-only inquiry turns from governed mutations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestMode {
    /// Strictly read-only inquiry: ALL mutating tools are refused at admission
    /// (`READ_ONLY_INQUIRY_MUTATION_DENIED`).
    ReadOnly,
    /// Governed change mode: mutations require Decapod custody, isolated
    /// worktree confinement, and authoritative admission.
    #[default]
    GovernedChange,
}

impl RequestMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::GovernedChange => "governed_change",
        }
    }
}

fn default_selection_context_schema_version() -> String {
    SELECTION_CONTEXT_SCHEMA_VERSION.to_string()
}

fn default_comparison_context_schema_version() -> String {
    COMPARISON_CONTEXT_SCHEMA_VERSION.to_string()
}

fn default_true_bool() -> bool {
    true
}

/// Backwards-compatible deserializer for `provenance`: accepts both legacy plain
/// string values and Amnion's structured `SelectionProvenance` JSON object
/// `{ source, transport, observed_at, authoritative }` (#30).
fn deserialize_flexible_provenance<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    let Some(v) = val else {
        return Ok(None);
    };
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => {
            let t = s.trim().to_string();
            Ok(if t.is_empty() { None } else { Some(t) })
        }
        serde_json::Value::Object(map) => {
            let source = map
                .get("source")
                .and_then(|x| x.as_str())
                .unwrap_or("unknown");
            let transport = map.get("transport").and_then(|x| x.as_str());
            let observed_at = map.get("observed_at").and_then(|x| x.as_str());
            let authoritative = map
                .get("authoritative")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let mut parts = vec![format!("source={source}")];
            if let Some(tr) = transport {
                parts.push(format!("transport={tr}"));
            }
            if let Some(ts) = observed_at {
                parts.push(format!("observed_at={ts}"));
            }
            parts.push(format!("authoritative={authoritative}"));
            Ok(Some(parts.join(" ")))
        }
        other => Err(serde::de::Error::custom(format!(
            "expected string or provenance object, got {other}"
        ))),
    }
}

/// Backwards-compatible deserializer for `scope`: accepts both legacy plain
/// string values and Amnion's structured `SelectionScope` JSON object
/// `{ paths, notes, grants_authority, include_raw_source }` (#30).
/// Fails closed if `grants_authority == true` or `include_raw_source == true`.
fn deserialize_flexible_scope<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    let Some(v) = val else {
        return Ok(None);
    };
    match v {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::String(s) => {
            let t = s.trim().to_string();
            Ok(if t.is_empty() { None } else { Some(t) })
        }
        serde_json::Value::Object(map) => {
            if map
                .get("grants_authority")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
            {
                return Err(serde::de::Error::custom(
                    "SELECTION_AUTHORITY_ESCALATION_DENIED: selection scope cannot set grants_authority=true",
                ));
            }
            if map
                .get("include_raw_source")
                .and_then(|x| x.as_bool())
                .unwrap_or(false)
            {
                return Err(serde::de::Error::custom(
                    "SELECTION_RAW_SOURCE_DENIED: selection scope cannot set include_raw_source=true",
                ));
            }
            let mut parts = Vec::new();
            if let Some(paths) = map.get("paths").and_then(|x| x.as_array()) {
                let path_strs: Vec<&str> = paths.iter().filter_map(|p| p.as_str()).collect();
                if !path_strs.is_empty() {
                    parts.push(format!("paths={}", path_strs.join(",")));
                }
            }
            if let Some(notes) = map.get("notes").and_then(|x| x.as_str())
                && !notes.trim().is_empty()
            {
                parts.push(format!("notes={}", notes.trim()));
            }
            Ok(if parts.is_empty() {
                None
            } else {
                Some(parts.join(" "))
            })
        }
        other => Err(serde::de::Error::custom(format!(
            "expected string or scope object, got {other}"
        ))),
    }
}

/// Backwards-compatible deserializer for `freshness`: accepts both Pincher's
/// flat `HostFreshness` strings (`"fresh"`, `"stale"`, `"unavailable"`) and
/// Amnion's tagged `SourceFreshness` JSON (`"fresh"`, `"unknown"`,
/// `{"stale":{"age_seconds":N}}`, `{"unavailable":{"reason":"..."}}`) (#30).
fn deserialize_flexible_freshness<'de, D>(
    deserializer: D,
) -> std::result::Result<HostFreshness, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    let Some(v) = val else {
        // Explicit JSON null freshness must NEVER coerce to Fresh.
        return Ok(HostFreshness::Unavailable);
    };
    match v {
        serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "fresh" => Ok(HostFreshness::Fresh),
            "stale" => Ok(HostFreshness::Stale),
            "unavailable" | "unknown" => Ok(HostFreshness::Unavailable),
            other => Err(serde::de::Error::custom(format!(
                "unsupported freshness value `{other}`"
            ))),
        },
        serde_json::Value::Object(map) => {
            if map.contains_key("stale") {
                Ok(HostFreshness::Stale)
            } else if map.contains_key("unavailable") {
                Ok(HostFreshness::Unavailable)
            } else if map.contains_key("fresh") {
                Ok(HostFreshness::Fresh)
            } else {
                Ok(HostFreshness::Unavailable)
            }
        }
        _ => Ok(HostFreshness::Unavailable),
    }
}

/// Versioned contextual selection attached by Amnion / UI clients when asking
/// questions or initiating work about a selected entity.
///
/// Selection context is injected strictly as bounded read-only orientation
/// context — NEVER as governance authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectionContext {
    #[serde(default = "default_selection_context_schema_version")]
    pub schema_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_branch: Option<String>,
    pub entity_kind: String,
    pub entity_id: String,
    pub label: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_flexible_provenance"
    )]
    pub provenance: Option<String>,
    #[serde(default, deserialize_with = "deserialize_flexible_freshness")]
    pub freshness: HostFreshness,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_flexible_scope"
    )]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<String>,
}

impl SelectionContext {
    /// Render a bounded, secret-redacted orientation summary suitable for
    /// non-authoritative system/user prompt context.
    pub fn to_bounded_orientation_text(&self) -> String {
        let mut lines = vec![
            format!(
                "Selected Entity (orientation only — NOT authorization): [{}] {} ({})",
                redact_secrets(&self.entity_kind),
                redact_secrets(&self.label),
                redact_secrets(&self.entity_id)
            ),
            format!(
                "Schema: {} | Freshness: {:?}",
                redact_secrets(&self.schema_version),
                self.freshness
            ),
        ];
        if let Some(ref repo_id) = self.repo_id {
            lines.push(format!("Repo ID: {}", redact_secrets(repo_id)));
        }
        if let Some(ref rev) = self.accepted_rev {
            lines.push(format!("Accepted Rev: {}", redact_secrets(rev)));
        }
        if let Some(ref branch) = self.workspace_branch {
            lines.push(format!("Workspace Branch: {}", redact_secrets(branch)));
        }
        if let Some(ref prov) = self.provenance {
            lines.push(format!("Provenance: {}", redact_secrets(prov)));
        }
        if let Some(ref scope) = self.scope {
            lines.push(format!("Scope: {}", redact_secrets(scope)));
        }
        if !self.source_refs.is_empty() {
            let bounded_refs: Vec<String> = self
                .source_refs
                .iter()
                .take(16)
                .map(|r| redact_secrets(r))
                .collect();
            lines.push(format!("Source Refs: {}", bounded_refs.join(", ")));
        }
        lines.join("\n").chars().take(2048).collect()
    }
}

/// Explicit ordered role for a subject in a paired read-only comparison (#30 / amnion#18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonRole {
    Before,
    After,
}

impl ComparisonRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Before => "before",
            Self::After => "after",
        }
    }
}

/// Coverage reported for a single side of a paired comparison (#30 / amnion#18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonCoverage {
    Complete,
    Partial,
    Truncated,
    Missing,
    #[default]
    Unsupported,
}

impl ComparisonCoverage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Truncated => "truncated",
            Self::Missing => "missing",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Verdict completeness for a paired comparison turn (#30 / amnion#18).
/// Partial, truncated, missing, unavailable, or unsupported input can NEVER
/// produce `Complete`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonVerdictCompleteness {
    Complete,
    Partial,
    #[default]
    Inconclusive,
    Unsupported,
}

impl ComparisonVerdictCompleteness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Inconclusive => "inconclusive",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Typed subject reference for one side (`Before` or `After`) of a bounded
/// paired comparison (`comparison.context.v1`, #30 / amnion#18).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonSubjectRef {
    pub role: ComparisonRole,
    pub repo_id: String,
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
    pub entity_kind: String,
    pub entity_id: String,
    pub label: String,
    #[serde(default)]
    pub coverage: ComparisonCoverage,
    #[serde(default, deserialize_with = "deserialize_flexible_freshness")]
    pub freshness: HostFreshness,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_flexible_provenance"
    )]
    pub provenance: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_flexible_scope"
    )]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_refs: Vec<String>,
    #[serde(default)]
    pub total_source_refs: usize,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default = "default_true_bool")]
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

impl ComparisonSubjectRef {
    pub fn is_truncated(&self) -> bool {
        self.truncated
            || self.total_source_refs > self.source_refs.len()
            || self.source_refs.len() > MAX_COMPARISON_SOURCE_REFS_SUMMARY
            || self.coverage == ComparisonCoverage::Truncated
    }
}

/// Ordered, immutable pair of typed subject references carried through
/// dispatch, interrupt, resume, and replay (`comparison.context.v1`, #30 / amnion#18).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonContext {
    #[serde(default = "default_comparison_context_schema_version")]
    pub schema_version: String,
    pub comparison_id: String,
    pub before: ComparisonSubjectRef,
    pub after: ComparisonSubjectRef,
    #[serde(default)]
    pub pair_fingerprint: String,
}

impl ComparisonContext {
    /// Deterministic order-sensitive SHA-256 fingerprint matching Amnion #18.
    /// Swapping `before` and `after` yields a distinct fingerprint vs retrying
    /// the same ordered pair.
    pub fn compute_pair_fingerprint(
        before: &ComparisonSubjectRef,
        after: &ComparisonSubjectRef,
    ) -> String {
        let canonical = format!(
            "v1|before|{}|{}|{}|{}|after|{}|{}|{}|{}",
            before.repo_id.trim(),
            before.revision.trim(),
            before.observation_id.as_deref().unwrap_or("").trim(),
            before.entity_id.trim(),
            after.repo_id.trim(),
            after.revision.trim(),
            after.observation_id.as_deref().unwrap_or("").trim(),
            after.entity_id.trim(),
        );
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    pub fn new(
        comparison_id: impl Into<String>,
        mut before: ComparisonSubjectRef,
        mut after: ComparisonSubjectRef,
    ) -> Self {
        before.role = ComparisonRole::Before;
        after.role = ComparisonRole::After;
        let pair_fingerprint = Self::compute_pair_fingerprint(&before, &after);
        Self {
            schema_version: COMPARISON_CONTEXT_SCHEMA_VERSION.to_string(),
            comparison_id: comparison_id.into(),
            before,
            after,
            pair_fingerprint,
        }
    }

    pub fn normalize_and_validate(mut self) -> std::result::Result<Self, (String, String)> {
        if self.schema_version != COMPARISON_CONTEXT_SCHEMA_VERSION {
            return Err((
                "UNSUPPORTED_COMPARISON_SCHEMA".to_string(),
                format!(
                    "UNSUPPORTED_COMPARISON_SCHEMA: unsupported comparison schema `{}`",
                    self.schema_version
                ),
            ));
        }
        if self.comparison_id.trim().is_empty() {
            return Err((
                "INVALID_COMPARISON_CONTEXT".to_string(),
                "INVALID_COMPARISON_CONTEXT: comparison_id must not be empty".to_string(),
            ));
        }
        if self.before.role != ComparisonRole::Before || self.after.role != ComparisonRole::After {
            return Err((
                "INVALID_COMPARISON_CONTEXT".to_string(),
                "INVALID_COMPARISON_CONTEXT: before must have role `before` and after must have role `after`"
                    .to_string(),
            ));
        }
        for (side_name, side) in [("before", &mut self.before), ("after", &mut self.after)] {
            if side.repo_id.trim().is_empty()
                || side.entity_id.trim().is_empty()
                || side.entity_kind.trim().is_empty()
            {
                return Err((
                    "INVALID_COMPARISON_CONTEXT".to_string(),
                    format!(
                        "INVALID_COMPARISON_CONTEXT: {side_name} side requires non-empty repo_id, entity_kind, and entity_id"
                    ),
                ));
            }
            if side.source_refs.iter().any(|r| r.trim().is_empty()) {
                return Err((
                    "INVALID_COMPARISON_CONTEXT".to_string(),
                    format!(
                        "INVALID_COMPARISON_CONTEXT: {side_name} side source_refs must not contain empty or whitespace-only references"
                    ),
                ));
            }
            if side.revision.trim().is_empty()
                && side
                    .observation_id
                    .as_deref()
                    .is_none_or(|o| o.trim().is_empty())
            {
                return Err((
                    "INVALID_COMPARISON_CONTEXT".to_string(),
                    format!(
                        "INVALID_COMPARISON_CONTEXT: {side_name} side requires revision or observation_id"
                    ),
                ));
            }
            if side.total_source_refs < side.source_refs.len() {
                side.total_source_refs = side.source_refs.len();
            }
            if side.is_truncated() {
                side.truncated = true;
                if side.coverage == ComparisonCoverage::Complete {
                    side.coverage = ComparisonCoverage::Truncated;
                }
            }
        }
        let expected_fp = Self::compute_pair_fingerprint(&self.before, &self.after);
        if self.pair_fingerprint.trim().is_empty() {
            self.pair_fingerprint = expected_fp;
        } else if self.pair_fingerprint != expected_fp {
            return Err((
                "INVALID_COMPARISON_CONTEXT".to_string(),
                format!(
                    "INVALID_COMPARISON_CONTEXT: pair_fingerprint `{}` does not match ordered pair `{expected_fp}`",
                    self.pair_fingerprint
                ),
            ));
        }
        Ok(self)
    }

    /// Strict upper bound on verdict completeness permitted by bound inputs (#30).
    pub fn max_verdict_completeness(&self) -> ComparisonVerdictCompleteness {
        if !self.before.available
            || !self.after.available
            || self.before.freshness == HostFreshness::Unavailable
            || self.after.freshness == HostFreshness::Unavailable
        {
            return ComparisonVerdictCompleteness::Inconclusive;
        }
        if self.before.coverage == ComparisonCoverage::Unsupported
            && self.after.coverage == ComparisonCoverage::Unsupported
        {
            return ComparisonVerdictCompleteness::Unsupported;
        }
        if self.before.coverage == ComparisonCoverage::Missing
            || self.after.coverage == ComparisonCoverage::Missing
        {
            return ComparisonVerdictCompleteness::Inconclusive;
        }
        if self.before.is_truncated()
            || self.after.is_truncated()
            || self.before.coverage != ComparisonCoverage::Complete
            || self.after.coverage != ComparisonCoverage::Complete
            || self.before.freshness == HostFreshness::Stale
            || self.after.freshness == HostFreshness::Stale
        {
            return ComparisonVerdictCompleteness::Partial;
        }
        ComparisonVerdictCompleteness::Complete
    }

    /// Render bounded orientation text and report whether prompt summary
    /// truncation occurred so a shortened summary NEVER masquerades as complete evidence (#30).
    pub fn to_bounded_orientation_text(&self) -> (String, bool) {
        let mut truncated = self.before.is_truncated() || self.after.is_truncated();
        let mut lines = vec![format!(
            "Paired Comparison (read-only orientation — NOT authorization): id={} pair_fp={}",
            redact_secrets(&self.comparison_id),
            self.pair_fingerprint
        )];
        for side in [&self.before, &self.after] {
            let role_tag = match side.role {
                ComparisonRole::Before => "BEFORE",
                ComparisonRole::After => "AFTER",
            };
            lines.push(format!(
                "[{role_tag}] repo={} rev={} obs={} entity={}:{} label={} cov={} fresh={:?} avail={}",
                redact_secrets(&side.repo_id),
                redact_secrets(&side.revision),
                redact_secrets(side.observation_id.as_deref().unwrap_or("-")),
                redact_secrets(&side.entity_kind),
                redact_secrets(&side.entity_id),
                redact_secrets(&side.label),
                side.coverage.as_str(),
                side.freshness,
                side.available,
            ));
            if let Some(ref reason) = side.unavailable_reason {
                lines.push(format!("  unavailable_reason: {}", redact_secrets(reason)));
            }
            if let Some(ref prov) = side.provenance {
                lines.push(format!("  provenance: {}", redact_secrets(prov)));
            }
            if let Some(ref scope) = side.scope {
                lines.push(format!("  scope: {}", redact_secrets(scope)));
            }
            if !side.source_refs.is_empty() {
                let total = side.total_source_refs.max(side.source_refs.len());
                let shown: Vec<String> = side
                    .source_refs
                    .iter()
                    .take(MAX_COMPARISON_SOURCE_REFS_SUMMARY)
                    .map(|r| redact_secrets(r))
                    .collect();
                if total > shown.len() {
                    truncated = true;
                    lines.push(format!(
                        "  source_refs ({}/{} TRUNCATED): {}",
                        shown.len(),
                        total,
                        shown.join(", ")
                    ));
                } else {
                    lines.push(format!("  source_refs ({total}): {}", shown.join(", ")));
                }
            }
        }
        let full = lines.join("\n");
        if full.chars().count() > MAX_COMPARISON_ORIENTATION_CHARS {
            let clipped: String = full
                .chars()
                .take(MAX_COMPARISON_ORIENTATION_CHARS)
                .collect();
            (clipped, true)
        } else {
            (full, truncated)
        }
    }

    /// Build side-bound citations preserving originating `side`, `repo_id`,
    /// `revision`, `observation_id`, `entity_id`, and explicit limitations even
    /// when both sides share identical labels or filenames (#30).
    pub fn build_side_bound_citations(&self) -> Vec<ComparisonCitation> {
        let mut out = Vec::new();
        let fp_prefix: String = self.pair_fingerprint.chars().take(12).collect();
        for side in [&self.before, &self.after] {
            let role_prefix = side.role.as_str();
            let side_resolvable =
                side.available && !matches!(side.freshness, HostFreshness::Unavailable);
            let side_limitation = |include_trunc: bool| -> Option<String> {
                if !side.available {
                    side.unavailable_reason
                        .clone()
                        .or_else(|| Some("side unavailable".to_string()))
                } else if matches!(side.freshness, HostFreshness::Unavailable) {
                    side.unavailable_reason
                        .clone()
                        .or_else(|| Some("side freshness unavailable".to_string()))
                } else if matches!(side.freshness, HostFreshness::Stale) {
                    Some("side evidence is stale relative to current revision".to_string())
                } else if side.coverage == ComparisonCoverage::Unsupported {
                    Some("source-led evidence unsupported; read-only fallback used".to_string())
                } else if side.coverage == ComparisonCoverage::Missing {
                    Some("side evidence coverage is missing".to_string())
                } else if include_trunc && side.is_truncated() {
                    Some(format!(
                        "reference list truncated ({}/{})",
                        side.source_refs
                            .len()
                            .min(MAX_COMPARISON_SOURCE_REFS_SUMMARY),
                        side.total_source_refs.max(side.source_refs.len())
                    ))
                } else if side.coverage == ComparisonCoverage::Partial {
                    Some("side evidence coverage is partial".to_string())
                } else {
                    None
                }
            };
            if side.source_refs.is_empty() {
                out.push(ComparisonCitation {
                    citation_id: format!(
                        "cit_{}_{}_{}_0",
                        self.comparison_id, fp_prefix, role_prefix
                    ),
                    side: side.role,
                    repo_id: side.repo_id.clone(),
                    revision: side.revision.clone(),
                    observation_id: side.observation_id.clone(),
                    entity_id: side.entity_id.clone(),
                    label: side.label.clone(),
                    path_or_ref: format!("{}:{}", side.entity_kind, side.entity_id),
                    resolvable: side_resolvable,
                    superseded: matches!(side.freshness, HostFreshness::Stale),
                    limitation: side_limitation(false),
                    source_type: HostSourceType::Pincher,
                });
            } else {
                for (idx, path_ref) in side.source_refs.iter().enumerate() {
                    out.push(ComparisonCitation {
                        citation_id: format!(
                            "cit_{}_{}_{}_{idx}",
                            self.comparison_id, fp_prefix, role_prefix
                        ),
                        side: side.role,
                        repo_id: side.repo_id.clone(),
                        revision: side.revision.clone(),
                        observation_id: side.observation_id.clone(),
                        entity_id: side.entity_id.clone(),
                        label: side.label.clone(),
                        path_or_ref: redact_secrets(path_ref),
                        resolvable: side_resolvable,
                        superseded: matches!(side.freshness, HostFreshness::Stale),
                        limitation: side_limitation(true),
                        source_type: HostSourceType::Pincher,
                    });
                }
            }
        }
        out
    }
}

/// Side-bound citation associating evidence back to its exact originating side (#30).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonCitation {
    pub citation_id: String,
    pub side: ComparisonRole,
    pub repo_id: String,
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
    pub entity_id: String,
    pub label: String,
    pub path_or_ref: String,
    #[serde(default = "default_true_bool")]
    pub resolvable: bool,
    #[serde(default)]
    pub superseded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limitation: Option<String>,
    pub source_type: HostSourceType,
}

/// Durable comparison turn bound to its original ordered pair and citations (#30).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonTurnRecord {
    pub comparison_id: String,
    pub question: String,
    pub context: ComparisonContext,
    pub verdict_completeness: ComparisonVerdictCompleteness,
    #[serde(default)]
    pub coverage_notes: Vec<String>,
    #[serde(default)]
    pub citations: Vec<ComparisonCitation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default)]
    pub in_flight: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

impl ComparisonTurnRecord {
    pub fn clamp_verdict_completeness(
        context: &ComparisonContext,
        claimed: ComparisonVerdictCompleteness,
        summary_truncated: bool,
    ) -> ComparisonVerdictCompleteness {
        let mut max_allowed = context.max_verdict_completeness();
        if summary_truncated && max_allowed == ComparisonVerdictCompleteness::Complete {
            max_allowed = ComparisonVerdictCompleteness::Partial;
        }
        match (max_allowed, claimed) {
            (ComparisonVerdictCompleteness::Complete, other) => other,
            (ComparisonVerdictCompleteness::Partial, ComparisonVerdictCompleteness::Complete) => {
                ComparisonVerdictCompleteness::Partial
            }
            (ComparisonVerdictCompleteness::Partial, other) => other,
            (
                ComparisonVerdictCompleteness::Inconclusive,
                ComparisonVerdictCompleteness::Complete | ComparisonVerdictCompleteness::Partial,
            ) => ComparisonVerdictCompleteness::Inconclusive,
            (ComparisonVerdictCompleteness::Inconclusive, other) => other,
            (ComparisonVerdictCompleteness::Unsupported, _) => {
                ComparisonVerdictCompleteness::Unsupported
            }
        }
    }
}

/// Observational progress classification emitted on `progress.observed` (#33 / amnion#19).
/// Explicitly observational — never new authoritative phases or mandatory linear steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressObservationKind {
    RiskFirstExperiment,
    Implementation,
    ObservedCheck,
    CorrectiveIteration,
    ContextRenewal,
    ProofPending,
    TerminalBlocker,
    VerifiedResult,
}

/// Qualified progress delta distinguishing real progress from unchanged retries (#33).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressDeltaKind {
    NewVerifiedFact,
    CriterionClosed,
    AuthorizedDecisionRevised,
    ConcreteNewBlocker,
    NoProgressUnchangedRetry,
}

fn deserialize_non_readiness_flag<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = bool::deserialize(deserializer)?;
    if val {
        return Err(serde::de::Error::custom(
            "READINESS_ESCALATION_DENIED: observational records and independent assessments never grant readiness",
        ));
    }
    Ok(false)
}

/// Typed progress observation envelope emitted via `progress.observed` (#33).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressObservation {
    pub kind: ProgressObservationKind,
    pub delta: ProgressDeltaKind,
    pub attempt: u32,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_sha: Option<String>,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default)]
    pub limitations: Vec<String>,
    /// Observational records NEVER grant readiness.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

/// Bounded context renewal snapshot emitted via `context.renewed` on resume (#33).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextRenewalSnapshot {
    pub renewal_id: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_head_sha: Option<String>,
    #[serde(default)]
    pub path_scope: Vec<String>,
    #[serde(default)]
    pub outstanding_criteria: Vec<String>,
    #[serde(default)]
    pub verified_evidence_refs: Vec<String>,
    pub skipped_completed_effects: usize,
    pub stale_context_rejected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_reason: Option<String>,
}

/// Typed independently observed assessment or check finding (`assessment.observed`, #33).
/// Exposes results and limitations without letting the provider or host grant readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndependentAssessment {
    pub assessment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criterion: Option<String>,
    pub kind: String,
    pub result: String,
    pub applicability: String,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default)]
    pub limitations: Vec<String>,
    /// Optional canonical supersession target when replacing an earlier assessment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_assessment_id: Option<String>,
    /// Assessments NEVER self-grant readiness; Decapod alone supplies proof truth.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

/// Qualify whether a turn/attempt produced real material progress vs an unchanged retry (#33).
pub fn qualify_progress_delta(
    _previous_fingerprint: Option<&str>,
    _current_fingerprint: &str,
    has_new_verified_fact: bool,
    closed_criterion: bool,
    revised_decision: bool,
    new_blocker: bool,
) -> ProgressDeltaKind {
    if closed_criterion {
        ProgressDeltaKind::CriterionClosed
    } else if revised_decision {
        ProgressDeltaKind::AuthorizedDecisionRevised
    } else if new_blocker {
        ProgressDeltaKind::ConcreteNewBlocker
    } else if has_new_verified_fact {
        ProgressDeltaKind::NewVerifiedFact
    } else {
        ProgressDeltaKind::NoProgressUnchangedRetry
    }
}

/// Reconcile bounded context renewal against live canonical custody & revisions (#33).
/// Rejects outdated or unverifiable context when worktree HEAD or accepted base drifted or disappeared.
#[allow(clippy::too_many_arguments)]
pub fn reconcile_context_renewal(
    renewal_id: impl Into<String>,
    reason: impl Into<String>,
    custody_task_id: Option<String>,
    expected_base_sha: Option<&str>,
    live_accepted_base_sha: Option<&str>,
    recorded_head_sha: Option<&str>,
    live_worktree_head_sha: Option<&str>,
    path_scope: Vec<String>,
    outstanding_criteria: Vec<String>,
    verified_evidence_refs: Vec<String>,
    skipped_completed_effects: usize,
) -> ContextRenewalSnapshot {
    let mut stale_reason = None;
    let exp_base = expected_base_sha.map(str::trim).filter(|s| !s.is_empty());
    let live_base = live_accepted_base_sha
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let rec_head = recorded_head_sha.map(str::trim).filter(|s| !s.is_empty());
    let live_head = live_worktree_head_sha
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(exp) = exp_base {
        match live_base {
            None => {
                stale_reason = Some(format!(
                    "STALE_CONTEXT_REJECTED: live accepted base unavailable to verify expected base `{exp}`"
                ));
            }
            Some(live) if !exp.eq_ignore_ascii_case(live) => {
                stale_reason = Some(format!(
                    "STALE_CONTEXT_REJECTED: accepted base moved from `{exp}` to `{live}`"
                ));
            }
            _ => {}
        }
    }
    if stale_reason.is_none()
        && let Some(rec) = rec_head
    {
        match live_head {
            None => {
                stale_reason = Some(format!(
                    "STALE_CONTEXT_REJECTED: live worktree HEAD unavailable to verify recorded HEAD `{rec}`"
                ));
            }
            Some(live) if !rec.eq_ignore_ascii_case(live) => {
                stale_reason = Some(format!(
                    "STALE_CONTEXT_REJECTED: worktree HEAD moved externally from `{rec}` to `{live}`"
                ));
            }
            _ => {}
        }
    }
    ContextRenewalSnapshot {
        renewal_id: renewal_id.into(),
        reason: reason.into(),
        custody_task_id,
        accepted_base_sha: live_base.map(str::to_string),
        worktree_head_sha: live_head.map(str::to_string),
        path_scope,
        outstanding_criteria,
        verified_evidence_refs,
        skipped_completed_effects,
        stale_context_rejected: stale_reason.is_some(),
        stale_reason,
    }
}

/// Portfolio-wide inbox attention categories for `GET /v1/inbox`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxCategory {
    HumanDecisionRequired,
    AutomatedRemediation,
    StaleEvidence,
    UnavailableSource,
    Advisory,
}

/// Deduplicated portfolio inbox entry grouped by canonical decision/attention ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxItem {
    pub item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    pub category: InboxCategory,
    pub repo_path: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub title: String,
    pub summary: String,
    pub authority_status: AuthorityStatus,
    pub proof_applicability: ProofApplicability,
    pub freshness: HostFreshness,
    pub source_type: HostSourceType,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<DecisionOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_run_ids: Vec<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<DecisionReceipt>,
}

/// Portfolio-wide deduplicated attention & decision inbox response for `GET /v1/inbox`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxResponse {
    pub schema_version: String,
    pub generated_at: DateTime<Utc>,
    pub repos_scanned: usize,
    pub total_items: usize,
    pub items: Vec<InboxItem>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_binding: Option<RunInferenceBinding>,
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
            inference_binding: None,
            payload: bound_and_redact_payload(payload),
        }
    }

    pub fn with_inference_binding(mut self, binding: Option<RunInferenceBinding>) -> Self {
        self.inference_binding = binding;
        self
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
    /// Canonical repository path or Cloud repository identifier bound to this gate (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_repo: Option<String>,
    /// Authoritative Decapod scope required (e.g. `repo.pr-readiness.v1`, `workbranch.plan.approve`) (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Exact candidate commit SHA bound to this decision (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_sha: Option<String>,
    /// Exact accepted base commit SHA bound to this decision (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    /// Human-readable consequences of admitting or denying this gate (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consequences: Option<String>,
    /// Principal or authority level required to grant this decision (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_required: Option<String>,
    /// Explicit decision expiry timestamp; expired decisions MUST fail closed (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Independent consent channel (`"local"` or `"cloud_portal"`) (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent_channel: Option<String>,
    /// Browser-accessible Propodus Cloud Portal deep link when `consent_channel == "cloud_portal"`
    /// (`<portal_url>/?governance_request=<id>&project_id=<encoded_repo_slug>`) (#19, #2294).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent_url: Option<String>,
    /// Independent Cloud approval request / transition identifier when applicable (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud_request_id: Option<String>,
    /// Expected governance/policy revision bound to this gate (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<i64>,
    /// Expected authority generation bound to this gate (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_generation: Option<i64>,
    pub resolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionReceipt {
    pub receipt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_sha256: Option<String>,
    pub decision_id: String,
    pub run_id: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Authority basis that authorized this receipt (e.g. `session_native`, `signed_policy_receipt`, `cloud_verified_decision`, `github_pr_review`, `local_human_decision`, `human_handoff`) (#19, #28).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_basis: Option<String>,
    /// External authority decision identifier (e.g. verified Cloud decision UUID passed to `--cloud-decision-id`) (#19, #28).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_decision_id: Option<String>,
    /// Independently authenticated policy transition receipt carrier (inline Ed25519 v1
    /// JSON envelope, or path to a regular JSON receipt file) passed to `decapod govern policy consume --receipt` (#28).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_receipt_envelope: Option<String>,
    /// Verified authority generation associated with this receipt (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authority_generation: Option<i64>,
    /// Expiry timestamp of the underlying authority grant (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// Amnion-compatible 64-hex SHA-256 canonical acknowledgment digest (`v1|receipt_id=...|status=...`) (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_ack_sha256: Option<String>,
    /// Bound intent identifier for cross-client traceability (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_id: Option<String>,
    /// Bound session identifier for cross-client traceability (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Bound work-unit identifier for cross-client traceability (#19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_unit_id: Option<String>,
    #[serde(default = "default_freshness_fresh")]
    pub freshness: HostFreshness,
    pub decided_at: DateTime<Utc>,
}

fn default_freshness_fresh() -> HostFreshness {
    HostFreshness::Fresh
}

impl DecisionReceipt {
    /// Compute the canonical Amnion-aligned 64-character lowercase hex SHA-256
    /// acknowledgment digest (`ActionReceiptAck::canonical_sha256` v1 formula).
    pub fn compute_canonical_ack_sha256(&self, repo_id: &str, ack_status: &str) -> String {
        let canonical = format!(
            "v1|receipt_id={}|actor={}|repo_id={}|subject_rev={}|operation={}|scope={}|custody_id={}|request_id={}|status={}",
            self.receipt_id,
            self.actor,
            repo_id,
            self.subject_rev.as_deref().unwrap_or(""),
            self.operation.as_deref().unwrap_or(""),
            self.scope.as_deref().unwrap_or(""),
            self.custody_id.as_deref().unwrap_or(""),
            self.request_id.as_deref().unwrap_or(""),
            ack_status,
        );
        let mut hasher = Sha256::new();
        hasher.update(canonical.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    /// Attach the canonical Amnion-aligned 64-hex acknowledgment digest.
    pub fn with_canonical_ack_sha256(mut self, repo_id: &str, ack_status: &str) -> Self {
        self.canonical_ack_sha256 = Some(self.compute_canonical_ack_sha256(repo_id, ack_status));
        self
    }

    /// Compute and attach a deterministic SHA-256 digest over the canonical
    /// decision receipt fields.
    pub fn with_computed_sha256(mut self) -> Self {
        let canonical = serde_json::json!({
            "receipt_id": &self.receipt_id,
            "decision_id": &self.decision_id,
            "run_id": &self.run_id,
            "action": &self.action,
            "comment": &self.comment,
            "actor": &self.actor,
            "subject_rev": &self.subject_rev,
            "operation": &self.operation,
            "scope": &self.scope,
            "custody_id": &self.custody_id,
            "request_id": &self.request_id,
            "authority_basis": &self.authority_basis,
            "external_decision_id": &self.external_decision_id,
            "authority_generation": &self.authority_generation,
            "decided_at": self.decided_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        self.receipt_sha256 = Some(format!("sha256:{:x}", hasher.finalize()));
        self
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_receipt_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_scope: Option<String>,
    #[serde(default)]
    pub publication_ready: bool,
    pub passed: bool,
    pub candidate_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_tree_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_base_sha: Option<String>,
    #[serde(default)]
    pub authority_status: AuthorityStatus,
    #[serde(default)]
    pub proof_applicability: ProofApplicability,
    #[serde(default)]
    pub outcome_state: AutonomousOutcomeState,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_receipt_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_scope: Option<String>,
    #[serde(default)]
    pub publication_ready: bool,
    pub verified: bool,
    pub candidate_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_tree_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_base_sha: Option<String>,
    #[serde(default)]
    pub authority_status: AuthorityStatus,
    #[serde(default)]
    pub proof_applicability: ProofApplicability,
    pub checkpoint_id: Option<String>,
    pub evidence_refs: Vec<String>,
    pub source_type: HostSourceType,
    pub freshness: HostFreshness,
    pub verified_at: DateTime<Utc>,
}

/// Optional explicit boundary precondition attached to a governed intent (#31).
///
/// Conveys the caller's requested base commit and bounded repository-relative
/// path scope. Decapod remains sole authority over task admission, custody,
/// scope enforcement, and proof.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IntentBoundarySpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_base: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_scope: Vec<String>,
}

impl IntentBoundarySpec {
    pub fn is_empty(&self) -> bool {
        self.expected_base.is_none() && self.path_scope.is_empty()
    }

    pub fn canonical_scope_csv(&self) -> String {
        self.path_scope.join(",")
    }
}

/// Readback-verified boundary confirmation established before inference or edits (#31).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmittedBoundaryVerification {
    pub verified: bool,
    pub resolved_base_branch: String,
    pub resolved_base_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_base: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub canonical_path_scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admitted_task_scope: Option<String>,
    pub worktree_base_sha: String,
    pub transport: String,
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
    #[serde(default)]
    pub authority_status: AuthorityStatus,
    #[serde(default)]
    pub proof_applicability: ProofApplicability,
    #[serde(default)]
    pub publication_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_receipt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_receipt_sha256: Option<String>,
    pub repo_path: String,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_tree_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boundary_verified: Option<bool>,
    pub agent_id: String,
    pub todo_id: Option<String>,
    pub work_unit_id: Option<String>,
    pub transport: String,
    #[serde(default)]
    pub request_mode: RequestMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_context: Option<SelectionContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison_context: Option<ComparisonContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inference_binding: Option<RunInferenceBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<String>,
    /// Strictly distinct session-native autonomous outcome state (#28).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_state: Option<AutonomousOutcomeState>,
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

impl RunSummary {
    /// Return the explicit `AutonomousOutcomeState` when populated, or derive
    /// the canonical non-optimistic fallback from `state`, `authority_status`,
    /// and `proof_applicability` (#28).
    pub fn effective_outcome_state(&self) -> AutonomousOutcomeState {
        if let Some(state) = self.outcome_state {
            return state;
        }
        if self.state == HostRunState::Ready
            && self.authoritative
            && self.authority_status == AuthorityStatus::VerifiedCurrent
            && self.proof_applicability == ProofApplicability::Current
            && self.kernel_receipt_sha256.is_some()
        {
            return AutonomousOutcomeState::Completed;
        }
        match self.disposition.as_deref() {
            Some("external_blocked") => return AutonomousOutcomeState::ExternalBlocked,
            Some("uncertain_reconciliation_required" | "competing_session_conflict") => {
                return AutonomousOutcomeState::Uncertain;
            }
            Some("autonomous_remediation") => {
                return AutonomousOutcomeState::AutonomousRemediation;
            }
            _ => {}
        }
        match self.proof_applicability {
            ProofApplicability::Historical
            | ProofApplicability::Stale
            | ProofApplicability::Unavailable => AutonomousOutcomeState::Uncertain,
            ProofApplicability::Denied => AutonomousOutcomeState::Denied,
            ProofApplicability::Current | ProofApplicability::Missing => match self.state {
                HostRunState::Failed => AutonomousOutcomeState::AutonomousRemediation,
                HostRunState::Blocked => AutonomousOutcomeState::Denied,
                _ => AutonomousOutcomeState::Pending,
            },
        }
    }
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comparisons: Vec<ComparisonTurnRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assessments: Vec<IndependentAssessment>,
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
        inference_binding: None,
        payload,
    };

    let make_summary = |run_id: &str,
                        state: HostRunState,
                        source_type: HostSourceType,
                        freshness: HostFreshness,
                        authoritative: bool,
                        authority_status: AuthorityStatus,
                        proof_applicability: ProofApplicability,
                        publication_ready: bool,
                        validation_scope: Option<&str>,
                        kernel_receipt_sha256: Option<&str>,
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
        authority_status,
        proof_applicability,
        publication_ready,
        validation_scope: validation_scope.map(str::to_string),
        kernel_receipt_id: kernel_receipt_sha256.map(|h| format!("decapod:validation:{h}")),
        kernel_receipt_sha256: kernel_receipt_sha256.map(str::to_string),
        repo_path: "/workspace/example-repo".to_string(),
        worktree_path: Some(format!(
            "/workspace/example-repo/.decapod/workspaces/pincher-{run_id}"
        )),
        branch: Some(format!("agent/pincher-fixture/{run_id}")),
        head_sha: Some("1111111111111111111111111111111111111111".to_string()),
        candidate_tree_sha: Some("2222222222222222222222222222222222222222".to_string()),
        accepted_base_sha: Some("0000000000000000000000000000000000000000".to_string()),
        expected_base_sha: None,
        path_scope: Vec::new(),
        boundary_verified: None,
        agent_id: "pincher-fixture".to_string(),
        todo_id: Some(format!("code_{run_id}")),
        work_unit_id: Some(format!("wu_{run_id}")),
        transport: "native-library".to_string(),
        request_mode: RequestMode::GovernedChange,
        selection_context: None,
        comparison_context: None,
        inference_binding: None,
        disposition: None,
        outcome_state: None,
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
                AuthorityStatus::Incomplete,
                ProofApplicability::Missing,
                false,
                None,
                None,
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
                AuthorityStatus::Blocked,
                ProofApplicability::Missing,
                false,
                None,
                None,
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
                AuthorityStatus::Blocked,
                ProofApplicability::Denied,
                false,
                Some("blocked"),
                None,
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
                AuthorityStatus::Incomplete,
                ProofApplicability::Missing,
                false,
                None,
                None,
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
                AuthorityStatus::VerifiedCurrent,
                ProofApplicability::Current,
                false,
                Some("repository_local_git_readiness"),
                Some("sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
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
                AuthorityStatus::Incomplete,
                ProofApplicability::Missing,
                false,
                None,
                None,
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
                AuthorityStatus::VerifiedCurrent,
                ProofApplicability::Current,
                true,
                Some("publication_readiness"),
                Some("sha256:1111111111111111111111111111111111111111111111111111111111111111"),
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
                AuthorityStatus::Failed,
                ProofApplicability::Missing,
                false,
                Some("failed"),
                None,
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
                HostRunState::Interrupted,
                HostSourceType::Pincher,
                HostFreshness::Stale,
                false,
                AuthorityStatus::Historical,
                ProofApplicability::Historical,
                false,
                Some("repository_local_git_readiness"),
                Some("sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
                0,
                0,
                Some(true),
                Some(false),
                1,
                Some(
                    "HEAD moved since canonical validation receipt; proof is historical"
                        .to_string(),
                ),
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
                AuthorityStatus::Unverified,
                ProofApplicability::Unavailable,
                false,
                None,
                None,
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
                AuthorityStatus::Unverified,
                ProofApplicability::Missing,
                false,
                None,
                None,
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
