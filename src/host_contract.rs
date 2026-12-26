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
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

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

/// Canonical schema version for bounded read-only Decapod Inquisition context capsules (#40).
pub const INQUISITION_CAPSULE_SCHEMA_VERSION: &str = "decapod.inquisition-capsule.v1";

/// Canonical schema version for zero-transcript custody handoff envelopes (#40).
pub const HANDOFF_ENVELOPE_V2_SCHEMA_VERSION: &str = "decapod.handoff-envelope.v2";

/// Maximum bounded serialized size (256 KiB) for a zero-transcript handoff envelope (#40).
pub const MAX_HANDOFF_ENVELOPE_BYTES: usize = 256 * 1024;

/// Maximum bounded SDLC observations retained in an Inquisition context capsule (#40).
pub const MAX_INQUISITION_OBSERVATIONS: usize = 64;

/// Maximum bounded characters rendered into an Inquisition orientation summary (#40).
pub const MAX_INQUISITION_ORIENTATION_CHARS: usize = 4096;

/// Explicit tag attached to stale or unlinked SDLC observations during context renewal (#40).
pub const STALE_ORIENTATION_TAG: &str = "[STALE / ORIENTATION ONLY]";

/// Maximum bounded event payload size persisted per observation line (64 KiB).
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 64 * 1024;

/// Maximum bounded events retained per run log before oldest-ring compaction.
pub const MAX_EVENTS_PER_RUN: usize = 4_096;

/// Canonical schema version for per-invocation tool effect attribution receipts (#48).
pub const TOOL_EFFECT_RECEIPT_SCHEMA_VERSION: &str = "decapod.tool-effect-receipt.v1";

/// Maximum bounded tool effect receipts retained in a single execution ledger (#48).
pub const MAX_TOOL_LEDGER_RECEIPTS: usize = 2_048;

/// Canonical schema version for typed active dispatch target identities (#58).
pub const DISPATCH_TARGET_SCHEMA_VERSION: &str = "pincher.dispatch_target.v1";

/// Canonical schema version for independent persisted dispatch receipts (#58).
pub const DISPATCH_RECEIPT_SCHEMA_VERSION: &str = "pincher.dispatch_receipt.v1";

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
    pub const INQUISITION_CAPSULE_HYDRATED: &str = "inquisition.capsule.hydrated";
    pub const SDLC_FRESHNESS_CHECKED: &str = "sdlc.freshness.checked";
    pub const CROSS_REPO_PRECONDITION_EVALUATED: &str = "cross_repo.precondition.evaluated";
    pub const HANDOFF_ENVELOPE_EMITTED: &str = "handoff.envelope.emitted";
    pub const RESOURCE_METER_RECORDED: &str = "resource.meter.recorded";
    pub const TOOL_GUARD_AUDIT: &str = "tool.guard.audit";
    pub const REMEDIATION_RUN_COMPLETED: &str = "remediation.run.completed";
    pub const DELIVERY_ACTION_EXECUTED: &str = "delivery.action.executed";
    pub const EXTENSION_SIDECAR_EXECUTED: &str = "extension.sidecar.executed";
    pub const MAINTENANCE_CYCLE_COMPLETED: &str = "maintenance.cycle.completed";
    pub const FORMAL_CEGIS_COMPLETED: &str = "formal.cegis.completed";
    pub const BENCHMARK_COHORT_COMPLETED: &str = "benchmark.cohort.completed";
    pub const DISPATCH_BOUND: &str = "dispatch.bound";
    pub const SESSION_OBSERVATION_RECORDED: &str = "session.observation.recorded";
    pub const OBSERVATION_CONSENT_WITHDRAWN: &str = "observation.consent.withdrawn";
    pub const OTEL_EXPORT_AUDITED: &str = "otel.export.audited";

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
        INQUISITION_CAPSULE_HYDRATED,
        SDLC_FRESHNESS_CHECKED,
        CROSS_REPO_PRECONDITION_EVALUATED,
        HANDOFF_ENVELOPE_EMITTED,
        RESOURCE_METER_RECORDED,
        TOOL_GUARD_AUDIT,
        REMEDIATION_RUN_COMPLETED,
        DELIVERY_ACTION_EXECUTED,
        EXTENSION_SIDECAR_EXECUTED,
        MAINTENANCE_CYCLE_COMPLETED,
        FORMAL_CEGIS_COMPLETED,
        BENCHMARK_COHORT_COMPLETED,
        DISPATCH_BOUND,
        SESSION_OBSERVATION_RECORDED,
        OBSERVATION_CONSENT_WITHDRAWN,
        OTEL_EXPORT_AUDITED,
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

pub(crate) fn deserialize_non_readiness_flag<'de, D>(
    deserializer: D,
) -> std::result::Result<bool, D::Error>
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

/// Bounded context renewal snapshot emitted via `context.renewed` on resume (#33, #40).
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
    /// Bounded read-only SDLC observations carried across renewal with explicit
    /// `[STALE / ORIENTATION ONLY]` tagging for stale or unlinked entries (#40).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sdlc_observations: Vec<SdlcObservationEntry>,
    /// Observation IDs tagged `[STALE / ORIENTATION ONLY]` during renewal (#40).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tagged_stale_observations: Vec<String>,
}

/// Truthful freshness classification for SDLC snapshots and Inquisition capsules (#40).
/// Never fabricates `Fresh` when timestamps, revisions, or surfaces are missing/unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SdlcFreshnessStatus {
    Fresh,
    Stale,
    Missing,
    Mismatch,
    #[default]
    Unavailable,
}

impl SdlcFreshnessStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Stale => "stale",
            Self::Missing => "missing",
            Self::Mismatch => "mismatch",
            Self::Unavailable => "unavailable",
        }
    }

    /// True when this freshness status MUST block unsafe silent transitions.
    pub fn blocks_unsafe_transition(self) -> bool {
        !matches!(self, Self::Fresh)
    }
}

/// Exact repository revision anchor `(repo_id, commit_sha, hash_alg)` used for
/// SDLC freshness verification (#40).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdlcRevisionAnchor {
    pub repo_id: String,
    pub commit_sha: String,
    #[serde(default = "default_git_hash_alg")]
    pub hash_alg: String,
}

fn default_git_hash_alg() -> String {
    "sha1".to_string()
}

impl SdlcRevisionAnchor {
    pub fn new(
        repo_id: impl Into<String>,
        commit_sha: impl Into<String>,
        hash_alg: impl Into<String>,
    ) -> Self {
        Self {
            repo_id: repo_id.into(),
            commit_sha: commit_sha.into(),
            hash_alg: hash_alg.into(),
        }
    }

    pub fn is_complete(&self) -> bool {
        !self.repo_id.trim().is_empty()
            && !self.commit_sha.trim().is_empty()
            && !self.hash_alg.trim().is_empty()
    }
}

/// Expected revision anchor and optional TTL window for verifying SDLC freshness (#40).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdlcFreshnessExpectation {
    pub expected_repo_id: String,
    pub expected_commit_sha: String,
    #[serde(default = "default_git_hash_alg")]
    pub expected_hash_alg: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ttl_seconds: Option<u64>,
    pub evaluated_at: DateTime<Utc>,
}

/// Explicit, fail-closed outcome of SDLC freshness verification (#40).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdlcFreshnessVerdict {
    pub status: SdlcFreshnessStatus,
    pub blocks_transition: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age_seconds: Option<u64>,
    pub reason: String,
    pub expected_anchor: SdlcRevisionAnchor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_anchor: Option<SdlcRevisionAnchor>,
}

/// Verify an observed SDLC anchor and observation timestamp against an expected
/// `(repo_id, commit_sha, hash_alg)` and optional TTL (#40).
///
/// Guarantees:
/// - Missing or incomplete observed/expected anchors return `Missing` (`blocks_transition = true`).
/// - Differing `repo_id`, `commit_sha`, or `hash_alg` return `Mismatch` (`blocks_transition = true`).
/// - Missing `observed_at` when `max_ttl_seconds` is enforced returns `Missing` (`blocks_transition = true`).
/// - Future timestamps beyond 60s skew or ages exceeding `max_ttl_seconds` return `Stale` (`blocks_transition = true`).
/// - Only an exact `(repo_id, commit_sha, hash_alg)` match within TTL returns `Fresh` (`blocks_transition = false`).
pub fn verify_sdlc_freshness(
    observed_anchor: Option<&SdlcRevisionAnchor>,
    observed_at: Option<DateTime<Utc>>,
    expectation: &SdlcFreshnessExpectation,
) -> SdlcFreshnessVerdict {
    let expected_anchor = SdlcRevisionAnchor {
        repo_id: expectation.expected_repo_id.trim().to_string(),
        commit_sha: expectation.expected_commit_sha.trim().to_string(),
        hash_alg: expectation.expected_hash_alg.trim().to_ascii_lowercase(),
    };
    if !expected_anchor.is_complete() {
        return SdlcFreshnessVerdict {
            status: SdlcFreshnessStatus::Missing,
            blocks_transition: true,
            age_seconds: None,
            reason: "SDLC_FRESHNESS_MISSING: expected revision anchor (repo_id, commit_sha, hash_alg) is incomplete".to_string(),
            expected_anchor,
            observed_anchor: observed_anchor.cloned(),
        };
    }

    let Some(obs_raw) = observed_anchor else {
        return SdlcFreshnessVerdict {
            status: SdlcFreshnessStatus::Missing,
            blocks_transition: true,
            age_seconds: None,
            reason: "SDLC_FRESHNESS_MISSING: observed SDLC revision anchor is missing".to_string(),
            expected_anchor,
            observed_anchor: None,
        };
    };

    let obs = SdlcRevisionAnchor {
        repo_id: obs_raw.repo_id.trim().to_string(),
        commit_sha: obs_raw.commit_sha.trim().to_string(),
        hash_alg: obs_raw.hash_alg.trim().to_ascii_lowercase(),
    };
    if !obs.is_complete() {
        return SdlcFreshnessVerdict {
            status: SdlcFreshnessStatus::Missing,
            blocks_transition: true,
            age_seconds: None,
            reason: "SDLC_FRESHNESS_MISSING: observed SDLC revision anchor has empty fields"
                .to_string(),
            expected_anchor,
            observed_anchor: Some(obs),
        };
    }

    if obs.repo_id != expected_anchor.repo_id {
        return SdlcFreshnessVerdict {
            status: SdlcFreshnessStatus::Mismatch,
            blocks_transition: true,
            age_seconds: None,
            reason: format!(
                "SDLC_ANCHOR_MISMATCH: observed repo_id `{}` does not match expected `{}`",
                obs.repo_id, expected_anchor.repo_id
            ),
            expected_anchor,
            observed_anchor: Some(obs),
        };
    }
    if !obs.hash_alg.eq_ignore_ascii_case(&expected_anchor.hash_alg) {
        return SdlcFreshnessVerdict {
            status: SdlcFreshnessStatus::Mismatch,
            blocks_transition: true,
            age_seconds: None,
            reason: format!(
                "SDLC_ANCHOR_MISMATCH: observed hash_alg `{}` does not match expected `{}`",
                obs.hash_alg, expected_anchor.hash_alg
            ),
            expected_anchor,
            observed_anchor: Some(obs),
        };
    }
    if !obs
        .commit_sha
        .eq_ignore_ascii_case(&expected_anchor.commit_sha)
    {
        return SdlcFreshnessVerdict {
            status: SdlcFreshnessStatus::Mismatch,
            blocks_transition: true,
            age_seconds: None,
            reason: format!(
                "SDLC_ANCHOR_MISMATCH: observed commit_sha `{}` does not match expected `{}`",
                obs.commit_sha, expected_anchor.commit_sha
            ),
            expected_anchor,
            observed_anchor: Some(obs),
        };
    }

    let age_seconds = if let Some(ts) = observed_at {
        let delta = expectation.evaluated_at.signed_duration_since(ts);
        let secs = delta.num_seconds();
        if secs < -60 {
            return SdlcFreshnessVerdict {
                status: SdlcFreshnessStatus::Stale,
                blocks_transition: true,
                age_seconds: None,
                reason: format!(
                    "SDLC_FRESHNESS_CLOCK_SKEW: observed_at `{}` is {}s ahead of evaluated_at `{}`",
                    ts.to_rfc3339(),
                    -secs,
                    expectation.evaluated_at.to_rfc3339()
                ),
                expected_anchor,
                observed_anchor: Some(obs),
            };
        }
        Some(secs.max(0) as u64)
    } else {
        None
    };

    if let Some(max_ttl) = expectation.max_ttl_seconds {
        let Some(age) = age_seconds else {
            return SdlcFreshnessVerdict {
                status: SdlcFreshnessStatus::Missing,
                blocks_transition: true,
                age_seconds: None,
                reason: format!(
                    "SDLC_FRESHNESS_MISSING: observed_at timestamp is required to verify TTL ({max_ttl}s)"
                ),
                expected_anchor,
                observed_anchor: Some(obs),
            };
        };
        if age > max_ttl {
            return SdlcFreshnessVerdict {
                status: SdlcFreshnessStatus::Stale,
                blocks_transition: true,
                age_seconds: Some(age),
                reason: format!(
                    "SDLC_FRESHNESS_STALE: observation age {age}s exceeds TTL {max_ttl}s"
                ),
                expected_anchor,
                observed_anchor: Some(obs),
            };
        }
    }

    SdlcFreshnessVerdict {
        status: SdlcFreshnessStatus::Fresh,
        blocks_transition: false,
        age_seconds,
        reason: "SDLC revision anchor and TTL verified fresh".to_string(),
        expected_anchor,
        observed_anchor: Some(obs),
    }
}

/// Availability status for an individual read-only Decapod Inquisition surface (#40).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InquisitionSurfaceStatus {
    Hydrated,
    Stale,
    #[default]
    Unavailable,
}

/// Bounded read-only SDLC observation entry hydrated into an Inquisition capsule (#40).
/// Strictly non-authoritative (`grants_readiness == false` enforced fail-closed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdlcObservationEntry {
    pub observation_id: String,
    pub kind: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<SdlcRevisionAnchor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u64>,
    #[serde(default)]
    pub freshness: SdlcFreshnessStatus,
    #[serde(default)]
    pub linked_to_candidate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orientation_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
    /// SDLC observations NEVER grant readiness or authorize transitions.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

impl SdlcObservationEntry {
    /// Ensure stale or unlinked observations carry the explicit `[STALE / ORIENTATION ONLY]` tag.
    pub fn apply_stale_orientation_tag(&mut self) {
        self.grants_readiness = false;
        let is_stale_or_unlinked =
            !self.linked_to_candidate || self.freshness != SdlcFreshnessStatus::Fresh;
        if is_stale_or_unlinked {
            self.orientation_tag = Some(STALE_ORIENTATION_TAG.to_string());
        } else {
            self.orientation_tag = None;
        }
    }
}

/// Bounded read-only summary of a Decapod `inquisition.impact` response (#40).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InquisitionImpactSummary {
    #[serde(default)]
    pub status: InquisitionSurfaceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub impacted_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmapped_changed_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blind_spots: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    /// Impact summaries NEVER grant readiness.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

/// Bounded read-only summary of a Decapod `inquisition.handoff` response (#40).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct InquisitionHandoffSummary {
    #[serde(default)]
    pub status: InquisitionSurfaceStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub converged_intent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_alternatives: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub epistemic_unknowns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_obligations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    /// Handoff summaries NEVER grant readiness.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

fn default_inquisition_capsule_schema_version() -> String {
    INQUISITION_CAPSULE_SCHEMA_VERSION.to_string()
}

/// Bounded, read-only Inquisition-hydrated context capsule consumed during
/// `ContextResolved` before provider inference (#40).
///
/// Invariants:
/// - `grants_readiness == false` is strictly enforced (deserialization fails closed on `true`).
/// - Unavailable optional Decapod Inquisition/SDLC surfaces are surfaced explicitly
///   as `unavailable` / `stale` — NEVER fabricated as `fresh`.
/// - Stale or unlinked `sdlc_observations` are explicitly tagged `[STALE / ORIENTATION ONLY]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InquisitionContextCapsule {
    #[serde(default = "default_inquisition_capsule_schema_version")]
    pub schema_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<SdlcRevisionAnchor>,
    pub hydrated_at: DateTime<Utc>,
    #[serde(default)]
    pub freshness: SdlcFreshnessStatus,
    #[serde(default)]
    pub handoff: InquisitionHandoffSummary,
    #[serde(default)]
    pub impact: InquisitionImpactSummary,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sdlc_observations: Vec<SdlcObservationEntry>,
    #[serde(default)]
    pub truncated_observations: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable_surfaces: Vec<String>,
    #[serde(default)]
    pub capsule_digest: String,
    /// Inquisition context capsules NEVER grant readiness or widen authority.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

impl InquisitionContextCapsule {
    /// Construct a truthful `Unavailable` capsule when optional Inquisition/SDLC
    /// surfaces are absent or unsupported by the control plane.
    pub fn unavailable(anchor: Option<SdlcRevisionAnchor>, reason: impl Into<String>) -> Self {
        let reason_text = redact_secrets(&reason.into());
        let mut capsule = Self {
            schema_version: INQUISITION_CAPSULE_SCHEMA_VERSION.to_string(),
            anchor,
            hydrated_at: Utc::now(),
            freshness: SdlcFreshnessStatus::Unavailable,
            handoff: InquisitionHandoffSummary {
                status: InquisitionSurfaceStatus::Unavailable,
                unavailable_reason: Some(reason_text.clone()),
                grants_readiness: false,
                ..Default::default()
            },
            impact: InquisitionImpactSummary {
                status: InquisitionSurfaceStatus::Unavailable,
                unavailable_reason: Some(reason_text),
                grants_readiness: false,
                ..Default::default()
            },
            sdlc_observations: Vec::new(),
            truncated_observations: 0,
            unavailable_surfaces: vec![
                "inquisition.handoff".to_string(),
                "inquisition.impact".to_string(),
                "sdlc_observations".to_string(),
            ],
            capsule_digest: String::new(),
            grants_readiness: false,
        };
        capsule.capsule_digest = capsule.compute_digest();
        capsule
    }

    /// Returns true if any carried SDLC observation is stale, missing, mismatched, or unlinked.
    pub fn has_stale_or_mismatched_sdlc(&self) -> bool {
        self.sdlc_observations
            .iter()
            .any(|o| o.freshness != SdlcFreshnessStatus::Fresh || !o.linked_to_candidate)
    }

    /// Compute a deterministic SHA-256 digest over canonical capsule fields.
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "anchor": &self.anchor,
            "freshness": self.freshness,
            "handoff": &self.handoff,
            "impact": &self.impact,
            "sdlc_observations": &self.sdlc_observations,
            "truncated_observations": self.truncated_observations,
            "unavailable_surfaces": &self.unavailable_surfaces,
            "grants_readiness": false,
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }

    /// Reconcile the capsule and all carried `sdlc_observations` against an
    /// expected `(repo_id, commit_sha, hash_alg)` anchor and optional TTL.
    /// Tags every stale, mismatched, missing, or unlinked observation with
    /// `[STALE / ORIENTATION ONLY]` and updates overall capsule freshness truthfully.
    pub fn reconcile_freshness(
        &mut self,
        expectation: &SdlcFreshnessExpectation,
    ) -> SdlcFreshnessVerdict {
        self.grants_readiness = false;
        self.handoff.grants_readiness = false;
        self.impact.grants_readiness = false;

        let mut any_obs_stale = false;
        for obs in &mut self.sdlc_observations {
            let obs_expectation = SdlcFreshnessExpectation {
                expected_repo_id: expectation.expected_repo_id.clone(),
                expected_commit_sha: expectation.expected_commit_sha.clone(),
                expected_hash_alg: expectation.expected_hash_alg.clone(),
                max_ttl_seconds: obs.ttl_seconds.or(expectation.max_ttl_seconds),
                evaluated_at: expectation.evaluated_at,
            };
            let obs_verdict =
                verify_sdlc_freshness(obs.anchor.as_ref(), obs.observed_at, &obs_expectation);
            obs.freshness = obs_verdict.status;
            obs.linked_to_candidate = obs_verdict.status == SdlcFreshnessStatus::Fresh;
            obs.apply_stale_orientation_tag();
            if obs.freshness != SdlcFreshnessStatus::Fresh {
                any_obs_stale = true;
            }
        }

        let mut verdict =
            verify_sdlc_freshness(self.anchor.as_ref(), Some(self.hydrated_at), expectation);

        let all_surfaces_unavailable = self.handoff.status == InquisitionSurfaceStatus::Unavailable
            && self.impact.status == InquisitionSurfaceStatus::Unavailable
            && self.sdlc_observations.is_empty();

        if all_surfaces_unavailable {
            self.freshness = SdlcFreshnessStatus::Unavailable;
            verdict.status = SdlcFreshnessStatus::Unavailable;
            verdict.blocks_transition = true;
            verdict.reason = "SDLC_FRESHNESS_UNAVAILABLE: all Inquisition and SDLC observation surfaces are unavailable".to_string();
        } else if verdict.status != SdlcFreshnessStatus::Fresh {
            self.freshness = verdict.status;
        } else if any_obs_stale
            || self.handoff.status == InquisitionSurfaceStatus::Stale
            || self.impact.status == InquisitionSurfaceStatus::Stale
        {
            self.freshness = SdlcFreshnessStatus::Stale;
            verdict.status = SdlcFreshnessStatus::Stale;
            verdict.blocks_transition = true;
            verdict.reason = "SDLC_FRESHNESS_STALE: one or more Inquisition or SDLC observations are stale or unlinked to the candidate revision".to_string();
        } else {
            self.freshness = SdlcFreshnessStatus::Fresh;
        }

        self.capsule_digest = self.compute_digest();
        verdict
    }

    /// Render a bounded, secret-redacted read-only orientation prompt summary.
    /// Explicitly declares `grants_readiness=false` (NOT authorization) and tags
    /// stale/unlinked observations with `[STALE / ORIENTATION ONLY]`.
    pub fn to_bounded_orientation_text(&self) -> String {
        let mut lines = vec![format!(
            "Inquisition Context Capsule (READ-ONLY ORIENTATION — grants_readiness=false, NOT authorization): freshness={} digest={}",
            self.freshness.as_str(),
            self.capsule_digest
        )];
        if let Some(ref anchor) = self.anchor {
            lines.push(format!(
                "Anchor: repo={} commit={} alg={}",
                redact_secrets(&anchor.repo_id),
                redact_secrets(&anchor.commit_sha),
                redact_secrets(&anchor.hash_alg),
            ));
        }
        if !self.unavailable_surfaces.is_empty() {
            lines.push(format!(
                "Unavailable surfaces (unverified): {}",
                self.unavailable_surfaces.join(", ")
            ));
        }
        if self.handoff.status != InquisitionSurfaceStatus::Unavailable {
            if let Some(ref intent) = self.handoff.converged_intent {
                lines.push(format!(
                    "Handoff converged intent: {}",
                    redact_secrets(intent)
                ));
            }
            if !self.handoff.rejected_alternatives.is_empty() {
                let items: Vec<String> = self
                    .handoff
                    .rejected_alternatives
                    .iter()
                    .take(8)
                    .map(|s| redact_secrets(s))
                    .collect();
                lines.push(format!("Rejected alternatives: {}", items.join("; ")));
            }
            if !self.handoff.epistemic_unknowns.is_empty() {
                let items: Vec<String> = self
                    .handoff
                    .epistemic_unknowns
                    .iter()
                    .take(8)
                    .map(|s| redact_secrets(s))
                    .collect();
                lines.push(format!("Epistemic unknowns: {}", items.join("; ")));
            }
            if !self.handoff.open_obligations.is_empty() {
                let items: Vec<String> = self
                    .handoff
                    .open_obligations
                    .iter()
                    .take(8)
                    .map(|s| redact_secrets(s))
                    .collect();
                lines.push(format!("Open obligations: {}", items.join("; ")));
            }
        }
        if self.impact.status != InquisitionSurfaceStatus::Unavailable {
            if !self.impact.impacted_targets.is_empty() {
                let items: Vec<String> = self
                    .impact
                    .impacted_targets
                    .iter()
                    .take(16)
                    .map(|s| redact_secrets(s))
                    .collect();
                lines.push(format!("Impacted targets: {}", items.join(", ")));
            }
            if !self.impact.unmapped_changed_paths.is_empty() {
                let items: Vec<String> = self
                    .impact
                    .unmapped_changed_paths
                    .iter()
                    .take(16)
                    .map(|s| redact_secrets(s))
                    .collect();
                lines.push(format!("Unmapped changed paths: {}", items.join(", ")));
            }
            if !self.impact.blind_spots.is_empty() {
                let items: Vec<String> = self
                    .impact
                    .blind_spots
                    .iter()
                    .take(8)
                    .map(|s| redact_secrets(s))
                    .collect();
                lines.push(format!("Blind spots: {}", items.join("; ")));
            }
        }
        if !self.sdlc_observations.is_empty() {
            lines.push(format!(
                "SDLC observations ({}, truncated={}):",
                self.sdlc_observations.len(),
                self.truncated_observations
            ));
            for obs in self.sdlc_observations.iter().take(16) {
                let tag_prefix = obs
                    .orientation_tag
                    .as_deref()
                    .map(|t| format!("{t} "))
                    .unwrap_or_default();
                lines.push(format!(
                    "- {tag_prefix}[{}:{}] {}",
                    redact_secrets(&obs.kind),
                    obs.freshness.as_str(),
                    redact_secrets(&obs.summary)
                ));
            }
        }
        lines
            .join("\n")
            .chars()
            .take(MAX_INQUISITION_ORIENTATION_CHARS)
            .collect()
    }
}

/// Tag stale or unlinked SDLC observations with `[STALE / ORIENTATION ONLY]`
/// relative to the live candidate revision anchor (#40).
pub fn tag_stale_sdlc_observations(
    observations: &[SdlcObservationEntry],
    expected_repo_id: Option<&str>,
    live_commit_sha: Option<&str>,
    expected_hash_alg: &str,
    default_ttl_seconds: Option<u64>,
    evaluated_at: DateTime<Utc>,
) -> (Vec<SdlcObservationEntry>, Vec<String>) {
    let mut out = Vec::with_capacity(observations.len().min(MAX_INQUISITION_OBSERVATIONS));
    let mut tagged_ids = Vec::new();
    let live_commit = live_commit_sha
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let exp_repo = expected_repo_id.map(str::trim).filter(|s| !s.is_empty());

    for obs in observations.iter().take(MAX_INQUISITION_OBSERVATIONS) {
        let mut entry = obs.clone();
        entry.grants_readiness = false;
        if live_commit.is_empty() {
            entry.linked_to_candidate = false;
            if entry.freshness == SdlcFreshnessStatus::Fresh {
                entry.freshness = SdlcFreshnessStatus::Stale;
            }
            entry.apply_stale_orientation_tag();
            tagged_ids.push(entry.observation_id.clone());
            out.push(entry);
            continue;
        }
        let repo_id_for_check = exp_repo
            .map(str::to_string)
            .or_else(|| entry.anchor.as_ref().map(|a| a.repo_id.clone()))
            .unwrap_or_default();
        let expectation = SdlcFreshnessExpectation {
            expected_repo_id: repo_id_for_check,
            expected_commit_sha: live_commit.to_string(),
            expected_hash_alg: expected_hash_alg.to_string(),
            max_ttl_seconds: entry.ttl_seconds.or(default_ttl_seconds),
            evaluated_at,
        };
        let verdict = verify_sdlc_freshness(entry.anchor.as_ref(), entry.observed_at, &expectation);
        entry.freshness = verdict.status;
        entry.linked_to_candidate = verdict.status == SdlcFreshnessStatus::Fresh;
        entry.apply_stale_orientation_tag();
        if entry.orientation_tag.is_some() {
            tagged_ids.push(entry.observation_id.clone());
        }
        out.push(entry);
    }
    (out, tagged_ids)
}

/// Structured rejected-hypothesis record carried in `decapod.handoff-envelope.v2`
/// so successor agents avoid repeating already-refuted approaches without needing
/// raw chat transcripts (#40).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedHypothesisRecord {
    pub hypothesis_id: String,
    pub summary: String,
    pub failure_reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
    pub recorded_at: DateTime<Utc>,
}

fn deserialize_zero_transcript_flag<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = bool::deserialize(deserializer)?;
    if val {
        return Err(serde::de::Error::custom(
            "TRANSCRIPT_BLOAT_DENIED: decapod.handoff-envelope.v2 must never embed raw chat transcripts",
        ));
    }
    Ok(false)
}

fn default_handoff_envelope_v2_schema_version() -> String {
    HANDOFF_ENVELOPE_V2_SCHEMA_VERSION.to_string()
}

/// Typed verification error returned when validating or replaying a
/// `decapod.handoff-envelope.v2` zero-transcript custody packet (#40).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HandoffVerificationError {
    #[error("UNSUPPORTED_HANDOFF_SCHEMA: expected `{expected}`, got `{observed}`")]
    UnsupportedSchema { expected: String, observed: String },
    #[error("TRANSCRIPT_BLOAT_DENIED: {reason}")]
    TranscriptBloatDenied { reason: String },
    #[error("HANDOFF_ENVELOPE_OVERSIZED: {bytes} bytes exceeds maximum {max_bytes} bytes")]
    Oversized { bytes: usize, max_bytes: usize },
    #[error("HANDOFF_DIGEST_MISMATCH: expected `{expected}`, observed `{observed}`")]
    DigestMismatch { expected: String, observed: String },
    #[error("HANDOFF_INVALID_ENVELOPE: {reason}")]
    InvalidEnvelope { reason: String },
}

/// Zero-transcript custody handoff packet (`decapod.handoff-envelope.v2`, #40).
///
/// Carries converged intent, evidence references, unresolved assumptions, open
/// obligations, rejected hypotheses, and exact `(repo_id, branch, commit_sha)`
/// custody anchors within a strict `< 256 KiB` bound with ZERO raw chat-transcript
/// bloat and deterministic SHA-256 round-trip replay verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffEnvelopeV2 {
    #[serde(default = "default_handoff_envelope_v2_schema_version")]
    pub schema_version: String,
    pub envelope_id: String,
    pub run_id: String,
    pub intent_id: String,
    pub correlation_id: String,
    pub converged_intent: String,
    pub terminal_state: String,
    pub repo_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_unit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_assumptions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_obligations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_hypotheses: Vec<RejectedHypothesisRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consumed_capsule_digests: Vec<String>,
    /// Strictly `false`: raw chat transcripts are forbidden in handoff envelopes.
    #[serde(default, deserialize_with = "deserialize_zero_transcript_flag")]
    pub raw_transcript_included: bool,
    /// Handoff envelopes NEVER self-grant readiness.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
    #[serde(default)]
    pub envelope_digest: String,
    pub created_at: DateTime<Utc>,
}

/// Canonical alias for [`HandoffEnvelopeV2`].
pub type HandoffEnvelope = HandoffEnvelopeV2;

impl HandoffEnvelopeV2 {
    /// Normalize sorted/deduped collections, redact secrets, enforce zero-transcript
    /// invariants, and compute a deterministic SHA-256 `envelope_digest`.
    pub fn finalize(mut self) -> std::result::Result<Self, HandoffVerificationError> {
        self.schema_version = HANDOFF_ENVELOPE_V2_SCHEMA_VERSION.to_string();
        self.raw_transcript_included = false;
        self.grants_readiness = false;
        self.converged_intent = redact_secrets(&self.converged_intent);
        self.evidence_refs = self
            .evidence_refs
            .into_iter()
            .map(|r| redact_secrets(r.trim()))
            .filter(|r| !r.is_empty())
            .collect();
        self.evidence_refs.sort();
        self.evidence_refs.dedup();
        self.unresolved_assumptions = self
            .unresolved_assumptions
            .into_iter()
            .map(|s| redact_secrets(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
        self.unresolved_assumptions.sort();
        self.unresolved_assumptions.dedup();
        self.open_obligations = self
            .open_obligations
            .into_iter()
            .map(|s| redact_secrets(s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
        self.open_obligations.sort();
        self.open_obligations.dedup();
        self.consumed_capsule_digests = self
            .consumed_capsule_digests
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.consumed_capsule_digests.sort();
        self.consumed_capsule_digests.dedup();
        for hyp in &mut self.rejected_hypotheses {
            hyp.summary = redact_secrets(&hyp.summary);
            hyp.failure_reason = redact_secrets(&hyp.failure_reason);
            hyp.evidence_refs = hyp
                .evidence_refs
                .iter()
                .map(|r| redact_secrets(r.trim()))
                .filter(|r| !r.is_empty())
                .collect();
            hyp.evidence_refs.sort();
            hyp.evidence_refs.dedup();
        }
        self.rejected_hypotheses
            .sort_by(|a, b| a.hypothesis_id.cmp(&b.hypothesis_id));
        self.envelope_digest = self.compute_digest();
        self.verify_replay()?;
        Ok(self)
    }

    /// Deterministic SHA-256 digest over canonical envelope content (excluding `envelope_digest`).
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "envelope_id": &self.envelope_id,
            "run_id": &self.run_id,
            "intent_id": &self.intent_id,
            "correlation_id": &self.correlation_id,
            "converged_intent": &self.converged_intent,
            "terminal_state": &self.terminal_state,
            "repo_id": &self.repo_id,
            "branch": &self.branch,
            "commit_sha": &self.commit_sha,
            "base_sha": &self.base_sha,
            "task_id": &self.task_id,
            "work_unit_id": &self.work_unit_id,
            "lease_generation": self.lease_generation,
            "evidence_refs": &self.evidence_refs,
            "unresolved_assumptions": &self.unresolved_assumptions,
            "open_obligations": &self.open_obligations,
            "rejected_hypotheses": &self.rejected_hypotheses,
            "consumed_capsule_digests": &self.consumed_capsule_digests,
            "raw_transcript_included": false,
            "grants_readiness": false,
            "created_at": self.created_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }

    /// Serialize deterministically to compact JSON after enforcing replay invariants and size bounds.
    pub fn canonical_json(&self) -> std::result::Result<String, HandoffVerificationError> {
        self.verify_replay()?;
        let encoded =
            serde_json::to_string(self).map_err(|e| HandoffVerificationError::InvalidEnvelope {
                reason: format!("failed to serialize handoff envelope: {e}"),
            })?;
        if encoded.len() > MAX_HANDOFF_ENVELOPE_BYTES {
            return Err(HandoffVerificationError::Oversized {
                bytes: encoded.len(),
                max_bytes: MAX_HANDOFF_ENVELOPE_BYTES,
            });
        }
        Ok(encoded)
    }

    /// Verify schema version, required anchors, zero-transcript invariant, size bound,
    /// and exact SHA-256 digest equality for deterministic round-trip replay (#40).
    pub fn verify_replay(&self) -> std::result::Result<(), HandoffVerificationError> {
        if self.schema_version != HANDOFF_ENVELOPE_V2_SCHEMA_VERSION {
            return Err(HandoffVerificationError::UnsupportedSchema {
                expected: HANDOFF_ENVELOPE_V2_SCHEMA_VERSION.to_string(),
                observed: self.schema_version.clone(),
            });
        }
        if self.raw_transcript_included {
            return Err(HandoffVerificationError::TranscriptBloatDenied {
                reason: "raw_transcript_included must be false".to_string(),
            });
        }
        if self.grants_readiness {
            return Err(HandoffVerificationError::InvalidEnvelope {
                reason: "grants_readiness must be false".to_string(),
            });
        }
        if self.envelope_id.trim().is_empty()
            || self.run_id.trim().is_empty()
            || self.intent_id.trim().is_empty()
            || self.converged_intent.trim().is_empty()
            || self.repo_id.trim().is_empty()
        {
            return Err(HandoffVerificationError::InvalidEnvelope {
                reason: "envelope_id, run_id, intent_id, converged_intent, and repo_id must be non-empty".to_string(),
            });
        }
        let expected = self.compute_digest();
        if self.envelope_digest != expected {
            return Err(HandoffVerificationError::DigestMismatch {
                expected,
                observed: self.envelope_digest.clone(),
            });
        }
        let encoded_len = serde_json::to_vec(self)
            .map(|b| b.len())
            .unwrap_or(usize::MAX);
        if encoded_len > MAX_HANDOFF_ENVELOPE_BYTES {
            return Err(HandoffVerificationError::Oversized {
                bytes: encoded_len,
                max_bytes: MAX_HANDOFF_ENVELOPE_BYTES,
            });
        }
        Ok(())
    }

    /// Parse a JSON handoff envelope fail-closed, rejecting any embedded raw
    /// transcript keys (`chat_history`, `raw_transcript`, `transcript`, `messages`)
    /// before verifying deterministic replay integrity (#40).
    pub fn from_json_verified(raw: &str) -> std::result::Result<Self, HandoffVerificationError> {
        if raw.len() > MAX_HANDOFF_ENVELOPE_BYTES {
            return Err(HandoffVerificationError::Oversized {
                bytes: raw.len(),
                max_bytes: MAX_HANDOFF_ENVELOPE_BYTES,
            });
        }
        let val: serde_json::Value =
            serde_json::from_str(raw).map_err(|e| HandoffVerificationError::InvalidEnvelope {
                reason: format!("malformed handoff JSON: {e}"),
            })?;
        if let Some(obj) = val.as_object() {
            for forbidden in [
                "chat_history",
                "raw_transcript",
                "transcript",
                "messages",
                "conversation_history",
            ] {
                if obj.contains_key(forbidden) {
                    return Err(HandoffVerificationError::TranscriptBloatDenied {
                        reason: format!(
                            "forbidden raw transcript field `{forbidden}` present in decapod.handoff-envelope.v2"
                        ),
                    });
                }
            }
        }
        let envelope: Self = serde_json::from_value(val).map_err(|e| {
            let msg = e.to_string();
            if msg.contains("TRANSCRIPT_BLOAT_DENIED") {
                HandoffVerificationError::TranscriptBloatDenied { reason: msg }
            } else {
                HandoffVerificationError::InvalidEnvelope { reason: msg }
            }
        })?;
        envelope.verify_replay()?;
        Ok(envelope)
    }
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
        sdlc_observations: Vec::new(),
        tagged_stale_observations: Vec::new(),
    }
}

/// Reconcile bounded context renewal against live custody/revisions AND tag any
/// stale or unlinked `sdlc_observations` with `[STALE / ORIENTATION ONLY]` (#33, #40).
#[allow(clippy::too_many_arguments)]
pub fn reconcile_context_renewal_with_sdlc(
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
    repo_id: Option<&str>,
    sdlc_observations: &[SdlcObservationEntry],
    default_ttl_seconds: Option<u64>,
    evaluated_at: DateTime<Utc>,
) -> ContextRenewalSnapshot {
    let mut snapshot = reconcile_context_renewal(
        renewal_id,
        reason,
        custody_task_id,
        expected_base_sha,
        live_accepted_base_sha,
        recorded_head_sha,
        live_worktree_head_sha,
        path_scope,
        outstanding_criteria,
        verified_evidence_refs,
        skipped_completed_effects,
    );
    let (reconciled_obs, tagged_ids) = tag_stale_sdlc_observations(
        sdlc_observations,
        repo_id,
        snapshot.worktree_head_sha.as_deref(),
        "sha1",
        default_ttl_seconds,
        evaluated_at,
    );
    snapshot.sdlc_observations = reconciled_obs;
    snapshot.tagged_stale_observations = tagged_ids;
    snapshot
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
    /// Typed active dispatch target identity derived strictly from host/kernel state (#58).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_target: Option<DispatchTargetIdentity>,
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
    /// Bounded read-only Inquisition context capsule hydrated before inference (#40).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inquisition_capsule: Option<InquisitionContextCapsule>,
    /// Zero-transcript custody handoff envelopes (`decapod.handoff-envelope.v2`) emitted
    /// on blocked, failed, or interrupted transitions (#40).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handoff_envelopes: Vec<HandoffEnvelopeV2>,
    /// Exact-integer resource metering receipts bound to custody and revision (#42).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resource_meters: Vec<crate::governed_run::ResourceMeterReceipt>,
    /// Audit receipts for every repo-declared egress and PII/secret tool guard decision (#42).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_guard_audits: Vec<crate::tools::ToolGuardAuditReceipt>,
    /// Exact per-invocation tool effect attribution receipts bound to run/attempt/turn/scope (#48).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_effect_receipts: Vec<ToolEffectReceipt>,
    /// Resolved primary-orchestrator harness/model route & failover trail (#51).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestration_route: Option<crate::orchestration::ResolvedRoute>,
    /// Concise `ack -> (question) -> result` lifecycle projection (#51).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concise_lifecycle: Option<crate::orchestration::ConciseLifecycleResponse>,
    /// Usage/quota posture and steering recommendation (#51).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_posture: Option<crate::orchestration::UsageBudgetPosture>,
    /// Bounded non-authoritative portable session observation summary for Amnion/Darkmatter (#60).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_observation: Option<crate::session_observation::SessionObservationSummary>,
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

    /// Directory holding local-first bounded session observation journals (#60).
    pub fn session_observations_dir(&self) -> PathBuf {
        self.base_dir.join("session_observations")
    }

    /// Atomic persisted state path for a bounded [`crate::session_observation::SessionObservationReconciler`] (#60).
    pub fn session_observation_state_path(&self, namespace: &str) -> PathBuf {
        self.session_observations_dir()
            .join(format!("{}.state.json", sanitize_filename(namespace)))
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

    pub fn dispatch_receipts_dir(&self) -> PathBuf {
        self.base_dir.join("dispatch_receipts")
    }

    pub fn dispatch_receipt_path(&self, idempotency_key: &str) -> PathBuf {
        let mut hasher = Sha256::new();
        hasher.update(b"pincher.dispatch_receipt_key.v1|");
        hasher.update(idempotency_key.trim().as_bytes());
        let hash = format!("{:x}", hasher.finalize());
        self.dispatch_receipts_dir()
            .join(format!("{}.json", &hash[..24]))
    }

    /// Persist an independent dispatch receipt atomically so cold resume and
    /// interrupted-ack retries reconcile exactly-once dispatch without guessing.
    pub fn save_dispatch_receipt(&self, receipt: &DispatchReceipt) -> Result<()> {
        let dir = self.dispatch_receipts_dir();
        fs::create_dir_all(&dir)?;
        let path = self.dispatch_receipt_path(&receipt.idempotency_key);
        let tmp_path = path.with_extension("json.tmp");
        let body = serde_json::to_string_pretty(receipt)?;
        fs::write(&tmp_path, body)?;
        fs::rename(&tmp_path, &path)?;
        Ok(())
    }

    /// Load a previously persisted dispatch receipt by `idempotency_key`.
    pub fn load_dispatch_receipt(&self, idempotency_key: &str) -> Result<Option<DispatchReceipt>> {
        let path = self.dispatch_receipt_path(idempotency_key);
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let receipt: DispatchReceipt = serde_json::from_str(&raw)?;
        Ok(Some(receipt))
    }

    /// List all persisted dispatch receipts for independent verification/audit.
    pub fn list_dispatch_receipts(&self) -> Result<Vec<DispatchReceipt>> {
        let dir = self.dispatch_receipts_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut receipts = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json")
                && let Ok(raw) = fs::read_to_string(&path)
                && let Ok(rec) = serde_json::from_str::<DispatchReceipt>(&raw)
            {
                receipts.push(rec);
            }
        }
        receipts.sort_by_key(|r| r.dispatched_at);
        Ok(receipts)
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
        active_target: None,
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

// ---------------------------------------------------------------------------
// Concurrent Tool Action Identity, Uncertain Effect Reconciliation,
// Deterministic Event-Replay Reconstruction, Working-State Check Applicability,
// and Evidence-Directed Continuation Controls (#48)
// ---------------------------------------------------------------------------

/// Normalize a repository-relative path for deterministic overlap/scope checks (#48).
pub fn normalize_tool_scope_path(raw: &str) -> String {
    let replaced = raw.trim().replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for segment in replaced.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if let Some(last) = parts.last()
                && *last != ".."
            {
                parts.pop();
            } else {
                parts.push("..");
            }
        } else {
            parts.push(segment);
        }
    }
    parts.join("/")
}

/// True when two normalized repository-relative paths refer to the same file or
/// when one is a directory ancestor of the other (#48).
pub fn tool_scope_paths_overlap(a: &str, b: &str) -> bool {
    let na = normalize_tool_scope_path(a);
    let nb = normalize_tool_scope_path(b);
    if na.is_empty() || nb.is_empty() {
        return true;
    }
    if na == nb {
        return true;
    }
    let a_prefix = format!("{na}/");
    let b_prefix = format!("{nb}/");
    nb.starts_with(&a_prefix) || na.starts_with(&b_prefix)
}

/// Actual work scope bound to a tool invocation (#48).
///
/// Concurrent dispatch is allowed ONLY when scopes are provably disjoint —
/// distinct `tool_call_id`s alone NEVER prove concurrency safety.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolWorkScope {
    /// Strictly read-only inspection of a specific path or the whole worktree (`None`).
    ReadOnly {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// Mutating operation targeting a single normalized repository-relative file path.
    WritePath { path: String },
    /// Operation that accesses or mutates shared workspace, git index, or governance state.
    SharedWorkspace { label: String },
}

impl ToolWorkScope {
    /// True when two tool invocations cannot safely execute concurrently under kernel policy.
    pub fn conflicts_with(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::ReadOnly { .. }, Self::ReadOnly { .. }) => false,
            (Self::SharedWorkspace { .. }, _) | (_, Self::SharedWorkspace { .. }) => true,
            (Self::WritePath { path: a }, Self::WritePath { path: b }) => {
                tool_scope_paths_overlap(a, b)
            }
            (Self::WritePath { path: w }, Self::ReadOnly { path: Some(r) })
            | (Self::ReadOnly { path: Some(r) }, Self::WritePath { path: w }) => {
                tool_scope_paths_overlap(w, r)
            }
            // A whole-workspace read (list/search at root) overlaps any concurrent write.
            (Self::WritePath { .. }, Self::ReadOnly { path: None })
            | (Self::ReadOnly { path: None }, Self::WritePath { .. }) => true,
        }
    }

    pub fn is_mutating(&self) -> bool {
        !matches!(self, Self::ReadOnly { .. })
    }

    pub fn canonical_label(&self) -> String {
        match self {
            Self::ReadOnly { path: Some(p) } => format!("read:{}", normalize_tool_scope_path(p)),
            Self::ReadOnly { path: None } => "read:<workspace>".to_string(),
            Self::WritePath { path } => format!("write:{}", normalize_tool_scope_path(path)),
            Self::SharedWorkspace { label } => format!("shared:{label}"),
        }
    }
}

/// Action/result attribution binding a tool invocation to its exact run, attempt,
/// turn, tool call, unique invocation identity, actual work scope, and custody lease (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolActionIdentity {
    pub run_id: String,
    pub attempt: u32,
    pub turn_index: u32,
    pub tool_call_id: String,
    pub invocation_id: String,
    pub tool_name: String,
    pub work_scope: ToolWorkScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_lease_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub argument_digest: String,
}

/// Explicit permission dimension for a tool invocation — kept distinct from
/// attempted execution, actual effect, and observed outcome (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ToolPermissionState {
    Admitted {
        admission_digest: String,
    },
    Denied {
        code: String,
    },
    RevokedAfterDiscovery {
        code: String,
    },
    StaleLease {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bound_generation: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_generation: Option<u64>,
    },
}

/// Explicit actual-effect dimension for a tool invocation — kept distinct from
/// permission, attempted execution, and observed outcome (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ToolActualEffectState {
    None,
    Applied {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effect_receipt_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effect_sha256: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        witness_digest: Option<String>,
    },
    Uncertain {
        reason: String,
    },
    NotAppliedVerified,
}

/// Explicit observed-outcome classification for a tool invocation (#48).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcomeStatus {
    Applied,
    Partial,
    Unknown,
    Denied,
    Stale,
    CancelledPreEffect,
    CancelledPostEffect,
}

impl ToolOutcomeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Partial => "partial",
            Self::Unknown => "unknown",
            Self::Denied => "denied",
            Self::Stale => "stale",
            Self::CancelledPreEffect => "cancelled_pre_effect",
            Self::CancelledPostEffect => "cancelled_post_effect",
        }
    }

    pub fn is_ambiguous(self) -> bool {
        matches!(self, Self::Partial | Self::Unknown)
    }
}

fn default_tool_effect_receipt_schema_version() -> String {
    TOOL_EFFECT_RECEIPT_SCHEMA_VERSION.to_string()
}

/// Canonical per-invocation receipt preserving exact attribution across permission,
/// attempted execution, actual effect, and observed outcome (#48).
///
/// Never grants readiness (`grants_readiness == false` enforced fail-closed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolEffectReceipt {
    #[serde(default = "default_tool_effect_receipt_schema_version")]
    pub schema_version: String,
    pub identity: ToolActionIdentity,
    pub permission: ToolPermissionState,
    pub attempted: bool,
    pub actual_effect: ToolActualEffectState,
    pub observed_outcome: ToolOutcomeStatus,
    #[serde(default)]
    pub cached_replay: bool,
    #[serde(default)]
    pub fresh_proof: bool,
    #[serde(default)]
    pub rolled_back: bool,
    #[serde(default)]
    pub reconciliation_required: bool,
    #[serde(default)]
    pub blind_retry_authorized: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by_invocation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_invocation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    /// Tool effect receipts NEVER self-grant publication readiness.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

impl ToolEffectReceipt {
    /// Enforce secret-redaction and non-readiness invariants across all diagnostic fields.
    pub fn sanitize_with_secrets(&mut self, extra_secrets: &[&str]) {
        self.grants_readiness = false;
        if self.cached_replay {
            self.fresh_proof = false;
        }
        if matches!(self.actual_effect, ToolActualEffectState::Uncertain { .. })
            || self.observed_outcome.is_ambiguous()
        {
            self.reconciliation_required = true;
            self.blind_retry_authorized = false;
            self.rolled_back = false;
        }
        if let Some(ref diag) = self.diagnostic {
            self.diagnostic = Some(redact_secrets_with_extra(diag, extra_secrets));
        }
        if let ToolActualEffectState::Uncertain { ref mut reason } = self.actual_effect {
            *reason = redact_secrets_with_extra(reason, extra_secrets);
        }
    }
}

/// Deterministic fault-injectable tool delivery event consumed by both live
/// execution and offline event-replay reconstruction (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolDeliveryEvent {
    /// Tool invocation was evaluated by admission and (if admitted) dispatched.
    Dispatched {
        identity: ToolActionIdentity,
        permission: ToolPermissionState,
        attempted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supersedes_invocation_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diagnostic: Option<String>,
    },
    /// A tool execution reply arrived (possibly reordered, duplicated, partial,
    /// late from a previous turn, or carrying a stale lease generation).
    ResultObserved {
        run_id: String,
        attempt: u32,
        turn_index: u32,
        tool_call_id: String,
        invocation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_lease_generation: Option<u64>,
        outcome: ToolOutcomeStatus,
        actual_effect: ToolActualEffectState,
        #[serde(default)]
        cached_replay: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diagnostic: Option<String>,
    },
    /// A dispatched invocation lost its reply / acknowledgment in flight.
    ResultLost {
        invocation_id: String,
        reason: String,
    },
    /// Cooperative or host cancellation raced an in-flight tool invocation.
    Cancelled {
        invocation_id: String,
        after_effect: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        committed_effect: Option<ToolActualEffectState>,
        reason: String,
    },
    /// Authoritative reconciliation resolved an uncertain tool effect (possibly by
    /// a different resuming session with a newer lease generation).
    Reconciled {
        invocation_id: String,
        status: crate::governed_run::ReconciliationStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        observed_effect: Option<ToolActualEffectState>,
        reconciled_by_session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reconciled_lease_generation: Option<u64>,
    },
    /// An invocation was superseded/replaced by a newer reconciled invocation.
    Replaced {
        old_invocation_id: String,
        new_invocation_id: String,
        reason: String,
    },
}

/// Record of a rejected stale, duplicate-conflicting, late-turn, or replaced delivery (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectedToolDelivery {
    pub invocation_id: String,
    pub tool_call_id: String,
    pub code: String,
    pub status: ToolOutcomeStatus,
    pub reason: String,
}

/// Fail-closed retry authorization decision after checking uncertain effects (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ToolRetryDecision {
    /// Ambiguous or uncertain effect has not been reconciled; blind reissue is forbidden.
    BlockReconciliationRequired {
        invocation_id: String,
        code: String,
        reason: String,
    },
    /// Authoritative reconciliation confirmed the effect already landed; reuse exact receipt.
    ReuseVerifiedEffect {
        invocation_id: String,
        actual_effect: ToolActualEffectState,
        cached_replay: bool,
        fresh_proof: bool,
    },
    /// Authoritative reconciliation proved the effect did NOT apply and custody is current.
    AllowFreshAttempt {
        supersedes_invocation_id: String,
        next_attempt: u32,
    },
    /// Active lease or custody moved; fresh lease acquisition / reconciliation required.
    RejectStaleLease {
        invocation_id: String,
        code: String,
        reason: String,
    },
}

/// Canonical, deterministic snapshot of tool invocation state used to compare
/// live execution against offline event-replay reconstruction (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecutionLedgerSnapshot {
    pub run_id: String,
    pub active_attempt: u32,
    pub active_turn_index: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_lease_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_session_id: Option<String>,
    pub receipts: BTreeMap<String, ToolEffectReceipt>,
    pub rejected_deliveries: Vec<RejectedToolDelivery>,
    pub duplicate_deliveries_ignored: u64,
    pub unresolved_uncertain_invocations: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

/// Deterministic, order-tolerant reducer binding tool actions and results to
/// `(run_id, attempt, turn_index, tool_call_id, invocation_id, work_scope, lease_generation)` (#48).
#[derive(Debug, Clone)]
pub struct ToolExecutionLedger {
    run_id: String,
    active_attempt: u32,
    active_turn_index: u32,
    active_lease_generation: Option<u64>,
    active_session_id: Option<String>,
    receipts: BTreeMap<String, ToolEffectReceipt>,
    rejected_deliveries: Vec<RejectedToolDelivery>,
    duplicate_deliveries_ignored: u64,
}

impl ToolExecutionLedger {
    pub fn new(
        run_id: impl Into<String>,
        attempt: u32,
        turn_index: u32,
        lease_generation: Option<u64>,
        session_id: Option<String>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            active_attempt: attempt,
            active_turn_index: turn_index,
            active_lease_generation: lease_generation,
            active_session_id: session_id,
            receipts: BTreeMap::new(),
            rejected_deliveries: Vec::new(),
            duplicate_deliveries_ignored: 0,
        }
    }

    pub fn advance_turn(&mut self, next_turn_index: u32) {
        if next_turn_index > self.active_turn_index {
            self.active_turn_index = next_turn_index;
        }
    }

    pub fn advance_session_custody(
        &mut self,
        next_attempt: u32,
        next_lease_generation: Option<u64>,
        next_session_id: Option<String>,
    ) {
        if next_attempt >= self.active_attempt {
            self.active_attempt = next_attempt;
        }
        self.active_lease_generation = next_lease_generation;
        self.active_session_id = next_session_id;
    }

    pub fn receipt(&self, invocation_id: &str) -> Option<&ToolEffectReceipt> {
        self.receipts.get(invocation_id)
    }

    /// Apply a single [`ToolDeliveryEvent`] under strict attribution, lease fencing,
    /// replacement, deduplication, and synthetic-canary redaction rules (#48).
    pub fn apply_event(
        &mut self,
        event: &ToolDeliveryEvent,
        extra_secrets: &[&str],
    ) -> ToolOutcomeStatus {
        match event {
            ToolDeliveryEvent::Dispatched {
                identity,
                permission,
                attempted,
                supersedes_invocation_id,
                diagnostic,
            } => {
                if identity.run_id != self.run_id {
                    self.rejected_deliveries.push(RejectedToolDelivery {
                        invocation_id: identity.invocation_id.clone(),
                        tool_call_id: identity.tool_call_id.clone(),
                        code: "FOREIGN_RUN_DISPATCH".to_string(),
                        status: ToolOutcomeStatus::Stale,
                        reason: redact_secrets_with_extra(
                            &format!(
                                "FOREIGN_RUN_DISPATCH: dispatch run_id `{}` does not match ledger run `{}`",
                                identity.run_id, self.run_id
                            ),
                            extra_secrets,
                        ),
                    });
                    return ToolOutcomeStatus::Stale;
                }
                // Check lease staleness at dispatch time.
                if let (Some(active_gen), Some(bound_gen)) = (
                    self.active_lease_generation,
                    identity.bound_lease_generation,
                ) && bound_gen != active_gen
                {
                    let mut receipt = ToolEffectReceipt {
                        schema_version: TOOL_EFFECT_RECEIPT_SCHEMA_VERSION.to_string(),
                        identity: identity.clone(),
                        permission: ToolPermissionState::StaleLease {
                            bound_generation: Some(bound_gen),
                            observed_generation: Some(active_gen),
                        },
                        attempted: false,
                        actual_effect: ToolActualEffectState::None,
                        observed_outcome: ToolOutcomeStatus::Stale,
                        cached_replay: false,
                        fresh_proof: false,
                        rolled_back: false,
                        reconciliation_required: false,
                        blind_retry_authorized: false,
                        replaced_by_invocation_id: None,
                        supersedes_invocation_id: supersedes_invocation_id.clone(),
                        diagnostic: Some(format!(
                            "STALE_LEASE_GENERATION: invocation lease {bound_gen} != active lease {active_gen}"
                        )),
                        grants_readiness: false,
                    };
                    receipt.sanitize_with_secrets(extra_secrets);
                    self.insert_bounded_receipt(receipt);
                    return ToolOutcomeStatus::Stale;
                }

                let (outcome, actual_effect, reconciliation_required) = match permission {
                    ToolPermissionState::Denied { .. }
                    | ToolPermissionState::RevokedAfterDiscovery { .. } => (
                        ToolOutcomeStatus::Denied,
                        ToolActualEffectState::None,
                        false,
                    ),
                    ToolPermissionState::StaleLease { .. } => {
                        (ToolOutcomeStatus::Stale, ToolActualEffectState::None, false)
                    }
                    ToolPermissionState::Admitted { .. } => {
                        if *attempted {
                            (
                                ToolOutcomeStatus::Unknown,
                                ToolActualEffectState::Uncertain {
                                    reason: "invocation dispatched; result not yet observed"
                                        .to_string(),
                                },
                                true,
                            )
                        } else {
                            (
                                ToolOutcomeStatus::Denied,
                                ToolActualEffectState::None,
                                false,
                            )
                        }
                    }
                };
                let mut receipt = ToolEffectReceipt {
                    schema_version: TOOL_EFFECT_RECEIPT_SCHEMA_VERSION.to_string(),
                    identity: identity.clone(),
                    permission: permission.clone(),
                    attempted: *attempted
                        && matches!(permission, ToolPermissionState::Admitted { .. }),
                    actual_effect,
                    observed_outcome: outcome,
                    cached_replay: false,
                    fresh_proof: false,
                    rolled_back: false,
                    reconciliation_required,
                    blind_retry_authorized: false,
                    replaced_by_invocation_id: None,
                    supersedes_invocation_id: supersedes_invocation_id.clone(),
                    diagnostic: diagnostic.clone(),
                    grants_readiness: false,
                };
                receipt.sanitize_with_secrets(extra_secrets);
                self.insert_bounded_receipt(receipt);
                outcome
            }
            ToolDeliveryEvent::ResultObserved {
                run_id,
                attempt,
                turn_index,
                tool_call_id,
                invocation_id,
                observed_lease_generation,
                outcome,
                actual_effect,
                cached_replay,
                diagnostic,
            } => {
                // Reject foreign run or late previous-turn/attempt replies fail-closed!
                if run_id != &self.run_id {
                    self.rejected_deliveries.push(RejectedToolDelivery {
                        invocation_id: invocation_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        code: "FOREIGN_RUN_RESULT".to_string(),
                        status: ToolOutcomeStatus::Stale,
                        reason: redact_secrets_with_extra(
                            &format!(
                                "FOREIGN_RUN_RESULT: reply run_id `{run_id}` != active `{}`",
                                self.run_id
                            ),
                            extra_secrets,
                        ),
                    });
                    return ToolOutcomeStatus::Stale;
                }
                if *turn_index < self.active_turn_index || *attempt < self.active_attempt {
                    self.rejected_deliveries.push(RejectedToolDelivery {
                        invocation_id: invocation_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        code: "LATE_PREVIOUS_TURN_REPLY".to_string(),
                        status: ToolOutcomeStatus::Stale,
                        reason: redact_secrets_with_extra(
                            &format!(
                                "LATE_PREVIOUS_TURN_REPLY: reply (attempt={attempt}, turn={turn_index}) precedes active (attempt={}, turn={})",
                                self.active_attempt, self.active_turn_index
                            ),
                            extra_secrets,
                        ),
                    });
                    return ToolOutcomeStatus::Stale;
                }
                if let (Some(active_gen), Some(obs_gen)) =
                    (self.active_lease_generation, *observed_lease_generation)
                    && obs_gen != active_gen
                {
                    self.rejected_deliveries.push(RejectedToolDelivery {
                        invocation_id: invocation_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        code: "STALE_LEASE_GENERATION".to_string(),
                        status: ToolOutcomeStatus::Stale,
                        reason: redact_secrets_with_extra(
                            &format!(
                                "STALE_LEASE_GENERATION: reply lease {obs_gen} != active lease {active_gen}"
                            ),
                            extra_secrets,
                        ),
                    });
                    if let Some(existing) = self.receipts.get_mut(invocation_id)
                        && existing.observed_outcome.is_ambiguous()
                    {
                        existing.observed_outcome = ToolOutcomeStatus::Stale;
                        existing.reconciliation_required = true;
                        existing.blind_retry_authorized = false;
                        existing.diagnostic = Some(redact_secrets_with_extra(
                            &format!(
                                "STALE_LEASE_GENERATION: reply lease {obs_gen} != active lease {active_gen}"
                            ),
                            extra_secrets,
                        ));
                    }
                    return ToolOutcomeStatus::Stale;
                }

                let Some(existing) = self.receipts.get_mut(invocation_id) else {
                    self.rejected_deliveries.push(RejectedToolDelivery {
                        invocation_id: invocation_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        code: "UNATTRIBUTED_TOOL_RESULT".to_string(),
                        status: ToolOutcomeStatus::Stale,
                        reason: redact_secrets_with_extra(
                            &format!(
                                "UNATTRIBUTED_TOOL_RESULT: no dispatched invocation `{invocation_id}` for tool_call_id `{tool_call_id}`"
                            ),
                            extra_secrets,
                        ),
                    });
                    return ToolOutcomeStatus::Stale;
                };

                // Verify exact identity match on tool_call_id, turn, and attempt.
                if existing.identity.tool_call_id != *tool_call_id
                    || existing.identity.turn_index != *turn_index
                    || existing.identity.attempt != *attempt
                {
                    self.rejected_deliveries.push(RejectedToolDelivery {
                        invocation_id: invocation_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        code: "TOOL_ATTRIBUTION_MISMATCH".to_string(),
                        status: ToolOutcomeStatus::Stale,
                        reason: redact_secrets_with_extra(
                            "TOOL_ATTRIBUTION_MISMATCH: reply metadata did not match dispatched invocation identity",
                            extra_secrets,
                        ),
                    });
                    return ToolOutcomeStatus::Stale;
                }

                // Replaced/superseded invocations reject late replies as Stale.
                if let Some(ref replacement) = existing.replaced_by_invocation_id {
                    self.rejected_deliveries.push(RejectedToolDelivery {
                        invocation_id: invocation_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        code: "INVOCATION_REPLACED".to_string(),
                        status: ToolOutcomeStatus::Stale,
                        reason: redact_secrets_with_extra(
                            &format!(
                                "INVOCATION_REPLACED: invocation `{invocation_id}` was replaced by `{replacement}`"
                            ),
                            extra_secrets,
                        ),
                    });
                    return ToolOutcomeStatus::Stale;
                }

                // Settled invocations: exact duplicate is idempotent; conflicting payload is rejected!
                let already_settled = matches!(
                    existing.observed_outcome,
                    ToolOutcomeStatus::Applied
                        | ToolOutcomeStatus::Denied
                        | ToolOutcomeStatus::CancelledPreEffect
                        | ToolOutcomeStatus::CancelledPostEffect
                );
                if already_settled {
                    if existing.observed_outcome == *outcome
                        && existing.actual_effect == *actual_effect
                    {
                        self.duplicate_deliveries_ignored =
                            self.duplicate_deliveries_ignored.saturating_add(1);
                        return existing.observed_outcome;
                    }
                    self.rejected_deliveries.push(RejectedToolDelivery {
                        invocation_id: invocation_id.clone(),
                        tool_call_id: tool_call_id.clone(),
                        code: "TOOL_RESULT_CONFLICT".to_string(),
                        status: ToolOutcomeStatus::Stale,
                        reason: redact_secrets_with_extra(
                            &format!(
                                "TOOL_RESULT_CONFLICT: invocation `{invocation_id}` already settled as `{}`",
                                existing.observed_outcome.as_str()
                            ),
                            extra_secrets,
                        ),
                    });
                    return ToolOutcomeStatus::Stale;
                }

                // Update active unsettled invocation cleanly.
                existing.observed_outcome = *outcome;
                existing.actual_effect = actual_effect.clone();
                existing.cached_replay = *cached_replay;
                existing.fresh_proof = false; // Never self-granted by tool result observation.
                existing.rolled_back = false;
                existing.reconciliation_required = outcome.is_ambiguous()
                    || matches!(actual_effect, ToolActualEffectState::Uncertain { .. });
                existing.blind_retry_authorized = false;
                if let Some(diag) = diagnostic {
                    existing.diagnostic = Some(diag.clone());
                }
                existing.sanitize_with_secrets(extra_secrets);
                existing.observed_outcome
            }
            ToolDeliveryEvent::ResultLost {
                invocation_id,
                reason,
            } => {
                let Some(existing) = self.receipts.get_mut(invocation_id) else {
                    return ToolOutcomeStatus::Unknown;
                };
                if matches!(
                    existing.observed_outcome,
                    ToolOutcomeStatus::Applied | ToolOutcomeStatus::CancelledPostEffect
                ) {
                    // Never erase an already verified effect on a later lost-ack signal.
                    return existing.observed_outcome;
                }
                existing.observed_outcome = ToolOutcomeStatus::Unknown;
                existing.actual_effect = ToolActualEffectState::Uncertain {
                    reason: reason.clone(),
                };
                existing.reconciliation_required = true;
                existing.blind_retry_authorized = false;
                existing.rolled_back = false;
                existing.diagnostic = Some(reason.clone());
                existing.sanitize_with_secrets(extra_secrets);
                ToolOutcomeStatus::Unknown
            }
            ToolDeliveryEvent::Cancelled {
                invocation_id,
                after_effect,
                committed_effect,
                reason,
            } => {
                let Some(existing) = self.receipts.get_mut(invocation_id) else {
                    return ToolOutcomeStatus::CancelledPreEffect;
                };
                if *after_effect {
                    existing.observed_outcome = ToolOutcomeStatus::CancelledPostEffect;
                    if let Some(eff) = committed_effect {
                        existing.actual_effect = eff.clone();
                    }
                    existing.rolled_back = false;
                    existing.reconciliation_required = matches!(
                        existing.actual_effect,
                        ToolActualEffectState::Uncertain { .. }
                    );
                    existing.blind_retry_authorized = false;
                } else {
                    existing.observed_outcome = ToolOutcomeStatus::CancelledPreEffect;
                    existing.actual_effect = ToolActualEffectState::NotAppliedVerified;
                    existing.rolled_back = false;
                    existing.reconciliation_required = false;
                    existing.blind_retry_authorized = false;
                }
                existing.diagnostic = Some(reason.clone());
                existing.sanitize_with_secrets(extra_secrets);
                existing.observed_outcome
            }
            ToolDeliveryEvent::Reconciled {
                invocation_id,
                status,
                observed_effect,
                reconciled_by_session,
                reconciled_lease_generation,
            } => {
                let Some(existing) = self.receipts.get_mut(invocation_id) else {
                    return ToolOutcomeStatus::Unknown;
                };
                match status {
                    crate::governed_run::ReconciliationStatus::VerifiedApplied { .. } => {
                        if let Some(eff) = observed_effect {
                            existing.actual_effect = eff.clone();
                        }
                        if existing.observed_outcome != ToolOutcomeStatus::CancelledPostEffect {
                            existing.observed_outcome = ToolOutcomeStatus::Applied;
                        }
                        existing.reconciliation_required = false;
                        existing.blind_retry_authorized = false;
                        existing.rolled_back = false;
                        existing.diagnostic = Some(format!(
                            "reconciled verified_applied by session `{reconciled_by_session}` (lease={reconciled_lease_generation:?})"
                        ));
                    }
                    crate::governed_run::ReconciliationStatus::VerifiedNotApplied => {
                        existing.actual_effect = ToolActualEffectState::NotAppliedVerified;
                        existing.reconciliation_required = false;
                        existing.blind_retry_authorized = false;
                        existing.diagnostic = Some(format!(
                            "reconciled verified_not_applied by session `{reconciled_by_session}` (lease={reconciled_lease_generation:?})"
                        ));
                    }
                    crate::governed_run::ReconciliationStatus::StillUncertain { reason } => {
                        existing.actual_effect = ToolActualEffectState::Uncertain {
                            reason: reason.clone(),
                        };
                        existing.observed_outcome = ToolOutcomeStatus::Unknown;
                        existing.reconciliation_required = true;
                        existing.blind_retry_authorized = false;
                        existing.diagnostic = Some(reason.clone());
                    }
                    crate::governed_run::ReconciliationStatus::NotRequired => {
                        existing.reconciliation_required = false;
                    }
                }
                existing.sanitize_with_secrets(extra_secrets);
                existing.observed_outcome
            }
            ToolDeliveryEvent::Replaced {
                old_invocation_id,
                new_invocation_id,
                reason,
            } => {
                if let Some(old) = self.receipts.get_mut(old_invocation_id) {
                    old.replaced_by_invocation_id = Some(new_invocation_id.clone());
                    if old.observed_outcome.is_ambiguous() {
                        old.observed_outcome = ToolOutcomeStatus::Stale;
                    }
                    old.diagnostic = Some(reason.clone());
                    old.sanitize_with_secrets(extra_secrets);
                }
                ToolOutcomeStatus::Stale
            }
        }
    }

    /// Reconcile an ambiguous/uncertain invocation BEFORE authorizing any retry (#48).
    /// NEVER blindly reissues an invocation whose effect is `Uncertain` or `Partial`/`Unknown`.
    pub fn evaluate_retry_before_reissue(
        &self,
        invocation_id: &str,
        reconciliation: Option<&crate::governed_run::ReconciliationStatus>,
        current_lease_generation: Option<u64>,
    ) -> ToolRetryDecision {
        let Some(receipt) = self.receipts.get(invocation_id) else {
            return ToolRetryDecision::BlockReconciliationRequired {
                invocation_id: invocation_id.to_string(),
                code: "UNKNOWN_INVOCATION_RECONCILIATION_REQUIRED".to_string(),
                reason: format!(
                    "invocation `{invocation_id}` is unknown; reconcile repository state before retrying"
                ),
            };
        };

        if let (Some(active_gen), Some(curr_gen)) =
            (self.active_lease_generation, current_lease_generation)
            && curr_gen != active_gen
        {
            return ToolRetryDecision::RejectStaleLease {
                invocation_id: invocation_id.to_string(),
                code: "STALE_LEASE_GENERATION".to_string(),
                reason: format!(
                    "STALE_LEASE_GENERATION: caller lease {curr_gen} does not match active lease {active_gen}"
                ),
            };
        }

        if let ToolActualEffectState::Applied { .. } = &receipt.actual_effect {
            return ToolRetryDecision::ReuseVerifiedEffect {
                invocation_id: invocation_id.to_string(),
                actual_effect: receipt.actual_effect.clone(),
                cached_replay: true,
                fresh_proof: false,
            };
        }

        if receipt.reconciliation_required
            || receipt.observed_outcome.is_ambiguous()
            || matches!(
                receipt.actual_effect,
                ToolActualEffectState::Uncertain { .. }
            )
        {
            match reconciliation {
                Some(crate::governed_run::ReconciliationStatus::VerifiedApplied { .. }) => {
                    return ToolRetryDecision::ReuseVerifiedEffect {
                        invocation_id: invocation_id.to_string(),
                        actual_effect: receipt.actual_effect.clone(),
                        cached_replay: true,
                        fresh_proof: false,
                    };
                }
                Some(crate::governed_run::ReconciliationStatus::VerifiedNotApplied) => {
                    return ToolRetryDecision::AllowFreshAttempt {
                        supersedes_invocation_id: invocation_id.to_string(),
                        next_attempt: receipt.identity.attempt.saturating_add(1),
                    };
                }
                Some(crate::governed_run::ReconciliationStatus::StillUncertain { reason }) => {
                    return ToolRetryDecision::BlockReconciliationRequired {
                        invocation_id: invocation_id.to_string(),
                        code: "RECONCILIATION_REQUIRED_BEFORE_RETRY".to_string(),
                        reason: format!(
                            "RECONCILIATION_REQUIRED_BEFORE_RETRY: effect remains uncertain ({reason}); blind retry refused"
                        ),
                    };
                }
                Some(crate::governed_run::ReconciliationStatus::NotRequired) | None => {
                    return ToolRetryDecision::BlockReconciliationRequired {
                        invocation_id: invocation_id.to_string(),
                        code: "RECONCILIATION_REQUIRED_BEFORE_RETRY".to_string(),
                        reason: format!(
                            "RECONCILIATION_REQUIRED_BEFORE_RETRY: invocation `{invocation_id}` has `{}` outcome; reconcile actual effect before retrying",
                            receipt.observed_outcome.as_str()
                        ),
                    };
                }
            }
        }

        if matches!(
            receipt.actual_effect,
            ToolActualEffectState::NotAppliedVerified
        ) {
            return ToolRetryDecision::AllowFreshAttempt {
                supersedes_invocation_id: invocation_id.to_string(),
                next_attempt: receipt.identity.attempt.saturating_add(1),
            };
        }

        ToolRetryDecision::BlockReconciliationRequired {
            invocation_id: invocation_id.to_string(),
            code: "RECONCILIATION_REQUIRED_BEFORE_RETRY".to_string(),
            reason: format!(
                "invocation `{invocation_id}` cannot be blindly reissued from status `{}`",
                receipt.observed_outcome.as_str()
            ),
        }
    }

    pub fn snapshot(&self) -> ToolExecutionLedgerSnapshot {
        let unresolved_uncertain_invocations = self
            .receipts
            .iter()
            .filter(|(_, r)| {
                r.reconciliation_required
                    || r.observed_outcome.is_ambiguous()
                    || matches!(r.actual_effect, ToolActualEffectState::Uncertain { .. })
            })
            .map(|(id, _)| id.clone())
            .collect();
        ToolExecutionLedgerSnapshot {
            run_id: self.run_id.clone(),
            active_attempt: self.active_attempt,
            active_turn_index: self.active_turn_index,
            active_lease_generation: self.active_lease_generation,
            active_session_id: self.active_session_id.clone(),
            receipts: self.receipts.clone(),
            rejected_deliveries: self.rejected_deliveries.clone(),
            duplicate_deliveries_ignored: self.duplicate_deliveries_ignored,
            unresolved_uncertain_invocations,
            grants_readiness: false,
        }
    }

    fn insert_bounded_receipt(&mut self, receipt: ToolEffectReceipt) {
        if self.receipts.len() >= MAX_TOOL_LEDGER_RECEIPTS
            && !self.receipts.contains_key(&receipt.identity.invocation_id)
            && let Some(oldest_key) = self.receipts.keys().next().cloned()
        {
            self.receipts.remove(&oldest_key);
        }
        self.receipts
            .insert(receipt.identity.invocation_id.clone(), receipt);
    }
}

/// Reconstruct deterministic tool execution state purely from persisted/streamed
/// `pincher.host.v1` [`HostEvent`] logs without prior session credentials or raw chat
/// transcripts (#48).
pub fn reconstruct_tool_ledger_from_events(
    events: &[HostEvent],
    extra_secrets: &[&str],
) -> ToolExecutionLedgerSnapshot {
    let run_id = events.first().map(|e| e.run_id.clone()).unwrap_or_default();
    let initial_session = events.iter().find_map(|e| e.decapod_session_id.clone());
    let mut ledger = ToolExecutionLedger::new(run_id, 1, 0, None, initial_session);

    for ev in events {
        if let Some(turn_idx) = ev.payload.get("active_turn_index").and_then(|v| v.as_u64()) {
            ledger.advance_turn(u32::try_from(turn_idx).unwrap_or(u32::MAX));
        }
        if let Some(lease_gen) = ev
            .payload
            .get("active_lease_generation")
            .and_then(|v| v.as_u64())
        {
            let attempt = ev
                .payload
                .get("active_attempt")
                .and_then(|v| v.as_u64())
                .map_or(ledger.active_attempt, |a| {
                    u32::try_from(a).unwrap_or(u32::MAX)
                });
            let session = ev
                .payload
                .get("active_session_id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| ev.decapod_session_id.clone());
            ledger.advance_session_custody(attempt, Some(lease_gen), session);
        }
        if let Some(delivery_val) = ev.payload.get("tool_delivery_event")
            && let Ok(delivery) = serde_json::from_value::<ToolDeliveryEvent>(delivery_val.clone())
        {
            ledger.apply_event(&delivery, extra_secrets);
            continue;
        }
        if let Some(receipt_val) = ev.payload.get("tool_effect_receipt")
            && let Ok(mut receipt) =
                serde_json::from_value::<ToolEffectReceipt>(receipt_val.clone())
        {
            if receipt.identity.turn_index > ledger.active_turn_index {
                ledger.advance_turn(receipt.identity.turn_index);
            }
            if receipt.identity.attempt >= ledger.active_attempt
                && receipt.identity.bound_lease_generation.is_some()
            {
                ledger.advance_session_custody(
                    receipt.identity.attempt,
                    receipt.identity.bound_lease_generation,
                    receipt.identity.session_id.clone(),
                );
            }
            receipt.sanitize_with_secrets(extra_secrets);
            ledger.insert_bounded_receipt(receipt);
        }
    }

    ledger.snapshot()
}

/// Snapshot of a repository worktree's working state including staged, unstaged,
/// and untracked modifications even while `HEAD` remains unchanged (#48 / Decapod #2526).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingStateSnapshot {
    pub head_sha: String,
    pub working_tree_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoped_inputs_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relevant_paths: Vec<String>,
    pub working_state_generation: u64,
    pub dirty: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub staged_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unstaged_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub untracked_paths: Vec<String>,
}

/// Compute a deterministic [`WorkingStateSnapshot`] over a Git worktree covering
/// `HEAD`, staged index bytes, unstaged working-tree bytes, and untracked files (#48).
pub fn compute_working_state_snapshot(
    worktree_root: &Path,
    relevant_paths: &[String],
    working_state_generation: u64,
) -> Result<WorkingStateSnapshot> {
    let head_out = Command::new("git")
        .current_dir(worktree_root)
        .args(["rev-parse", "HEAD"])
        .output()
        .with_context(|| {
            format!(
                "failed to run git rev-parse HEAD in {}",
                worktree_root.display()
            )
        })?;
    if !head_out.status.success() {
        anyhow::bail!(
            "git rev-parse HEAD failed in {}: {}",
            worktree_root.display(),
            String::from_utf8_lossy(&head_out.stderr).trim()
        );
    }
    let head_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();

    let status_out = Command::new("git")
        .current_dir(worktree_root)
        .args(["status", "--porcelain=v1", "-uall", "-z"])
        .output()
        .with_context(|| format!("failed to run git status in {}", worktree_root.display()))?;
    if !status_out.status.success() {
        anyhow::bail!(
            "git status failed in {}: {}",
            worktree_root.display(),
            String::from_utf8_lossy(&status_out.stderr).trim()
        );
    }

    let mut staged_paths = Vec::new();
    let mut unstaged_paths = Vec::new();
    let mut untracked_paths = Vec::new();
    let mut changed_paths = BTreeSet::new();

    let mut iter = status_out.stdout.split(|b| *b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0] as char;
        let y = entry[1] as char;
        let raw_path = String::from_utf8_lossy(&entry[3..]).to_string();
        if matches!(x, 'R' | 'C') {
            let _ = iter.next();
        }
        let norm = normalize_tool_scope_path(&raw_path);
        if norm.is_empty() {
            continue;
        }
        if x == '?' && y == '?' {
            untracked_paths.push(norm.clone());
        } else {
            if x != ' ' {
                staged_paths.push(norm.clone());
            }
            if y != ' ' {
                unstaged_paths.push(norm.clone());
            }
        }
        changed_paths.insert(norm);
    }
    staged_paths.sort();
    staged_paths.dedup();
    unstaged_paths.sort();
    unstaged_paths.dedup();
    untracked_paths.sort();
    untracked_paths.dedup();

    let hash_path_state = |hasher: &mut Sha256, rel: &str| {
        hasher.update(b"path:");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0index:");
        let idx_out = Command::new("git")
            .current_dir(worktree_root)
            .args(["show", &format!(":{rel}")])
            .output();
        match idx_out {
            Ok(out) if out.status.success() => {
                hasher.update(b"present:");
                hasher.update(&out.stdout);
            }
            _ => hasher.update(b"absent"),
        }
        hasher.update(b"\0work:");
        let full = worktree_root.join(rel);
        match fs::read(&full) {
            Ok(bytes) => {
                hasher.update(b"present:");
                hasher.update(&bytes);
            }
            Err(_) => hasher.update(b"absent"),
        }
        hasher.update(b"\0");
    };

    let mut tree_hasher = Sha256::new();
    tree_hasher.update(b"head:");
    tree_hasher.update(head_sha.as_bytes());
    tree_hasher.update(b"\0");
    for rel in &changed_paths {
        hash_path_state(&mut tree_hasher, rel);
    }
    let working_tree_digest = format!("sha256:{:x}", tree_hasher.finalize());

    let mut norm_relevant: Vec<String> = relevant_paths
        .iter()
        .map(|p| normalize_tool_scope_path(p))
        .filter(|p| !p.is_empty())
        .collect();
    norm_relevant.sort();
    norm_relevant.dedup();

    let scoped_inputs_digest = if norm_relevant.is_empty() {
        None
    } else {
        let mut scoped_hasher = Sha256::new();
        scoped_hasher.update(b"head:");
        scoped_hasher.update(head_sha.as_bytes());
        scoped_hasher.update(b"\0");
        let mut scoped_targets = BTreeSet::new();
        for rp in &norm_relevant {
            scoped_targets.insert(rp.clone());
            for cp in &changed_paths {
                if tool_scope_paths_overlap(rp, cp) {
                    scoped_targets.insert(cp.clone());
                }
            }
        }
        for rel in &scoped_targets {
            hash_path_state(&mut scoped_hasher, rel);
        }
        Some(format!("sha256:{:x}", scoped_hasher.finalize()))
    };

    Ok(WorkingStateSnapshot {
        head_sha,
        working_tree_digest,
        scoped_inputs_digest,
        relevant_paths: norm_relevant,
        working_state_generation,
        dirty: !changed_paths.is_empty(),
        staged_paths,
        unstaged_paths,
        untracked_paths,
    })
}

/// Applicability classification of a previously observed check against current working state (#48 / Decapod #2526).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckApplicabilityStatus {
    /// Exact working state, generation, requirement, custody, and complete coverage match.
    Applicable,
    /// Unrelated out-of-scope file changed; declared scoped inputs and requirement are unchanged.
    ApplicableScopedOnly,
    /// Relevant staged, unstaged, or untracked edit changed working state (even with unchanged HEAD).
    StaleWorkingStateChanged,
    /// Working state was edited and restored (`A -> B -> A`), advancing generation past observation.
    StaleIntermediateMutation,
    /// Check requirement, test dependency, or oracle definition changed.
    StaleRequirementChanged,
    /// Observation was partial, stale, unsupported, or unknown coverage.
    InsufficientCoverage,
    /// Wrong scope, late previous-attempt evidence, or revoked/expired custody.
    StaleCustodyOrScope,
}

impl CheckApplicabilityStatus {
    pub fn satisfies_current_check(self) -> bool {
        matches!(self, Self::Applicable | Self::ApplicableScopedOnly)
    }
}

/// Independently observed check evidence bound to exact working state, requirement,
/// invocation/attempt identity, custody lease, and coverage (#48 / #33 / Decapod #2526).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckEvidenceRecord {
    pub assessment: IndependentAssessment,
    pub observed_state: WorkingStateSnapshot,
    pub requirement_digest: String,
    pub coverage: ObservationCoverageStatus,
    pub invocation_id: String,
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_lease_generation: Option<u64>,
    pub execution_identity: String,
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

/// Fail-closed applicability evaluation of a [`CheckEvidenceRecord`] against current working state (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckApplicabilityVerdict {
    pub assessment_id: String,
    pub status: CheckApplicabilityStatus,
    pub satisfies_current_obligation: bool,
    pub historical_fact_preserved: bool,
    pub reason: String,
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

/// Evaluate whether a previously observed check receipt remains applicable to the
/// current working state without invalidating or rewriting historical evidence (#48 / Decapod #2526).
pub fn evaluate_check_applicability(
    record: &CheckEvidenceRecord,
    current_state: &WorkingStateSnapshot,
    current_requirement_digest: &str,
    expected_scope: &[String],
    current_lease_generation: Option<u64>,
    custody_active: bool,
    expected_min_attempt: Option<u32>,
) -> CheckApplicabilityVerdict {
    let assessment_id = record.assessment.assessment_id.clone();

    if !custody_active {
        return CheckApplicabilityVerdict {
            assessment_id,
            status: CheckApplicabilityStatus::StaleCustodyOrScope,
            satisfies_current_obligation: false,
            historical_fact_preserved: true,
            reason: "CHECK_CUSTODY_REVOKED_OR_EXPIRED: custody is not active; old check cannot grant current credit".to_string(),
            grants_readiness: false,
        };
    }

    if let (Some(curr_gen), Some(bound_gen)) =
        (current_lease_generation, record.bound_lease_generation)
        && bound_gen != curr_gen
    {
        return CheckApplicabilityVerdict {
            assessment_id,
            status: CheckApplicabilityStatus::StaleCustodyOrScope,
            satisfies_current_obligation: false,
            historical_fact_preserved: true,
            reason: format!(
                "CHECK_STALE_LEASE: observed under lease generation {bound_gen} != current {curr_gen}"
            ),
            grants_readiness: false,
        };
    }

    if let Some(min_attempt) = expected_min_attempt
        && record.attempt < min_attempt
    {
        return CheckApplicabilityVerdict {
            assessment_id,
            status: CheckApplicabilityStatus::StaleCustodyOrScope,
            satisfies_current_obligation: false,
            historical_fact_preserved: true,
            reason: format!(
                "CHECK_LATE_PREVIOUS_ATTEMPT: evidence attempt {} precedes active attempt {min_attempt}",
                record.attempt
            ),
            grants_readiness: false,
        };
    }

    if !expected_scope.is_empty() {
        let norm_expected: BTreeSet<String> = expected_scope
            .iter()
            .map(|p| normalize_tool_scope_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        let norm_observed: BTreeSet<String> = record
            .observed_state
            .relevant_paths
            .iter()
            .map(|p| normalize_tool_scope_path(p))
            .filter(|p| !p.is_empty())
            .collect();
        if !norm_expected.is_subset(&norm_observed) {
            return CheckApplicabilityVerdict {
                assessment_id,
                status: CheckApplicabilityStatus::StaleCustodyOrScope,
                satisfies_current_obligation: false,
                historical_fact_preserved: true,
                reason:
                    "CHECK_SCOPE_MISMATCH: observed check scope does not cover required work scope"
                        .to_string(),
                grants_readiness: false,
            };
        }
    }

    if record.coverage != ObservationCoverageStatus::Complete {
        return CheckApplicabilityVerdict {
            assessment_id,
            status: CheckApplicabilityStatus::InsufficientCoverage,
            satisfies_current_obligation: false,
            historical_fact_preserved: true,
            reason: format!(
                "CHECK_COVERAGE_INCOMPLETE: observation coverage `{:?}` cannot satisfy current obligation",
                record.coverage
            ),
            grants_readiness: false,
        };
    }

    if !record.assessment.result.eq_ignore_ascii_case("passed") {
        return CheckApplicabilityVerdict {
            assessment_id,
            status: CheckApplicabilityStatus::InsufficientCoverage,
            satisfies_current_obligation: false,
            historical_fact_preserved: true,
            reason: format!(
                "CHECK_NOT_PASSED: observed check result `{}` does not establish completion",
                record.assessment.result
            ),
            grants_readiness: false,
        };
    }

    if record.requirement_digest.trim().is_empty()
        || current_requirement_digest.trim().is_empty()
        || record.requirement_digest != current_requirement_digest
    {
        return CheckApplicabilityVerdict {
            assessment_id,
            status: CheckApplicabilityStatus::StaleRequirementChanged,
            satisfies_current_obligation: false,
            historical_fact_preserved: true,
            reason: "CHECK_REQUIREMENT_CHANGED: check requirement, test dependency, or oracle digest changed".to_string(),
            grants_readiness: false,
        };
    }

    if !record
        .observed_state
        .head_sha
        .eq_ignore_ascii_case(&current_state.head_sha)
    {
        return CheckApplicabilityVerdict {
            assessment_id,
            status: CheckApplicabilityStatus::StaleWorkingStateChanged,
            satisfies_current_obligation: false,
            historical_fact_preserved: true,
            reason: format!(
                "CHECK_HEAD_MOVED: observed HEAD `{}` != current HEAD `{}`",
                record.observed_state.head_sha, current_state.head_sha
            ),
            grants_readiness: false,
        };
    }

    // Check scoped vs whole-tree working-state digest changes (even when HEAD is unchanged!).
    let whole_tree_matches =
        record.observed_state.working_tree_digest == current_state.working_tree_digest;
    let scoped_matches = match (
        record.observed_state.scoped_inputs_digest.as_deref(),
        current_state.scoped_inputs_digest.as_deref(),
    ) {
        (Some(obs), Some(curr)) => obs == curr,
        _ => false,
    };

    if !whole_tree_matches {
        if scoped_matches && !record.observed_state.relevant_paths.is_empty() {
            return CheckApplicabilityVerdict {
                assessment_id,
                status: CheckApplicabilityStatus::ApplicableScopedOnly,
                satisfies_current_obligation: true,
                historical_fact_preserved: true,
                reason: "Unrelated out-of-scope workspace files changed; declared relevant inputs and requirement remain unchanged (does not grant whole-repo readiness)".to_string(),
                grants_readiness: false,
            };
        }
        return CheckApplicabilityVerdict {
            assessment_id,
            status: CheckApplicabilityStatus::StaleWorkingStateChanged,
            satisfies_current_obligation: false,
            historical_fact_preserved: true,
            reason: "CHECK_WORKING_STATE_CHANGED: relevant staged/unstaged/untracked edit changed working state while HEAD remained unchanged".to_string(),
            grants_readiness: false,
        };
    }

    // Detect changed-and-restored state (A -> B -> A): bytes returned, but an intermediate
    // mutation advanced working_state_generation past the observed state!
    if current_state.working_state_generation != record.observed_state.working_state_generation {
        return CheckApplicabilityVerdict {
            assessment_id,
            status: CheckApplicabilityStatus::StaleIntermediateMutation,
            satisfies_current_obligation: false,
            historical_fact_preserved: true,
            reason: format!(
                "CHECK_INTERMEDIATE_MUTATION: working_state_generation moved from {} to {} (changed-and-restored state requires fresh verification)",
                record.observed_state.working_state_generation,
                current_state.working_state_generation
            ),
            grants_readiness: false,
        };
    }

    CheckApplicabilityVerdict {
        assessment_id,
        status: CheckApplicabilityStatus::Applicable,
        satisfies_current_obligation: true,
        historical_fact_preserved: true,
        reason: "Observed check matches current working state, generation, requirement, and custody (still requires Decapod validation for publication readiness)".to_string(),
        grants_readiness: false,
    }
}

/// Evidence-directed continuation disposition combining #33/#42/#48 receipts without
/// mistaking investigation or raw tool counts for completion or failure (#48).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContinuationDisposition {
    /// Legitimate read-only investigation or repeat check without edits — neither
    /// completion nor failure.
    ContinueInvestigation,
    /// Relevant working-state or requirement change invalidated prior check applicability.
    ReverifyRequired,
    /// Lost acknowledgment, timeout, or partial effect requires reconciliation before retry.
    ReconcileUncertainEffect,
    /// Bounded retry budget exhausted with zero new evidence.
    HaltBoundedNoProgress,
    /// Custody expired/revoked, lease stale, or action denied.
    FailClosedStaleOrDenied,
    /// Local check evidence is applicable to current state; Decapod validation proof still required.
    ReadyRequiresDecapodProof,
}

/// Inputs to [`evaluate_evidence_continuation`] reusing existing #33/#42/#48 structures (#48).
#[derive(Debug, Clone)]
pub struct EvidenceContinuationInput<'a> {
    pub check_verdict: Option<&'a CheckApplicabilityVerdict>,
    pub progress_delta: ProgressDeltaKind,
    pub tool_receipts: &'a [ToolEffectReceipt],
    pub resource_meter: Option<&'a crate::governed_run::ResourceMeterReceipt>,
    pub unchanged_retry_count: u32,
    pub max_unchanged_retries: u32,
    pub has_edits_this_turn: bool,
    pub is_repeat_check_or_investigation: bool,
}

/// Explicit continuation control decision preserving non-readiness and rejecting
/// progress claims derived from raw tool invocation counts alone (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceContinuationDecision {
    pub disposition: ContinuationDisposition,
    pub progress_claimed: bool,
    pub completion_granted: bool,
    pub failure_declared: bool,
    pub observed_tool_invocations: Option<u64>,
    pub reason: String,
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

/// Evaluate evidence-directed continuation control strictly from observed applicability,
/// reconciled effects, and genuine progress deltas — NEVER claiming progress from raw
/// tool counts alone and NEVER mistaking investigation/repeat checks for completion or failure (#48).
pub fn evaluate_evidence_continuation(
    input: &EvidenceContinuationInput<'_>,
) -> EvidenceContinuationDecision {
    let observed_tool_invocations = input.resource_meter.and_then(|m| match m.tool_invocations {
        crate::governed_run::MeteredValue::Observed { value } => Some(value),
        _ => None,
    });

    // Progress is NEVER inferred from raw tool invocation counts alone!
    let progress_claimed = !matches!(
        input.progress_delta,
        ProgressDeltaKind::NoProgressUnchangedRetry
    );

    // 1. Any unresolved uncertain/partial/lost-ack tool effect MUST reconcile first.
    if let Some(uncertain) = input.tool_receipts.iter().find(|r| {
        r.reconciliation_required
            || r.observed_outcome.is_ambiguous()
            || matches!(r.actual_effect, ToolActualEffectState::Uncertain { .. })
    }) {
        return EvidenceContinuationDecision {
            disposition: ContinuationDisposition::ReconcileUncertainEffect,
            progress_claimed,
            completion_granted: false,
            failure_declared: false,
            observed_tool_invocations,
            reason: format!(
                "RECONCILIATION_REQUIRED: invocation `{}` has `{}` outcome; reconcile actual effect before retrying",
                uncertain.identity.invocation_id,
                uncertain.observed_outcome.as_str()
            ),
            grants_readiness: false,
        };
    }

    // 2. Stale lease, revoked custody, or wrong scope fails closed immediately.
    if let Some(stale) = input.tool_receipts.iter().find(|r| {
        matches!(
            r.permission,
            ToolPermissionState::StaleLease { .. }
                | ToolPermissionState::RevokedAfterDiscovery { .. }
        ) || r.observed_outcome == ToolOutcomeStatus::Stale
    }) {
        return EvidenceContinuationDecision {
            disposition: ContinuationDisposition::FailClosedStaleOrDenied,
            progress_claimed,
            completion_granted: false,
            failure_declared: true,
            observed_tool_invocations,
            reason: format!(
                "FAIL_CLOSED_STALE_OR_REVOKED: invocation `{}` failed custody/grant freshness (`{}`)",
                stale.identity.invocation_id,
                stale.observed_outcome.as_str()
            ),
            grants_readiness: false,
        };
    }

    if let Some(verdict) = input.check_verdict {
        match verdict.status {
            CheckApplicabilityStatus::StaleCustodyOrScope => {
                return EvidenceContinuationDecision {
                    disposition: ContinuationDisposition::FailClosedStaleOrDenied,
                    progress_claimed,
                    completion_granted: false,
                    failure_declared: true,
                    observed_tool_invocations,
                    reason: verdict.reason.clone(),
                    grants_readiness: false,
                };
            }
            CheckApplicabilityStatus::StaleWorkingStateChanged
            | CheckApplicabilityStatus::StaleIntermediateMutation
            | CheckApplicabilityStatus::StaleRequirementChanged
            | CheckApplicabilityStatus::InsufficientCoverage => {
                return EvidenceContinuationDecision {
                    disposition: ContinuationDisposition::ReverifyRequired,
                    progress_claimed,
                    completion_granted: false,
                    failure_declared: false,
                    observed_tool_invocations,
                    reason: verdict.reason.clone(),
                    grants_readiness: false,
                };
            }
            CheckApplicabilityStatus::Applicable
            | CheckApplicabilityStatus::ApplicableScopedOnly => {
                if !input.is_repeat_check_or_investigation {
                    return EvidenceContinuationDecision {
                        disposition: ContinuationDisposition::ReadyRequiresDecapodProof,
                        progress_claimed,
                        completion_granted: false,
                        failure_declared: false,
                        observed_tool_invocations,
                        reason: verdict.reason.clone(),
                        grants_readiness: false,
                    };
                }
            }
        }
    }

    // 3. Repeat checks and legitimate read-only investigation without edits MUST NOT
    //    be mistaken for completion OR failure!
    if input.is_repeat_check_or_investigation && !input.has_edits_this_turn {
        return EvidenceContinuationDecision {
            disposition: ContinuationDisposition::ContinueInvestigation,
            progress_claimed,
            completion_granted: false,
            failure_declared: false,
            observed_tool_invocations,
            reason: "Repeat check or read-only investigation without edits continues cleanly; neither completion nor failure is declared (tool counts alone do not establish progress)".to_string(),
            grants_readiness: false,
        };
    }

    // 4. Genuine unchanged retry loop past bounded threshold stops cleanly.
    if !progress_claimed && input.unchanged_retry_count >= input.max_unchanged_retries.max(1) {
        return EvidenceContinuationDecision {
            disposition: ContinuationDisposition::HaltBoundedNoProgress,
            progress_claimed: false,
            completion_granted: false,
            failure_declared: true,
            observed_tool_invocations,
            reason: format!(
                "RUN_NO_PROGRESS: {} consecutive unchanged retries with zero verified facts, closed criteria, or new blockers",
                input.unchanged_retry_count
            ),
            grants_readiness: false,
        };
    }

    EvidenceContinuationDecision {
        disposition: ContinuationDisposition::ContinueInvestigation,
        progress_claimed,
        completion_granted: false,
        failure_declared: false,
        observed_tool_invocations,
        reason: "Continuing bounded governed work; no completion granted without Decapod proof"
            .to_string(),
        grants_readiness: false,
    }
}

// ===========================================================================
// Active Dispatch Target Identity, Composition Binding & Independent Receipts (#58)
// ===========================================================================

/// Explicit binding state distinguishing currently selected target from actual
/// bound execution, idle, unresolved, stale, and unknown states (#58).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchTargetState {
    /// Operator/host currently has a target selected for composition (not yet executing).
    SelectedTarget,
    /// Bound to an active/persisted governed run and its real execution target.
    BoundExecution,
    /// Terminal or idle state with no active execution currently bound.
    Idle,
    /// Target is ambiguous or not yet resolved (e.g. multi-repo estate scope).
    Unresolved,
    /// Selection or execution binding drifted from live host state (e.g. tab/worktree
    /// switch, model/harness change, missing/retired worktree, or stale freshness).
    Stale,
    /// Typed host state is unavailable or incomplete; never guessed from tool calls.
    #[default]
    Unknown,
}

impl DispatchTargetState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SelectedTarget => "selected_target",
            Self::BoundExecution => "bound_execution",
            Self::Idle => "idle",
            Self::Unresolved => "unresolved",
            Self::Stale => "stale",
            Self::Unknown => "unknown",
        }
    }

    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::SelectedTarget => "selected",
            Self::BoundExecution => "bound",
            Self::Idle => "idle",
            Self::Unresolved => "unresolved",
            Self::Stale => "stale",
            Self::Unknown => "unknown",
        }
    }
}

/// Typed, unmistakable active dispatch target identity derived strictly from
/// host/kernel state outside the transcript (`pincher.dispatch_target.v1`, `#58`).
///
/// Invariants:
/// - Never guesses `worktree_path` / cwd from tool invocations or transcript text.
/// - Disambiguates two repositories with identical basenames, relative paths,
///   product names, and task titles via canonical `repo_fingerprint` + `repo_identity`.
/// - Distinguishes `SelectedTarget` from `BoundExecution`, `Idle`, `Unresolved`,
///   `Stale`, and `Unknown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchTargetIdentity {
    pub schema_version: String,
    pub binding_state: DispatchTargetState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_repo_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_unit_id: Option<String>,
    pub effective_scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_mode: Option<RequestMode>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path_scope: Vec<String>,
    pub binding_fingerprint: String,
    pub compact_label: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale_reasons: Vec<String>,
}

impl DispatchTargetIdentity {
    /// Compute canonical disambiguated `(repo_identity, repo_fingerprint)` from a
    /// repository path and optional `product_name`.
    ///
    /// Two repositories with identical basenames, relative paths, or product names
    /// always yield distinct `repo_fingerprint` and `repo_identity` values because
    /// the fingerprint hashes the canonical absolute path.
    pub fn canonical_repo_identity(
        repo_path: &Path,
        product_name: Option<&str>,
    ) -> (String, String) {
        let canonical = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let fp = repo_cache_hash(&canonical);
        let label = product_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| read_repo_product_name(&canonical))
            .or_else(|| {
                canonical
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "repo".to_string());
        let short_fp = &fp[..fp.len().min(8)];
        (format!("{label}@{short_fp}"), fp)
    }

    /// Derive a typed `DispatchTargetIdentity` from a `RunSummary` and optional
    /// `ResolvedRoute`. Never guesses `worktree_path` from tool invocations.
    pub fn from_run_summary(
        summary: &RunSummary,
        resolved_route: Option<&crate::orchestration::ResolvedRoute>,
        live_worktree_exists: Option<bool>,
    ) -> Self {
        let mut stale_reasons = Vec::new();
        let canonical_repo = if summary.repo_path.trim().is_empty() {
            None
        } else {
            let p = Path::new(&summary.repo_path);
            Some(
                fs::canonicalize(p)
                    .unwrap_or_else(|_| p.to_path_buf())
                    .to_string_lossy()
                    .to_string(),
            )
        };
        let (repo_identity, repo_fingerprint) = match canonical_repo.as_deref() {
            Some(p) => {
                let (id, fp) = Self::canonical_repo_identity(Path::new(p), None);
                (Some(id), Some(fp))
            }
            None => (None, None),
        };

        let harness = resolved_route
            .map(|r| r.selected.harness.clone())
            .or_else(|| {
                summary.inference_binding.as_ref().map(|b| {
                    crate::orchestration::CanonicalHarness::parse(&b.provider)
                        .map(|h| h.as_str().to_string())
                        .unwrap_or_else(|| b.provider.trim().to_ascii_lowercase())
                })
            });
        let model = resolved_route
            .map(|r| r.selected.model.clone())
            .or_else(|| summary.inference_binding.as_ref().map(|b| b.model.clone()));

        let effective_scope = format_effective_scope(summary.request_mode, &summary.path_scope);

        if live_worktree_exists == Some(false) {
            stale_reasons.push("bound worktree path no longer exists on disk".to_string());
        }
        if summary.freshness == HostFreshness::Stale {
            stale_reasons.push("host observation freshness is stale".to_string());
        }
        if summary.freshness == HostFreshness::Unavailable {
            stale_reasons.push("repository or host observation is unavailable".to_string());
        }

        let binding_state =
            if canonical_repo.is_none() || summary.freshness == HostFreshness::Unavailable {
                DispatchTargetState::Unknown
            } else if !stale_reasons.is_empty() {
                DispatchTargetState::Stale
            } else {
                match summary.state {
                    HostRunState::Created
                    | HostRunState::Active
                    | HostRunState::AwaitingApproval
                    | HostRunState::Verifying
                    | HostRunState::Interrupted => DispatchTargetState::BoundExecution,
                    HostRunState::Ready
                    | HostRunState::Failed
                    | HostRunState::Blocked
                    | HostRunState::HandedOff => DispatchTargetState::Idle,
                }
            };

        let mut target = Self {
            schema_version: DISPATCH_TARGET_SCHEMA_VERSION.to_string(),
            binding_state,
            repo_identity,
            repo_fingerprint,
            canonical_repo_path: canonical_repo,
            worktree_path: summary.worktree_path.clone(),
            branch: summary.branch.clone(),
            agent_id: (!summary.agent_id.trim().is_empty()).then(|| summary.agent_id.clone()),
            harness,
            model,
            todo_id: summary.todo_id.clone(),
            run_id: Some(summary.run_id.clone()),
            work_unit_id: summary.work_unit_id.clone(),
            effective_scope,
            request_mode: Some(summary.request_mode),
            path_scope: summary.path_scope.clone(),
            binding_fingerprint: String::new(),
            compact_label: String::new(),
            stale_reasons,
        };
        target.recompute_derived();
        target
    }

    /// Derive a typed `DispatchTargetIdentity` from a `RunDetail`.
    pub fn from_run_detail(
        detail: &RunDetail,
        live_worktree_exists: Option<bool>,
        live_route: Option<&crate::orchestration::ResolvedRoute>,
    ) -> Self {
        let route = live_route.or(detail.orchestration_route.as_ref());
        Self::from_run_summary(&detail.summary, route, live_worktree_exists)
    }

    /// Construct a `SelectedTarget` identity for host/TUI composition before
    /// execution is bound.
    #[allow(clippy::too_many_arguments)]
    pub fn selected(
        repo_path: &Path,
        product_name: Option<&str>,
        worktree_path: Option<String>,
        branch: Option<String>,
        agent_id: Option<String>,
        harness: Option<String>,
        model: Option<String>,
        todo_id: Option<String>,
        run_id: Option<String>,
        request_mode: RequestMode,
        path_scope: Vec<String>,
    ) -> Self {
        let canonical = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let (repo_identity, repo_fingerprint) =
            Self::canonical_repo_identity(&canonical, product_name);
        let effective_scope = format_effective_scope(request_mode, &path_scope);
        let mut target = Self {
            schema_version: DISPATCH_TARGET_SCHEMA_VERSION.to_string(),
            binding_state: DispatchTargetState::SelectedTarget,
            repo_identity: Some(repo_identity),
            repo_fingerprint: Some(repo_fingerprint),
            canonical_repo_path: Some(canonical.to_string_lossy().to_string()),
            worktree_path,
            branch,
            agent_id,
            harness: harness.map(|h| h.trim().to_ascii_lowercase()),
            model: model.map(|m| m.trim().to_string()),
            todo_id: todo_id.clone(),
            run_id,
            work_unit_id: todo_id.map(|t| format!("wu_{t}")),
            effective_scope,
            request_mode: Some(request_mode),
            path_scope,
            binding_fingerprint: String::new(),
            compact_label: String::new(),
            stale_reasons: Vec::new(),
        };
        target.recompute_derived();
        target
    }

    /// Construct an explicit `Unresolved` target (e.g. ambiguous estate scope).
    pub fn unresolved(effective_scope: impl Into<String>, reason: impl Into<String>) -> Self {
        let mut target = Self {
            schema_version: DISPATCH_TARGET_SCHEMA_VERSION.to_string(),
            binding_state: DispatchTargetState::Unresolved,
            repo_identity: None,
            repo_fingerprint: None,
            canonical_repo_path: None,
            worktree_path: None,
            branch: None,
            agent_id: None,
            harness: None,
            model: None,
            todo_id: None,
            run_id: None,
            work_unit_id: None,
            effective_scope: effective_scope.into(),
            request_mode: None,
            path_scope: Vec::new(),
            binding_fingerprint: String::new(),
            compact_label: String::new(),
            stale_reasons: vec![reason.into()],
        };
        target.recompute_derived();
        target
    }

    /// Construct an explicit `Unknown` target when typed host state is missing.
    pub fn unknown(reason: impl Into<String>) -> Self {
        let mut target = Self {
            schema_version: DISPATCH_TARGET_SCHEMA_VERSION.to_string(),
            binding_state: DispatchTargetState::Unknown,
            repo_identity: None,
            repo_fingerprint: None,
            canonical_repo_path: None,
            worktree_path: None,
            branch: None,
            agent_id: None,
            harness: None,
            model: None,
            todo_id: None,
            run_id: None,
            work_unit_id: None,
            effective_scope: "unknown".to_string(),
            request_mode: None,
            path_scope: Vec::new(),
            binding_fingerprint: String::new(),
            compact_label: String::new(),
            stale_reasons: vec![reason.into()],
        };
        target.recompute_derived();
        target
    }

    /// Transition a target to `Stale` with an explicit drift reason.
    pub fn mark_stale(&mut self, reason: impl Into<String>) {
        self.binding_state = DispatchTargetState::Stale;
        let reason_str = reason.into();
        if !self.stale_reasons.contains(&reason_str) {
            self.stale_reasons.push(reason_str);
        }
        self.recompute_derived();
    }

    /// Recompute deterministic `binding_fingerprint` and `compact_label`.
    pub fn recompute_derived(&mut self) {
        self.binding_fingerprint = self.compute_binding_fingerprint();
        self.compact_label = self.format_compact_label();
    }

    /// Deterministic SHA-256 hex digest over all canonical target coordinates.
    pub fn compute_binding_fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"pincher.dispatch_target_fp.v1|");
        for field in [
            self.repo_fingerprint.as_deref().unwrap_or(""),
            self.canonical_repo_path.as_deref().unwrap_or(""),
            self.worktree_path.as_deref().unwrap_or(""),
            self.agent_id.as_deref().unwrap_or(""),
            self.harness.as_deref().unwrap_or(""),
            self.model.as_deref().unwrap_or(""),
            self.todo_id.as_deref().unwrap_or(""),
            self.run_id.as_deref().unwrap_or(""),
            self.effective_scope.as_str(),
        ] {
            hasher.update(field.as_bytes());
            hasher.update(b"|");
        }
        format!("{:x}", hasher.finalize())
    }

    /// Compact, single-line human-readable header for outside-the-transcript host/TUI chrome.
    pub fn format_compact_label(&self) -> String {
        let tag = self.binding_state.short_tag();
        let actor = match (
            self.harness.as_deref(),
            self.model.as_deref(),
            self.agent_id.as_deref(),
        ) {
            (Some(h), Some(m), Some(a)) => format!("{h}/{m} ({a})"),
            (Some(h), Some(m), None) => format!("{h}/{m}"),
            (None, Some(m), Some(a)) => format!("{m} ({a})"),
            (None, None, Some(a)) => a.to_string(),
            _ => "agent:unknown".to_string(),
        };
        let repo = self.repo_identity.as_deref().unwrap_or("repo:unresolved");
        let wt = match self.worktree_path.as_deref() {
            Some(p) => {
                let leaf = Path::new(p)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(p);
                format!("wt:{leaf}")
            }
            None => "wt:unbound".to_string(),
        };
        let mut task_parts = Vec::new();
        if let Some(ref todo) = self.todo_id {
            task_parts.push(format!("todo:{todo}"));
        }
        if let Some(ref run) = self.run_id {
            task_parts.push(format!("run:{run}"));
        }
        let task_str = if task_parts.is_empty() {
            "task:none".to_string()
        } else {
            task_parts.join(" ")
        };
        format!(
            "[{tag}] {actor} | {repo} | {wt} | {task_str} | {}",
            self.effective_scope
        )
    }
}

fn read_repo_product_name(repo_root: &Path) -> Option<String> {
    let config_path = repo_root.join(".decapod").join("config.toml");
    let raw = fs::read_to_string(config_path).ok()?;
    let parsed = raw.parse::<toml::Value>().ok()?;
    parsed
        .get("repo")
        .and_then(toml::Value::as_table)
        .and_then(|t| t.get("product_name"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn format_effective_scope(mode: RequestMode, path_scope: &[String]) -> String {
    if path_scope.is_empty() {
        mode.as_str().to_string()
    } else {
        let preview: Vec<&str> = path_scope.iter().take(3).map(String::as_str).collect();
        let suffix = if path_scope.len() > 3 { ",..." } else { "" };
        format!("{}[{}{}]", mode.as_str(), preview.join(","), suffix)
    }
}

/// Composition target binding attached to prompt dispatch requests so switching
/// tabs/worktrees while composing can NEVER silently retarget a prompt (#58).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CompositionTargetBinding {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_repo_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_repo_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_repo_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_todo_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_binding_fingerprint: Option<String>,
    /// When `true` and a configured failover route (`resolved_route.failed_over`)
    /// is active for the same repo/worktree/agent/task, harness/model failover is
    /// permitted without rejecting the composition binding. Defaults to `false`
    /// so explicit harness/model pins catch unintended silent switches.
    #[serde(default)]
    pub allow_fallback_route: bool,
}

/// Typed fail-closed rejection returned when a prompt's composition binding does
/// not match the actual dispatch target (#58).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetBindingMismatch {
    pub code: String,
    pub message: String,
    pub mismatched_fields: Vec<String>,
    pub draft_preserved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    pub actual_target: DispatchTargetIdentity,
}

impl CompositionTargetBinding {
    /// Capture an exact composition binding from a displayed `DispatchTargetIdentity`.
    pub fn from_target(
        target: &DispatchTargetIdentity,
        draft_id: Option<String>,
        allow_fallback_route: bool,
    ) -> Self {
        Self {
            draft_id,
            expected_repo_identity: target.repo_identity.clone(),
            expected_repo_fingerprint: target.repo_fingerprint.clone(),
            expected_repo_path: target.canonical_repo_path.clone(),
            expected_worktree_path: target.worktree_path.clone(),
            expected_agent_id: target.agent_id.clone(),
            expected_harness: target.harness.clone(),
            expected_model: target.model.clone(),
            expected_todo_id: target.todo_id.clone(),
            expected_run_id: target.run_id.clone(),
            expected_binding_fingerprint: (!allow_fallback_route
                && !target.binding_fingerprint.is_empty())
            .then(|| target.binding_fingerprint.clone()),
            allow_fallback_route,
        }
    }

    /// Verify that `actual` matches every expected field in this binding.
    /// Fails closed on stale/unknown/unresolved targets or any field mismatch,
    /// preserving the draft (`draft_preserved = true`).
    #[allow(clippy::result_large_err)]
    pub fn verify_against(
        &self,
        actual: &DispatchTargetIdentity,
        fallback_applied: bool,
    ) -> std::result::Result<(), TargetBindingMismatch> {
        let mut mismatched = Vec::new();

        if matches!(
            actual.binding_state,
            DispatchTargetState::Stale
                | DispatchTargetState::Unknown
                | DispatchTargetState::Unresolved
        ) {
            mismatched.push(format!("binding_state:{}", actual.binding_state.as_str()));
            return Err(TargetBindingMismatch {
                code: "STALE_TARGET_BINDING".to_string(),
                message: format!(
                    "composition target is {} ({}); draft preserved without dispatching",
                    actual.binding_state.as_str(),
                    actual.stale_reasons.join("; ")
                ),
                mismatched_fields: mismatched,
                draft_preserved: true,
                draft_id: self.draft_id.clone(),
                actual_target: actual.clone(),
            });
        }

        if let Some(ref exp) = self.expected_repo_fingerprint
            && actual.repo_fingerprint.as_deref() != Some(exp.as_str())
        {
            mismatched.push("repo_fingerprint".to_string());
        }
        if let Some(ref exp) = self.expected_repo_identity
            && actual.repo_identity.as_deref() != Some(exp.as_str())
        {
            mismatched.push("repo_identity".to_string());
        }
        if let Some(ref exp) = self.expected_repo_path {
            let exp_canon = fs::canonicalize(Path::new(exp))
                .unwrap_or_else(|_| PathBuf::from(exp))
                .to_string_lossy()
                .to_string();
            let act_canon = actual.canonical_repo_path.as_deref().map(|p| {
                fs::canonicalize(Path::new(p))
                    .unwrap_or_else(|_| PathBuf::from(p))
                    .to_string_lossy()
                    .to_string()
            });
            if act_canon.as_deref() != Some(exp_canon.as_str()) {
                mismatched.push("canonical_repo_path".to_string());
            }
        }
        if let Some(ref exp) = self.expected_worktree_path {
            let exp_canon = fs::canonicalize(Path::new(exp))
                .unwrap_or_else(|_| PathBuf::from(exp))
                .to_string_lossy()
                .to_string();
            let act_canon = actual.worktree_path.as_deref().map(|p| {
                fs::canonicalize(Path::new(p))
                    .unwrap_or_else(|_| PathBuf::from(p))
                    .to_string_lossy()
                    .to_string()
            });
            if act_canon.as_deref() != Some(exp_canon.as_str()) {
                mismatched.push("worktree_path".to_string());
            }
        }
        if let Some(ref exp) = self.expected_agent_id
            && actual.agent_id.as_deref() != Some(exp.as_str())
        {
            mismatched.push("agent_id".to_string());
        }
        let permit_route_failover = self.allow_fallback_route && fallback_applied;
        if !permit_route_failover {
            if let Some(ref exp) = self.expected_harness
                && actual
                    .harness
                    .as_deref()
                    .map(|h| !h.eq_ignore_ascii_case(exp))
                    .unwrap_or(true)
            {
                mismatched.push("harness".to_string());
            }
            if let Some(ref exp) = self.expected_model
                && actual.model.as_deref() != Some(exp.as_str())
            {
                mismatched.push("model".to_string());
            }
        }
        if let Some(ref exp) = self.expected_todo_id
            && actual.todo_id.as_deref() != Some(exp.as_str())
        {
            mismatched.push("todo_id".to_string());
        }
        if let Some(ref exp) = self.expected_run_id
            && actual.run_id.as_deref() != Some(exp.as_str())
        {
            mismatched.push("run_id".to_string());
        }
        if !permit_route_failover
            && let Some(ref exp) = self.expected_binding_fingerprint
            && actual.binding_fingerprint != *exp
        {
            mismatched.push("binding_fingerprint".to_string());
        }

        if mismatched.is_empty() {
            Ok(())
        } else {
            Err(TargetBindingMismatch {
                code: "TARGET_BINDING_MISMATCH".to_string(),
                message: format!(
                    "composition target binding mismatch on [{}]; prompt was NOT silently retargeted and draft is preserved",
                    mismatched.join(", ")
                ),
                mismatched_fields: mismatched,
                draft_preserved: true,
                draft_id: self.draft_id.clone(),
                actual_target: actual.clone(),
            })
        }
    }
}

/// Preserved prompt draft bound to its intended dispatch target (#58).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositionDraft {
    pub draft_id: String,
    pub text: String,
    pub bound_target: DispatchTargetIdentity,
    pub updated_at: DateTime<Utc>,
}

/// Host/TUI composition session state keeping `selected_target`,
/// `bound_execution`, and per-draft target bindings strictly distinct (#58).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositionSessionState {
    pub selected_target: DispatchTargetIdentity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_execution: Option<DispatchTargetIdentity>,
    #[serde(default)]
    pub drafts: BTreeMap<String, CompositionDraft>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_redirect_from: Option<DispatchTargetIdentity>,
}

impl CompositionSessionState {
    pub fn new(selected_target: DispatchTargetIdentity) -> Self {
        Self {
            selected_target,
            bound_execution: None,
            drafts: BTreeMap::new(),
            pending_redirect_from: None,
        }
    }

    /// Begin or update a draft bound to the current `selected_target`.
    /// Existing drafts retain their original `bound_target` even if the user
    /// later switches tabs/worktrees.
    pub fn upsert_draft(
        &mut self,
        draft_id: impl Into<String>,
        text: impl Into<String>,
    ) -> &CompositionDraft {
        let id = draft_id.into();
        let text = text.into();
        let now = Utc::now();
        let selected = self.selected_target.clone();
        self.drafts
            .entry(id.clone())
            .and_modify(|d| {
                d.text = text.clone();
                d.updated_at = now;
            })
            .or_insert_with(|| CompositionDraft {
                draft_id: id.clone(),
                text,
                bound_target: selected,
                updated_at: now,
            });
        self.drafts.get(&id).expect("draft inserted")
    }

    /// Switch the currently selected tab/worktree without silently retargeting
    /// any in-progress draft or overwriting `bound_execution`.
    pub fn switch_selected_target(&mut self, next_target: DispatchTargetIdentity) {
        self.pending_redirect_from = Some(self.selected_target.clone());
        self.selected_target = next_target;
    }

    /// Cancel a pending tab/worktree redirect, restoring the previous
    /// `selected_target` and keeping all drafts intact.
    pub fn cancel_redirect(&mut self) -> bool {
        if let Some(prev) = self.pending_redirect_from.take() {
            self.selected_target = prev;
            true
        } else {
            false
        }
    }

    /// Build a `CompositionTargetBinding` for `draft_id` pinned to its original
    /// `bound_target` (never silently retargeted to a switched tab).
    pub fn binding_for_draft(
        &self,
        draft_id: &str,
        allow_fallback_route: bool,
    ) -> Option<CompositionTargetBinding> {
        self.drafts.get(draft_id).map(|d| {
            CompositionTargetBinding::from_target(
                &d.bound_target,
                Some(d.draft_id.clone()),
                allow_fallback_route,
            )
        })
    }

    /// Prepare dispatch for `draft_id`: verifies the draft's `bound_target`
    /// matches the current `selected_target` so switching tabs while composing
    /// cannot silently send the prompt to the wrong target. Preserves the draft
    /// on mismatch.
    #[allow(clippy::result_large_err)]
    pub fn prepare_dispatch(
        &self,
        draft_id: &str,
        allow_fallback_route: bool,
    ) -> std::result::Result<(String, CompositionTargetBinding), TargetBindingMismatch> {
        let Some(draft) = self.drafts.get(draft_id) else {
            return Err(TargetBindingMismatch {
                code: "DRAFT_NOT_FOUND".to_string(),
                message: format!("draft `{draft_id}` not found"),
                mismatched_fields: vec!["draft_id".to_string()],
                draft_preserved: false,
                draft_id: Some(draft_id.to_string()),
                actual_target: self.selected_target.clone(),
            });
        };
        let binding = CompositionTargetBinding::from_target(
            &draft.bound_target,
            Some(draft.draft_id.clone()),
            allow_fallback_route,
        );
        binding.verify_against(&self.selected_target, false)?;
        Ok((draft.text.clone(), binding))
    }

    /// Record an acknowledged bound execution and clear the dispatched draft.
    pub fn confirm_dispatched(&mut self, receipt: &DispatchReceipt) {
        self.bound_execution = Some(receipt.target.clone());
        self.pending_redirect_from = None;
        if let Some(ref draft_id) = receipt.draft_id {
            self.drafts.remove(draft_id);
        }
    }
}

/// Only immutable references to the selected design cross the replay boundary.
/// A receipt identifies submitted work. It does not attest that a check passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignReferences {
    pub proposal_sha256: String,
    pub requirements_sha256: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignDispatch {
    pub references: DesignReferences,
    pub expected_base: String,
    pub path_scope: Vec<String>,
    pub intent_sha256: String,
    pub requested_todo_id: Option<String>,
}

impl DesignDispatch {
    pub fn bind(
        references: DesignReferences,
        expected_base: &str,
        paths: &[String],
        intent: &str,
        todo: Option<String>,
    ) -> Option<Self> {
        fn digest(s: &str) -> bool {
            s.len() == 64
                && s.bytes()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        }
        let checks = &references.requirements_sha256;
        if !digest(&references.proposal_sha256)
            || checks.is_empty()
            || checks.len() > 64
            || checks.iter().any(|v| !digest(v))
            || checks.iter().collect::<BTreeSet<_>>().len() != checks.len()
            || !(expected_base.len() == 40 || expected_base.len() == 64)
            || !expected_base.bytes().all(|c| c.is_ascii_hexdigit())
            || paths.is_empty()
            || paths.len() > 128
            || paths.iter().any(|p| p.trim().is_empty() || p.len() > 1024)
        {
            return None;
        }
        Some(Self {
            references,
            expected_base: expected_base.to_owned(),
            path_scope: paths.to_vec(),
            intent_sha256: format!("{:x}", Sha256::digest(intent.as_bytes())),
            requested_todo_id: todo,
        })
    }
}

/// Independent persisted dispatch receipt proving which exact target received a
/// prompt dispatch (`pincher.dispatch_receipt.v1`, `#58`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchReceipt {
    pub schema_version: String,
    pub receipt_id: String,
    pub correlation_id: String,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_id: Option<String>,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub todo_id: Option<String>,
    pub target: DispatchTargetIdentity,
    pub dispatched_at: DateTime<Utc>,
    pub acknowledged: bool,
    pub replayed: bool,
    pub fallback_applied: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design: Option<DesignDispatch>,
    pub receipt_sha256: String,
}

impl DispatchReceipt {
    #[allow(clippy::too_many_arguments)]
    pub fn new_verified(
        correlation_id: String,
        idempotency_key: String,
        draft_id: Option<String>,
        run_id: String,
        todo_id: Option<String>,
        target: DispatchTargetIdentity,
        acknowledged: bool,
        replayed: bool,
        fallback_applied: bool,
    ) -> Self {
        let receipt_id = format!("drcpt_{}", ulid::Ulid::new().to_string().to_lowercase());
        let mut receipt = Self {
            schema_version: DISPATCH_RECEIPT_SCHEMA_VERSION.to_string(),
            receipt_id,
            correlation_id,
            idempotency_key,
            draft_id,
            run_id,
            todo_id,
            target,
            dispatched_at: Utc::now(),
            acknowledged,
            replayed,
            fallback_applied,
            design: None,
            receipt_sha256: String::new(),
        };
        receipt.receipt_sha256 = receipt.compute_receipt_sha256();
        receipt
    }

    pub fn compute_receipt_sha256(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"pincher.dispatch_receipt.v1|");
        for field in [
            self.schema_version.as_str(),
            self.receipt_id.as_str(),
            self.correlation_id.as_str(),
            self.idempotency_key.as_str(),
            self.draft_id.as_deref().unwrap_or(""),
            self.run_id.as_str(),
            self.todo_id.as_deref().unwrap_or(""),
            self.target.binding_fingerprint.as_str(),
            self.target.repo_fingerprint.as_deref().unwrap_or(""),
            self.target.canonical_repo_path.as_deref().unwrap_or(""),
            self.target.worktree_path.as_deref().unwrap_or(""),
            self.target.agent_id.as_deref().unwrap_or(""),
            self.target.harness.as_deref().unwrap_or(""),
            self.target.model.as_deref().unwrap_or(""),
        ] {
            hasher.update(field.as_bytes());
            hasher.update(b"|");
        }
        if let Some(design) = &self.design {
            hasher.update(b"design.v1|");
            hasher.update(serde_json::to_vec(design).expect("serializable design fields"));
        }
        format!("{:x}", hasher.finalize())
    }

    pub fn verify_integrity(&self) -> bool {
        self.schema_version == DISPATCH_RECEIPT_SCHEMA_VERSION
            && self.receipt_sha256 == self.compute_receipt_sha256()
            && self.target.binding_fingerprint == self.target.compute_binding_fingerprint()
    }

    /// Assert that a displayed `DispatchTargetIdentity` matches this
    /// independently observed dispatch receipt across all canonical coordinates.
    pub fn matches_displayed_target(&self, displayed: &DispatchTargetIdentity) -> bool {
        self.verify_integrity()
            && self.target.repo_fingerprint == displayed.repo_fingerprint
            && self.target.canonical_repo_path == displayed.canonical_repo_path
            && self.target.worktree_path == displayed.worktree_path
            && self.target.agent_id == displayed.agent_id
            && self.target.harness == displayed.harness
            && self.target.model == displayed.model
            && self.target.todo_id == displayed.todo_id
            && self.target.run_id == displayed.run_id
            && self.target.effective_scope == displayed.effective_scope
            && self.target.binding_fingerprint == displayed.binding_fingerprint
    }
}
