//! Governed incident-remediation profile (`pincher.remediation-run.v1`) and
//! tri-mode confined delivery action executors (`decapod.delivery-policy.v1`,
//! `decapod.delivery-action-receipt.v1`) (#41).
//!
//! Guardrails:
//! - Tri-mode delivery policy defaults fail-closed to
//!   [`DeliveryExecutionMode::ObserveOnly`] (`DELIVERY_EXECUTION_DISABLED`).
//! - Governed delivery execution requires commit-anchored, unexpired
//!   `decapod validate` proof, explicit `action.admit` digest, `INV-ZERO-PLAINTEXT-SECRETS`
//!   compliance (`decapod.secret.ref.v1` locators only), and independent
//!   post-action readback before emitting `proof.verified`.
//! - Incident remediation runs strictly over [`GovernedRunEngine`] with Wave 1
//!   [`InquisitionContextCapsule`] hydration, exact-integer [`ResourceBudgetCap`]
//!   metering, bounded counterexample reproduction, deterministic rollback plans
//!   (`self_approved == false`), and closed-loop postmortem artifacts — NEVER
//!   self-approving rollbacks or completion.

use crate::governed_run::{
    DecapodControlPlane, EventSink, GovernedRunEngine, MAX_BOUNDED_RETRY_ATTEMPTS, ProviderTurn,
    ResourceBudgetCap, ResourceMeterAccumulator, ResourceMeterReceipt, RunOutcome, RunRequest,
    RunState,
};
use crate::host_contract::{
    HANDOFF_ENVELOPE_V2_SCHEMA_VERSION, HandoffEnvelopeV2, HostEvent, HostFreshness,
    HostSourceType, InquisitionContextCapsule, RejectedHypothesisRecord,
    deserialize_non_readiness_flag, event_types, redact_secrets,
};
use crate::plugin_admission::PluginAdmissionOutcome;
use crate::tools::{
    AdmittedPluginInvocation, DataGovernancePolicy, EXTENSION_EXECUTION_RECEIPT_SCHEMA_VERSION,
    ExtensionExecutionReceipt, ExtensionObservationCoverage, ExtensionRpcResponse,
    ExtensionSidecarError, LocalExtensionSidecarRunner, SecretRefLocator, SensitivityClass,
    scan_and_redact_sensitive_data,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Canonical schema version for tri-mode delivery execution policy (#41).
pub const DELIVERY_POLICY_SCHEMA_VERSION: &str = "decapod.delivery-policy.v1";

/// Canonical schema version for tamper-evident delivery action receipts (#41).
pub const DELIVERY_ACTION_RECEIPT_SCHEMA_VERSION: &str = "decapod.delivery-action-receipt.v1";

/// Canonical schema version for governed incident-remediation runs (#41).
pub const REMEDIATION_RUN_SCHEMA_VERSION: &str = "pincher.remediation-run.v1";

/// Canonical schema version for postmortem institutional lesson proposals (#41).
pub const INSTITUTIONAL_LESSON_SCHEMA_VERSION: &str = "decapod.institutional-lesson.v1";

/// Default maximum allowed age (in seconds) for commit-anchored `decapod validate`
/// proof used to authorize a delivery action (1 hour).
pub const DEFAULT_DELIVERY_VALIDATION_MAX_AGE_SECS: u64 = 3_600;

// ---------------------------------------------------------------------------
// Tri-Mode Delivery Policy & Narrow Confined Action Executors (#41)
// ---------------------------------------------------------------------------

/// Tri-mode delivery execution policy (#41). Defaults fail-closed to [`Self::ObserveOnly`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryExecutionMode {
    #[default]
    ObserveOnly,
    OperatorGovernedExecute,
    AutonomousHookDelivery,
}

impl DeliveryExecutionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ObserveOnly => "observe_only",
            Self::OperatorGovernedExecute => "operator_governed_execute",
            Self::AutonomousHookDelivery => "autonomous_hook_delivery",
        }
    }

    fn parse(raw: &str) -> Result<Self, DeliveryActionError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "observe_only" | "observe-only" | "observe" => Ok(Self::ObserveOnly),
            "operator_governed_execute" | "operator-governed-execute" => {
                Ok(Self::OperatorGovernedExecute)
            }
            "autonomous_hook_delivery" | "autonomous-hook-delivery" => {
                Ok(Self::AutonomousHookDelivery)
            }
            other => Err(DeliveryActionError::PolicyInvalid {
                code: "DELIVERY_POLICY_INVALID_MODE".to_string(),
                reason: format!("unsupported delivery mode `{other}`"),
            }),
        }
    }
}

/// Narrow, non-shell `action.admit`-gated delivery action classes (#41).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryActionClass {
    DeliveryRollback,
    FeatureFlagKillSwitch,
    SecretRotationTrigger,
    ReleaseTrainPromote,
}

impl DeliveryActionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeliveryRollback => "delivery_rollback",
            Self::FeatureFlagKillSwitch => "feature_flag_kill_switch",
            Self::SecretRotationTrigger => "secret_rotation_trigger",
            Self::ReleaseTrainPromote => "release_train_promote",
        }
    }

    fn parse(raw: &str) -> Result<Self, DeliveryActionError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "delivery_rollback" | "delivery-rollback" | "rollback" => Ok(Self::DeliveryRollback),
            "feature_flag_kill_switch" | "feature-flag-kill-switch" | "kill_switch" => {
                Ok(Self::FeatureFlagKillSwitch)
            }
            "secret_rotation_trigger" | "secret-rotation-trigger" | "secret_rotation" => {
                Ok(Self::SecretRotationTrigger)
            }
            "release_train_promote" | "release-train-promote" | "release_promote" => {
                Ok(Self::ReleaseTrainPromote)
            }
            other => Err(DeliveryActionError::PolicyInvalid {
                code: "DELIVERY_POLICY_INVALID_ACTION".to_string(),
                reason: format!("unsupported delivery action class `{other}`"),
            }),
        }
    }
}

fn default_delivery_policy_schema_version() -> String {
    DELIVERY_POLICY_SCHEMA_VERSION.to_string()
}

fn default_validation_max_age() -> u64 {
    DEFAULT_DELIVERY_VALIDATION_MAX_AGE_SECS
}

fn default_true() -> bool {
    true
}

/// Declarative repository delivery execution policy (`decapod.delivery-policy.v1`, #41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryPolicy {
    #[serde(default = "default_delivery_policy_schema_version")]
    pub schema_version: String,
    #[serde(default)]
    pub mode: DeliveryExecutionMode,
    #[serde(default = "default_validation_max_age")]
    pub max_validation_age_secs: u64,
    #[serde(default)]
    pub allowed_environments: Vec<String>,
    #[serde(default)]
    pub operator_allowed_actions: Vec<DeliveryActionClass>,
    #[serde(default)]
    pub autonomous_hook_allowed_actions: Vec<DeliveryActionClass>,
    #[serde(default = "default_true")]
    pub require_post_action_readback: bool,
}

impl Default for DeliveryPolicy {
    fn default() -> Self {
        Self {
            schema_version: DELIVERY_POLICY_SCHEMA_VERSION.to_string(),
            mode: DeliveryExecutionMode::ObserveOnly,
            max_validation_age_secs: DEFAULT_DELIVERY_VALIDATION_MAX_AGE_SECS,
            allowed_environments: Vec::new(),
            operator_allowed_actions: vec![
                DeliveryActionClass::DeliveryRollback,
                DeliveryActionClass::FeatureFlagKillSwitch,
                DeliveryActionClass::SecretRotationTrigger,
            ],
            autonomous_hook_allowed_actions: Vec::new(),
            require_post_action_readback: true,
        }
    }
}

impl DeliveryPolicy {
    /// Load `[delivery]` table from `<repo_root>/.decapod/config.toml` fail-closed.
    /// Absent `[delivery]` defaults safely to [`DeliveryExecutionMode::ObserveOnly`].
    pub fn load_from_repo(repo_root: &Path) -> Result<Self, DeliveryActionError> {
        let cfg_path = repo_root.join(".decapod").join("config.toml");
        if !cfg_path.is_file() {
            return Ok(Self::default());
        }
        let raw =
            fs::read_to_string(&cfg_path).map_err(|e| DeliveryActionError::PolicyInvalid {
                code: "DELIVERY_POLICY_READ_ERROR".to_string(),
                reason: format!("failed reading {}: {e}", cfg_path.display()),
            })?;
        Self::from_toml_str(&raw)
    }

    /// Parse `[delivery]` section from TOML text fail-closed.
    pub fn from_toml_str(config_toml: &str) -> Result<Self, DeliveryActionError> {
        let parsed: toml::Value = config_toml.parse().map_err(|e: toml::de::Error| {
            DeliveryActionError::PolicyInvalid {
                code: "DELIVERY_POLICY_MALFORMED_TOML".to_string(),
                reason: e.to_string(),
            }
        })?;
        let mut policy = Self::default();
        let Some(deliv_val) = parsed.get("delivery") else {
            return Ok(policy);
        };
        let table = deliv_val
            .as_table()
            .ok_or_else(|| DeliveryActionError::PolicyInvalid {
                code: "DELIVERY_POLICY_MALFORMED_TOML".to_string(),
                reason: "[delivery] must be a TOML table".to_string(),
            })?;

        if let Some(mode_val) = table.get("mode") {
            let s = mode_val
                .as_str()
                .ok_or_else(|| DeliveryActionError::PolicyInvalid {
                    code: "DELIVERY_POLICY_MALFORMED_TOML".to_string(),
                    reason: "`delivery.mode` must be a string".to_string(),
                })?;
            policy.mode = DeliveryExecutionMode::parse(s)?;
        }

        if let Some(age_val) = table.get("max_validation_age_secs") {
            let secs = age_val
                .as_integer()
                .and_then(|v| u64::try_from(v).ok())
                .filter(|&v| v > 0)
                .ok_or_else(|| DeliveryActionError::PolicyInvalid {
                    code: "DELIVERY_POLICY_INVALID_TTL".to_string(),
                    reason: "`delivery.max_validation_age_secs` must be a positive integer"
                        .to_string(),
                })?;
            policy.max_validation_age_secs = secs;
        }

        if let Some(envs_val) = table.get("allowed_environments") {
            let arr = envs_val
                .as_array()
                .ok_or_else(|| DeliveryActionError::PolicyInvalid {
                    code: "DELIVERY_POLICY_MALFORMED_TOML".to_string(),
                    reason: "`delivery.allowed_environments` must be a string array".to_string(),
                })?;
            let mut envs = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| DeliveryActionError::PolicyInvalid {
                        code: "DELIVERY_POLICY_MALFORMED_TOML".to_string(),
                        reason: "every element of `delivery.allowed_environments` must be a string"
                            .to_string(),
                    })?;
                let trimmed = s.trim().to_ascii_lowercase();
                if !trimmed.is_empty() {
                    envs.push(trimmed);
                }
            }
            envs.sort();
            envs.dedup();
            policy.allowed_environments = envs;
        }

        if let Some(op_val) = table.get("operator_allowed_actions") {
            policy.operator_allowed_actions =
                parse_action_class_array(op_val, "operator_allowed_actions")?;
        }
        if let Some(hook_val) = table.get("autonomous_hook_allowed_actions") {
            policy.autonomous_hook_allowed_actions =
                parse_action_class_array(hook_val, "autonomous_hook_allowed_actions")?;
        }
        if let Some(rb_val) = table.get("require_post_action_readback") {
            policy.require_post_action_readback =
                rb_val
                    .as_bool()
                    .ok_or_else(|| DeliveryActionError::PolicyInvalid {
                        code: "DELIVERY_POLICY_MALFORMED_TOML".to_string(),
                        reason: "`delivery.require_post_action_readback` must be a boolean"
                            .to_string(),
                    })?;
        }
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<(), DeliveryActionError> {
        if self.schema_version != DELIVERY_POLICY_SCHEMA_VERSION {
            return Err(DeliveryActionError::PolicyInvalid {
                code: "DELIVERY_POLICY_SCHEMA_INVALID".to_string(),
                reason: format!(
                    "expected `{DELIVERY_POLICY_SCHEMA_VERSION}`, got `{}`",
                    self.schema_version
                ),
            });
        }
        if self.max_validation_age_secs == 0 {
            return Err(DeliveryActionError::PolicyInvalid {
                code: "DELIVERY_POLICY_INVALID_TTL".to_string(),
                reason: "max_validation_age_secs must be >= 1".to_string(),
            });
        }
        if !self.require_post_action_readback {
            return Err(DeliveryActionError::PolicyInvalid {
                code: "DELIVERY_READBACK_POLICY_WEAKENING_DENIED".to_string(),
                reason: "independent post-action readback cannot be disabled".to_string(),
            });
        }
        Ok(())
    }

    pub fn policy_digest(&self) -> String {
        let mut envs = self.allowed_environments.clone();
        envs.sort();
        envs.dedup();
        let mut op = self.operator_allowed_actions.clone();
        op.sort();
        op.dedup();
        let mut hook = self.autonomous_hook_allowed_actions.clone();
        hook.sort();
        hook.dedup();
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "mode": self.mode,
            "max_validation_age_secs": self.max_validation_age_secs,
            "allowed_environments": envs,
            "operator_allowed_actions": op,
            "autonomous_hook_allowed_actions": hook,
            "require_post_action_readback": self.require_post_action_readback,
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }
}

fn parse_action_class_array(
    val: &toml::Value,
    field: &str,
) -> Result<Vec<DeliveryActionClass>, DeliveryActionError> {
    let arr = val
        .as_array()
        .ok_or_else(|| DeliveryActionError::PolicyInvalid {
            code: "DELIVERY_POLICY_MALFORMED_TOML".to_string(),
            reason: format!("`delivery.{field}` must be an array of action class strings"),
        })?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| DeliveryActionError::PolicyInvalid {
                code: "DELIVERY_POLICY_MALFORMED_TOML".to_string(),
                reason: format!("every element of `delivery.{field}` must be a string"),
            })?;
        out.push(DeliveryActionClass::parse(s)?);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Commit-anchored `decapod validate` proof required before governed delivery execution (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryValidationProof {
    pub candidate_sha: String,
    pub tree_sha: String,
    pub receipt_digest: String,
    pub verified_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub publication_ready: bool,
    pub fail_count: u64,
    pub scope: String,
}

/// Explicit operator/policy approval receipt required for `OperatorGovernedExecute` (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryApprovalReceipt {
    pub approval_id: String,
    pub approver_principal: String,
    pub approved_commit_sha: String,
    pub approved_action_class: DeliveryActionClass,
    pub approved_environment: String,
    pub approved_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub receipt_digest: String,
}

/// Request to execute a narrow, confined, non-shell delivery action (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryActionRequest {
    pub request_id: String,
    pub run_id: String,
    pub intent_id: String,
    pub correlation_id: String,
    pub repo_id: String,
    pub commit_sha: String,
    pub target_environment: String,
    pub target_resource: String,
    pub action_class: DeliveryActionClass,
    #[serde(default)]
    pub parameters: BTreeMap<String, String>,
    /// Strictly opaque `decapod.secret.ref.v1` locators — NEVER plaintext secret values.
    #[serde(default)]
    pub secret_refs: Vec<SecretRefLocator>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_proof: Option<DeliveryValidationProof>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_receipt: Option<DeliveryApprovalReceipt>,
    /// Non-empty digest returned by authoritative Decapod `action.admit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_admission_digest: Option<String>,
}

/// Independent post-action readback observation emitted by a confined executor (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryReadbackObservation {
    pub readback_id: String,
    pub observed_state: String,
    pub expected_state_matched: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_commit_sha: Option<String>,
    pub observed_at: DateTime<Utc>,
    pub evidence_digest: String,
}

/// Fail-closed typed error for delivery policy enforcement and confined action execution (#41).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryActionError {
    #[error("{code}: {reason}")]
    PolicyInvalid { code: String, reason: String },
    #[error("DELIVERY_EXECUTION_DISABLED: {reason}")]
    ExecutionDisabled { reason: String },
    #[error("{code}: {reason}")]
    Denied { code: String, reason: String },
    #[error("{code}: {reason}")]
    ExecutorFailed { code: String, reason: String },
    #[error("{code}: {reason}")]
    ReadbackUnverified { code: String, reason: String },
}

impl DeliveryActionError {
    pub fn code(&self) -> &str {
        match self {
            Self::PolicyInvalid { code, .. }
            | Self::Denied { code, .. }
            | Self::ExecutorFailed { code, .. }
            | Self::ReadbackUnverified { code, .. } => code.as_str(),
            Self::ExecutionDisabled { .. } => "DELIVERY_EXECUTION_DISABLED",
        }
    }
}

fn default_delivery_action_receipt_schema_version() -> String {
    DELIVERY_ACTION_RECEIPT_SCHEMA_VERSION.to_string()
}

/// Tamper-evident audit receipt for every admitted or denied delivery action (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryActionReceipt {
    #[serde(default = "default_delivery_action_receipt_schema_version")]
    pub schema_version: String,
    pub receipt_id: String,
    pub request_id: String,
    pub repo_id: String,
    pub commit_sha: String,
    pub target_environment: String,
    pub target_resource: String,
    pub action_class: DeliveryActionClass,
    pub mode: DeliveryExecutionMode,
    pub policy_digest: String,
    pub admitted: bool,
    pub executed: bool,
    pub readback_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_receipt_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_receipt_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_admission_digest: Option<String>,
    #[serde(default)]
    pub audited_secret_ref_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readback: Option<DeliveryReadbackObservation>,
    pub receipt_digest: String,
    pub recorded_at: DateTime<Utc>,
}

impl DeliveryActionReceipt {
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "receipt_id": &self.receipt_id,
            "request_id": &self.request_id,
            "repo_id": &self.repo_id,
            "commit_sha": &self.commit_sha,
            "target_environment": &self.target_environment,
            "target_resource": &self.target_resource,
            "action_class": self.action_class,
            "mode": self.mode,
            "policy_digest": &self.policy_digest,
            "admitted": self.admitted,
            "executed": self.executed,
            "readback_verified": self.readback_verified,
            "denial_code": &self.denial_code,
            "denial_reason": &self.denial_reason,
            "validation_receipt_digest": &self.validation_receipt_digest,
            "approval_receipt_digest": &self.approval_receipt_digest,
            "action_admission_digest": &self.action_admission_digest,
            "audited_secret_ref_ids": &self.audited_secret_ref_ids,
            "readback": &self.readback,
            "recorded_at": self.recorded_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }
}

/// Narrow, non-shell confined executor trait for `action.admit`-gated delivery actions (#41).
pub trait DeliveryActionExecutor: Send + Sync {
    fn supported_action_class(&self) -> DeliveryActionClass;

    /// Perform the narrow typed action without invoking any shell interpreter.
    fn execute_confined(
        &self,
        request: &DeliveryActionRequest,
    ) -> Result<String, DeliveryActionError>;

    /// Independently read back post-action target state to verify the effect.
    fn readback_independent(
        &self,
        request: &DeliveryActionRequest,
        execution_token: &str,
    ) -> Result<DeliveryReadbackObservation, DeliveryActionError>;
}

/// Narrow, non-shell confined executor for [`DeliveryActionClass::DeliveryRollback`].
#[derive(Debug, Clone, Default)]
pub struct ConfinedRollbackExecutor {
    deployed_revisions: Arc<Mutex<BTreeMap<String, String>>>,
    fail_readback: bool,
}

impl ConfinedRollbackExecutor {
    pub fn new(initial_revisions: BTreeMap<String, String>) -> Self {
        Self {
            deployed_revisions: Arc::new(Mutex::new(initial_revisions)),
            fail_readback: false,
        }
    }

    pub fn with_simulated_readback_mismatch(mut self, fail: bool) -> Self {
        self.fail_readback = fail;
        self
    }

    pub fn current_revision(&self, key: &str) -> Option<String> {
        self.deployed_revisions
            .lock()
            .ok()
            .and_then(|map| map.get(key).cloned())
    }
}

impl DeliveryActionExecutor for ConfinedRollbackExecutor {
    fn supported_action_class(&self) -> DeliveryActionClass {
        DeliveryActionClass::DeliveryRollback
    }

    fn execute_confined(
        &self,
        request: &DeliveryActionRequest,
    ) -> Result<String, DeliveryActionError> {
        let target_rev = request
            .parameters
            .get("rollback_to_commit_sha")
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&request.commit_sha);
        let key = format!("{}:{}", request.target_environment, request.target_resource);
        let mut guard =
            self.deployed_revisions
                .lock()
                .map_err(|_| DeliveryActionError::ExecutorFailed {
                    code: "ROLLBACK_STATE_LOCK_POISONED".to_string(),
                    reason: "rollback state lock poisoned".to_string(),
                })?;
        guard.insert(key, target_rev.to_string());
        Ok(format!("rb_{target_rev}"))
    }

    fn readback_independent(
        &self,
        request: &DeliveryActionRequest,
        _execution_token: &str,
    ) -> Result<DeliveryReadbackObservation, DeliveryActionError> {
        let expected_rev = request
            .parameters
            .get("rollback_to_commit_sha")
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&request.commit_sha);
        let key = format!("{}:{}", request.target_environment, request.target_resource);
        let observed = self.current_revision(&key);
        let matched = !self.fail_readback && observed.as_deref() == Some(expected_rev);
        let observed_state = if matched {
            format!("rolled_back_to:{expected_rev}")
        } else {
            format!(
                "mismatch:expected={expected_rev},observed={}",
                observed.as_deref().unwrap_or("none")
            )
        };
        let mut hasher = Sha256::new();
        hasher.update(format!("{key}|{observed_state}").as_bytes());
        Ok(DeliveryReadbackObservation {
            readback_id: format!("rbk_{}", ulid::Ulid::new().to_string().to_lowercase()),
            observed_state,
            expected_state_matched: matched,
            observed_commit_sha: if self.fail_readback {
                Some("0000000000000000000000000000000000000000".to_string())
            } else {
                observed
            },
            observed_at: Utc::now(),
            evidence_digest: format!("sha256:{:x}", hasher.finalize()),
        })
    }
}

/// Narrow, non-shell confined executor for [`DeliveryActionClass::FeatureFlagKillSwitch`].
#[derive(Debug, Clone, Default)]
pub struct ConfinedFeatureFlagKillSwitchExecutor {
    flag_states: Arc<Mutex<BTreeMap<String, bool>>>,
}

impl ConfinedFeatureFlagKillSwitchExecutor {
    pub fn new(initial_flags: BTreeMap<String, bool>) -> Self {
        Self {
            flag_states: Arc::new(Mutex::new(initial_flags)),
        }
    }

    pub fn is_flag_enabled(&self, key: &str) -> Option<bool> {
        self.flag_states
            .lock()
            .ok()
            .and_then(|map| map.get(key).copied())
    }
}

impl DeliveryActionExecutor for ConfinedFeatureFlagKillSwitchExecutor {
    fn supported_action_class(&self) -> DeliveryActionClass {
        DeliveryActionClass::FeatureFlagKillSwitch
    }

    fn execute_confined(
        &self,
        request: &DeliveryActionRequest,
    ) -> Result<String, DeliveryActionError> {
        let key = format!("{}:{}", request.target_environment, request.target_resource);
        let mut guard =
            self.flag_states
                .lock()
                .map_err(|_| DeliveryActionError::ExecutorFailed {
                    code: "KILL_SWITCH_STATE_LOCK_POISONED".to_string(),
                    reason: "feature flag state lock poisoned".to_string(),
                })?;
        guard.insert(key.clone(), false);
        Ok(format!("ff_off_{key}"))
    }

    fn readback_independent(
        &self,
        request: &DeliveryActionRequest,
        _execution_token: &str,
    ) -> Result<DeliveryReadbackObservation, DeliveryActionError> {
        let key = format!("{}:{}", request.target_environment, request.target_resource);
        let enabled = self.is_flag_enabled(&key);
        let matched = enabled == Some(false);
        let observed_state = format!("flag_enabled={}", enabled.unwrap_or(true));
        let mut hasher = Sha256::new();
        hasher.update(format!("{key}|{observed_state}").as_bytes());
        Ok(DeliveryReadbackObservation {
            readback_id: format!("rbk_{}", ulid::Ulid::new().to_string().to_lowercase()),
            observed_state,
            expected_state_matched: matched,
            observed_commit_sha: Some(request.commit_sha.clone()),
            observed_at: Utc::now(),
            evidence_digest: format!("sha256:{:x}", hasher.finalize()),
        })
    }
}

/// Narrow, non-shell confined executor for [`DeliveryActionClass::SecretRotationTrigger`].
/// Strictly operates on `decapod.secret.ref.v1` locators and NEVER stores/emits raw secret bytes.
#[derive(Debug, Clone, Default)]
pub struct ConfinedSecretRotationTriggerExecutor {
    rotation_generations: Arc<Mutex<BTreeMap<String, u64>>>,
}

impl ConfinedSecretRotationTriggerExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current_generation(&self, ref_id: &str) -> u64 {
        self.rotation_generations
            .lock()
            .ok()
            .and_then(|map| map.get(ref_id).copied())
            .unwrap_or(0)
    }
}

impl DeliveryActionExecutor for ConfinedSecretRotationTriggerExecutor {
    fn supported_action_class(&self) -> DeliveryActionClass {
        DeliveryActionClass::SecretRotationTrigger
    }

    fn execute_confined(
        &self,
        request: &DeliveryActionRequest,
    ) -> Result<String, DeliveryActionError> {
        if request.secret_refs.is_empty() {
            return Err(DeliveryActionError::Denied {
                code: "SECRET_REF_REQUIRED_FOR_ROTATION".to_string(),
                reason:
                    "secret_rotation_trigger requires at least one decapod.secret.ref.v1 locator"
                        .to_string(),
            });
        }
        let mut guard =
            self.rotation_generations
                .lock()
                .map_err(|_| DeliveryActionError::ExecutorFailed {
                    code: "ROTATION_LOCK_POISONED".to_string(),
                    reason: "secret rotation generation lock poisoned".to_string(),
                })?;
        let mut tokens = Vec::new();
        for sref in &request.secret_refs {
            let entry = guard.entry(sref.ref_id.clone()).or_insert(0);
            *entry = entry.saturating_add(1);
            tokens.push(format!("{}:gen{}", sref.ref_id, *entry));
        }
        Ok(tokens.join(","))
    }

    fn readback_independent(
        &self,
        request: &DeliveryActionRequest,
        execution_token: &str,
    ) -> Result<DeliveryReadbackObservation, DeliveryActionError> {
        let mut all_rotated = !request.secret_refs.is_empty();
        for sref in &request.secret_refs {
            if self.current_generation(&sref.ref_id) == 0 {
                all_rotated = false;
            }
        }
        let observed_state = format!("rotated_refs:{execution_token}");
        let mut hasher = Sha256::new();
        hasher.update(observed_state.as_bytes());
        Ok(DeliveryReadbackObservation {
            readback_id: format!("rbk_{}", ulid::Ulid::new().to_string().to_lowercase()),
            observed_state,
            expected_state_matched: all_rotated,
            observed_commit_sha: Some(request.commit_sha.clone()),
            observed_at: Utc::now(),
            evidence_digest: format!("sha256:{:x}", hasher.finalize()),
        })
    }
}

/// Outcome returned by [`DeliveryActionCoordinator::execute`], bundling the
/// tamper-evident [`DeliveryActionReceipt`] and emitted `pincher.host.v1` events.
#[derive(Debug, Clone)]
pub struct DeliveryActionOutcome {
    pub receipt: DeliveryActionReceipt,
    pub events: Vec<HostEvent>,
}

/// Policy-enforcing coordinator for narrow confined delivery actions (#41, #75).
pub struct DeliveryActionCoordinator {
    policy: DeliveryPolicy,
    executors: BTreeMap<DeliveryActionClass, Arc<dyn DeliveryActionExecutor>>,
    plugin_runner: Option<Arc<LocalExtensionSidecarRunner>>,
    agent_id: String,
    transport: String,
}

impl DeliveryActionCoordinator {
    pub fn new(
        policy: DeliveryPolicy,
        agent_id: impl Into<String>,
        transport: impl Into<String>,
    ) -> Result<Self, DeliveryActionError> {
        policy.validate()?;
        Ok(Self {
            policy,
            executors: BTreeMap::new(),
            plugin_runner: None,
            agent_id: agent_id.into(),
            transport: transport.into(),
        })
    }

    pub fn register_executor(mut self, executor: Arc<dyn DeliveryActionExecutor>) -> Self {
        self.executors
            .insert(executor.supported_action_class(), executor);
        self
    }

    /// Attach the shared Marketplace-admitted [`LocalExtensionSidecarRunner`] so
    /// plugin-backed observations route through the exact same admission gate (`#75`).
    pub fn with_plugin_runner(mut self, runner: Arc<LocalExtensionSidecarRunner>) -> Self {
        self.plugin_runner = Some(runner);
        self
    }

    pub fn plugin_runner(&self) -> Option<&Arc<LocalExtensionSidecarRunner>> {
        self.plugin_runner.as_ref()
    }

    pub fn policy(&self) -> &DeliveryPolicy {
        &self.policy
    }

    /// Execute a plugin observation through the shared Decapod Marketplace
    /// admission gate (`StdioJsonRpc` or `WasmComponent`), emitting structured
    /// `pincher.host.v1` events and preserving unrelated local delivery work on
    /// unavailability or denial (`#75`).
    pub async fn execute_plugin_observation(
        &self,
        run_id: &str,
        intent_id: &str,
        correlation_id: &str,
        invocation: &AdmittedPluginInvocation<'_>,
    ) -> (
        Result<ExtensionRpcResponse, ExtensionSidecarError>,
        ExtensionExecutionReceipt,
        Vec<HostEvent>,
    ) {
        let make_event = |seq: u64, ev_type: &str, source: HostSourceType, payload| {
            HostEvent::new(
                seq,
                ev_type,
                source,
                HostFreshness::Fresh,
                intent_id.to_string(),
                run_id.to_string(),
                correlation_id.to_string(),
                None,
                self.agent_id.clone(),
                None,
                None,
                self.transport.clone(),
                payload,
            )
        };

        let Some(ref runner) = self.plugin_runner else {
            let outcome = PluginAdmissionOutcome::admission_unavailable(
                "DELIVERY_PLUGIN_HOST_UNAVAILABLE",
                "no Marketplace-admitted plugin host configured on DeliveryActionCoordinator",
                "Attach a configured LocalExtensionSidecarRunner with AuthorizedPluginStore and MarketplaceAdmissionAuthority; unrelated local work remains unaffected.",
            );
            let err = ExtensionSidecarError::Admission(Box::new(outcome.clone()));
            let mut receipt = ExtensionExecutionReceipt {
                schema_version: EXTENSION_EXECUTION_RECEIPT_SCHEMA_VERSION.to_string(),
                receipt_id: format!("ext_{}", ulid::Ulid::new().to_string().to_lowercase()),
                extension_id: invocation.selection.plugin_id.clone(),
                carrier: invocation.selection.carrier,
                manifest_digest: String::new(),
                method: invocation.request.method.clone(),
                request_id: invocation.request.id.clone(),
                succeeded: false,
                denial_code: Some(outcome.code().to_string()),
                observation_coverage: ExtensionObservationCoverage::Unconfigured,
                scrubbed_env_keys: Vec::new(),
                isolated_home_enforced: false,
                egress_audits: Vec::new(),
                pii_audits: Vec::new(),
                secret_canary_triggered: false,
                timed_out: false,
                output_truncated: false,
                wall_clock_ms: 0,
                output_bytes: 0,
                wasm_fuel_consumed: None,
                admission_provenance: None,
                admission_outcome: Some(outcome.clone()),
                grants_readiness: false,
                receipt_digest: String::new(),
                evaluated_at: Utc::now(),
            };
            receipt.receipt_digest = receipt.compute_digest();
            let ev = make_event(
                1,
                event_types::ACTION_DENIED,
                HostSourceType::Decapod,
                serde_json::json!({
                    "plugin_id": invocation.selection.plugin_id,
                    "carrier": invocation.selection.carrier,
                    "code": outcome.code(),
                    "reason": outcome.reason(),
                    "recovery_guidance": outcome.recovery_guidance(),
                    "preserves_unrelated_local_work": outcome.preserves_unrelated_local_work(),
                    "outcome": outcome,
                    "receipt_id": receipt.receipt_id,
                    "receipt_digest": receipt.receipt_digest,
                }),
            );
            return (Err(err), receipt, vec![ev]);
        };

        let (res, receipt) = runner.execute_admitted_plugin(invocation).await;
        let mut events = Vec::new();
        match &res {
            Ok(resp) => {
                if let Some(ref prov) = receipt.admission_provenance {
                    events.push(make_event(
                        1,
                        event_types::ACTION_ADMITTED,
                        HostSourceType::Decapod,
                        serde_json::json!({
                            "plugin_id": prov.plugin_id,
                            "admitted_release_id": prov.admitted_release_id,
                            "listing_revision": prov.listing_revision,
                            "manifest_digest_sha256": prov.manifest_digest_sha256,
                            "artifact_sha256": prov.artifact_sha256,
                            "carrier": prov.carrier,
                            "admission_receipt_digest": prov.admission_receipt_digest,
                            "grants_readiness": false,
                        }),
                    ));
                }
                let seq = u64::try_from(events.len()).unwrap_or(0).saturating_add(1);
                events.push(make_event(
                    seq,
                    event_types::EXTENSION_SIDECAR_EXECUTED,
                    HostSourceType::Pincher,
                    serde_json::json!({
                        "receipt_id": receipt.receipt_id,
                        "receipt_digest": receipt.receipt_digest,
                        "extension_id": receipt.extension_id,
                        "carrier": receipt.carrier,
                        "method": receipt.method,
                        "observation_coverage": resp.observation_coverage,
                        "admission_provenance": receipt.admission_provenance,
                        "grants_readiness": false,
                    }),
                ));
            }
            Err(err) => {
                events.push(make_event(
                    1,
                    event_types::ACTION_DENIED,
                    HostSourceType::Decapod,
                    serde_json::json!({
                        "plugin_id": invocation.selection.plugin_id,
                        "carrier": invocation.selection.carrier,
                        "code": err.code(),
                        "reason": redact_secrets(&err.to_string()),
                        "recovery_guidance": err.recovery_guidance(),
                        "preserves_unrelated_local_work": receipt
                            .admission_outcome
                            .as_ref()
                            .is_none_or(PluginAdmissionOutcome::preserves_unrelated_local_work),
                        "outcome": receipt.admission_outcome,
                        "receipt_id": receipt.receipt_id,
                        "receipt_digest": receipt.receipt_digest,
                    }),
                ));
            }
        }
        (res, receipt, events)
    }

    /// Evaluate policy, validation proof, approval, `action.admit`, and execute
    /// confined action + independent post-action readback, emitting `action.admitted`,
    /// `action.denied`, `proof.verified`, and `delivery.action.executed` host events.
    pub fn execute(
        &self,
        request: &DeliveryActionRequest,
        now: DateTime<Utc>,
    ) -> (
        Result<DeliveryActionOutcome, DeliveryActionError>,
        DeliveryActionReceipt,
        Vec<HostEvent>,
    ) {
        let mut events = Vec::new();
        let mut seq = 1u64;
        let policy_digest = self.policy.policy_digest();
        let audited_secret_ref_ids: Vec<String> = request
            .secret_refs
            .iter()
            .map(|r| r.ref_id.clone())
            .collect();

        let make_host_event =
            |sequence: u64, ev_type: &str, source: HostSourceType, payload: serde_json::Value| {
                HostEvent::new(
                    sequence,
                    ev_type,
                    source,
                    HostFreshness::Fresh,
                    request.intent_id.clone(),
                    request.run_id.clone(),
                    request.correlation_id.clone(),
                    None,
                    self.agent_id.clone(),
                    None,
                    None,
                    self.transport.clone(),
                    payload,
                )
            };

        let deny = |err: DeliveryActionError,
                    mut evs: Vec<HostEvent>,
                    next_seq: u64|
         -> (
            Result<DeliveryActionOutcome, DeliveryActionError>,
            DeliveryActionReceipt,
            Vec<HostEvent>,
        ) {
            let code = err.code().to_string();
            let reason = redact_secrets(&err.to_string());
            let mut receipt = DeliveryActionReceipt {
                schema_version: DELIVERY_ACTION_RECEIPT_SCHEMA_VERSION.to_string(),
                receipt_id: format!("dlv_{}", ulid::Ulid::new().to_string().to_lowercase()),
                request_id: request.request_id.clone(),
                repo_id: request.repo_id.clone(),
                commit_sha: request.commit_sha.clone(),
                target_environment: request.target_environment.clone(),
                target_resource: request.target_resource.clone(),
                action_class: request.action_class,
                mode: self.policy.mode,
                policy_digest: policy_digest.clone(),
                admitted: false,
                executed: false,
                readback_verified: false,
                denial_code: Some(code.clone()),
                denial_reason: Some(reason.clone()),
                validation_receipt_digest: request
                    .validation_proof
                    .as_ref()
                    .map(|p| p.receipt_digest.clone()),
                approval_receipt_digest: request
                    .approval_receipt
                    .as_ref()
                    .map(|a| a.receipt_digest.clone()),
                action_admission_digest: request.action_admission_digest.clone(),
                audited_secret_ref_ids: audited_secret_ref_ids.clone(),
                readback: None,
                receipt_digest: String::new(),
                recorded_at: now,
            };
            receipt.receipt_digest = receipt.compute_digest();
            evs.push(make_host_event(
                next_seq,
                event_types::ACTION_DENIED,
                HostSourceType::Decapod,
                serde_json::json!({
                    "action_class": request.action_class,
                    "target_environment": request.target_environment,
                    "target_resource": request.target_resource,
                    "code": code,
                    "reason": reason,
                    "receipt_digest": receipt.receipt_digest,
                }),
            ));
            (Err(err), receipt, evs)
        };

        // 1. Fail closed on ObserveOnly BEFORE anything else.
        if self.policy.mode == DeliveryExecutionMode::ObserveOnly {
            return deny(
                DeliveryActionError::ExecutionDisabled {
                    reason: "delivery policy mode is `observe_only`; mutating delivery execution is disabled"
                        .to_string(),
                },
                events,
                seq,
            );
        }

        // 2. Enforce INV-ZERO-PLAINTEXT-SECRETS on secret_refs and all parameters.
        for sref in &request.secret_refs {
            if let Err(err) = sref.validate() {
                return deny(
                    DeliveryActionError::Denied {
                        code: err.code().to_string(),
                        reason: err.to_string(),
                    },
                    events,
                    seq,
                );
            }
        }
        let scan_policy = DataGovernancePolicy::default();
        for (k, v) in &request.parameters {
            let scan = scan_and_redact_sensitive_data(v, &scan_policy);
            if scan
                .findings
                .iter()
                .any(|f| f.class == SensitivityClass::Secret)
            {
                return deny(
                    DeliveryActionError::Denied {
                        code: "INV_ZERO_PLAINTEXT_SECRETS_VIOLATION".to_string(),
                        reason: format!(
                            "plaintext secret pattern detected in delivery parameter `{k}`; use decapod.secret.ref.v1"
                        ),
                    },
                    events,
                    seq,
                );
            }
        }

        // 3. Target environment allowlist check.
        let env_norm = request.target_environment.trim().to_ascii_lowercase();
        if env_norm.is_empty()
            || (!self.policy.allowed_environments.is_empty()
                && !self.policy.allowed_environments.contains(&env_norm))
        {
            return deny(
                DeliveryActionError::Denied {
                    code: "DELIVERY_ENVIRONMENT_DENIED".to_string(),
                    reason: format!(
                        "target environment `{}` is not allowed by delivery policy",
                        request.target_environment
                    ),
                },
                events,
                seq,
            );
        }

        // 4. Commit-anchored, unexpired `decapod validate` proof verification.
        let Some(ref proof) = request.validation_proof else {
            return deny(
                DeliveryActionError::Denied {
                    code: "DELIVERY_VALIDATION_PROOF_MISSING".to_string(),
                    reason: "commit-anchored decapod validate proof is required before delivery execution"
                        .to_string(),
                },
                events,
                seq,
            );
        };
        if !proof.publication_ready || proof.fail_count > 0 {
            return deny(
                DeliveryActionError::Denied {
                    code: "DELIVERY_PROOF_NOT_READY".to_string(),
                    reason: format!(
                        "decapod validate proof is not publication_ready (ready={}, fail_count={})",
                        proof.publication_ready, proof.fail_count
                    ),
                },
                events,
                seq,
            );
        }
        if proof.candidate_sha.trim().is_empty() || proof.candidate_sha != request.commit_sha {
            return deny(
                DeliveryActionError::Denied {
                    code: "DELIVERY_COMMIT_MISMATCH".to_string(),
                    reason: format!(
                        "validation proof commit `{}` does not match requested commit `{}`",
                        proof.candidate_sha, request.commit_sha
                    ),
                },
                events,
                seq,
            );
        }
        if now > proof.expires_at {
            return deny(
                DeliveryActionError::Denied {
                    code: "DELIVERY_VALIDATION_PROOF_EXPIRED".to_string(),
                    reason: format!(
                        "decapod validate proof expired at {}",
                        proof.expires_at.to_rfc3339()
                    ),
                },
                events,
                seq,
            );
        }
        let max_age = Duration::seconds(
            i64::try_from(self.policy.max_validation_age_secs).unwrap_or(i64::MAX),
        );
        if now.signed_duration_since(proof.verified_at) > max_age {
            return deny(
                DeliveryActionError::Denied {
                    code: "DELIVERY_VALIDATION_PROOF_STALE".to_string(),
                    reason: format!(
                        "decapod validate proof exceeds policy max_validation_age_secs ({})",
                        self.policy.max_validation_age_secs
                    ),
                },
                events,
                seq,
            );
        }

        // 5. Authoritative `action.admit` digest requirement.
        let Some(ref admit_digest) = request
            .action_admission_digest
            .as_ref()
            .filter(|s| !s.trim().is_empty())
        else {
            return deny(
                DeliveryActionError::Denied {
                    code: "DELIVERY_ACTION_ADMISSION_REQUIRED".to_string(),
                    reason: "missing authoritative Decapod action.admit digest".to_string(),
                },
                events,
                seq,
            );
        };

        // 6. Mode-specific authorization checks.
        match self.policy.mode {
            DeliveryExecutionMode::ObserveOnly => unreachable!("handled above"),
            DeliveryExecutionMode::OperatorGovernedExecute => {
                if !self
                    .policy
                    .operator_allowed_actions
                    .contains(&request.action_class)
                {
                    return deny(
                        DeliveryActionError::Denied {
                            code: "DELIVERY_ACTION_CLASS_DENIED".to_string(),
                            reason: format!(
                                "action `{}` is not permitted under operator_governed_execute policy",
                                request.action_class.as_str()
                            ),
                        },
                        events,
                        seq,
                    );
                }
                let Some(ref approval) = request.approval_receipt else {
                    return deny(
                        DeliveryActionError::Denied {
                            code: "DELIVERY_APPROVAL_REQUIRED".to_string(),
                            reason:
                                "operator_governed_execute requires an explicit approval receipt"
                                    .to_string(),
                        },
                        events,
                        seq,
                    );
                };
                if approval.approved_commit_sha != request.commit_sha
                    || approval.approved_action_class != request.action_class
                    || !approval
                        .approved_environment
                        .eq_ignore_ascii_case(&request.target_environment)
                {
                    return deny(
                        DeliveryActionError::Denied {
                            code: "DELIVERY_APPROVAL_MISMATCH".to_string(),
                            reason: "approval receipt commit, action class, or environment does not match request"
                                .to_string(),
                        },
                        events,
                        seq,
                    );
                }
                if now > approval.expires_at {
                    return deny(
                        DeliveryActionError::Denied {
                            code: "DELIVERY_APPROVAL_EXPIRED".to_string(),
                            reason: format!(
                                "operator approval receipt expired at {}",
                                approval.expires_at.to_rfc3339()
                            ),
                        },
                        events,
                        seq,
                    );
                }
            }
            DeliveryExecutionMode::AutonomousHookDelivery => {
                if !self
                    .policy
                    .autonomous_hook_allowed_actions
                    .contains(&request.action_class)
                {
                    return deny(
                        DeliveryActionError::Denied {
                            code: "DELIVERY_AUTONOMOUS_HOOK_ACTION_DENIED".to_string(),
                            reason: format!(
                                "action `{}` is not allowlisted for autonomous_hook_delivery",
                                request.action_class.as_str()
                            ),
                        },
                        events,
                        seq,
                    );
                }
            }
        }

        // 7. Locate narrow confined executor.
        let Some(executor) = self.executors.get(&request.action_class) else {
            return deny(
                DeliveryActionError::ExecutorFailed {
                    code: "DELIVERY_EXECUTOR_UNAVAILABLE".to_string(),
                    reason: format!(
                        "no confined non-shell executor registered for `{}`",
                        request.action_class.as_str()
                    ),
                },
                events,
                seq,
            );
        };

        // Emit `action.admitted` now that all governance gates passed.
        events.push(make_host_event(
            seq,
            event_types::ACTION_ADMITTED,
            HostSourceType::Decapod,
            serde_json::json!({
                "action_class": request.action_class,
                "mode": self.policy.mode,
                "commit_sha": request.commit_sha,
                "target_environment": request.target_environment,
                "target_resource": request.target_resource,
                "admission_digest": admit_digest,
                "validation_receipt_digest": proof.receipt_digest,
            }),
        ));
        seq += 1;

        // 8. Execute confined non-shell delivery action.
        let exec_token = match executor.execute_confined(request) {
            Ok(tok) => tok,
            Err(err) => {
                return deny(err, events, seq);
            }
        };

        // 9. Mandatory independent post-action readback.
        let readback = match executor.readback_independent(request, &exec_token) {
            Ok(obs) => obs,
            Err(err) => {
                return deny(err, events, seq);
            }
        };

        let mut receipt = DeliveryActionReceipt {
            schema_version: DELIVERY_ACTION_RECEIPT_SCHEMA_VERSION.to_string(),
            receipt_id: format!("dlv_{}", ulid::Ulid::new().to_string().to_lowercase()),
            request_id: request.request_id.clone(),
            repo_id: request.repo_id.clone(),
            commit_sha: request.commit_sha.clone(),
            target_environment: request.target_environment.clone(),
            target_resource: request.target_resource.clone(),
            action_class: request.action_class,
            mode: self.policy.mode,
            policy_digest,
            admitted: true,
            executed: true,
            readback_verified: readback.expected_state_matched,
            denial_code: None,
            denial_reason: None,
            validation_receipt_digest: Some(proof.receipt_digest.clone()),
            approval_receipt_digest: request
                .approval_receipt
                .as_ref()
                .map(|a| a.receipt_digest.clone()),
            action_admission_digest: Some(admit_digest.to_string()),
            audited_secret_ref_ids,
            readback: Some(readback.clone()),
            receipt_digest: String::new(),
            recorded_at: now,
        };

        if !readback.expected_state_matched {
            let err = DeliveryActionError::ReadbackUnverified {
                code: "DELIVERY_READBACK_UNVERIFIED".to_string(),
                reason: format!(
                    "independent post-action readback did not match expected state: {}",
                    redact_secrets(&readback.observed_state)
                ),
            };
            receipt.denial_code = Some(err.code().to_string());
            receipt.denial_reason = Some(err.to_string());
            receipt.receipt_digest = receipt.compute_digest();
            events.push(make_host_event(
                seq,
                event_types::PROOF_FAILED,
                HostSourceType::Decapod,
                serde_json::json!({
                    "action_class": request.action_class,
                    "readback_id": readback.readback_id,
                    "code": err.code(),
                    "receipt_digest": receipt.receipt_digest,
                }),
            ));
            return (Err(err), receipt, events);
        }

        receipt.receipt_digest = receipt.compute_digest();
        events.push(make_host_event(
            seq,
            event_types::PROOF_VERIFIED,
            HostSourceType::Decapod,
            serde_json::json!({
                "action_class": request.action_class,
                "commit_sha": request.commit_sha,
                "readback_id": readback.readback_id,
                "evidence_digest": readback.evidence_digest,
                "receipt_digest": receipt.receipt_digest,
            }),
        ));
        seq += 1;
        events.push(make_host_event(
            seq,
            event_types::DELIVERY_ACTION_EXECUTED,
            HostSourceType::Pincher,
            serde_json::json!({
                "receipt_id": receipt.receipt_id,
                "action_class": request.action_class,
                "mode": self.policy.mode,
                "readback_verified": true,
                "receipt_digest": receipt.receipt_digest,
            }),
        ));

        let outcome = DeliveryActionOutcome {
            receipt: receipt.clone(),
            events: events.clone(),
        };
        (Ok(outcome), receipt, events)
    }
}

// ---------------------------------------------------------------------------
// Governed Incident-Remediation Profile (`pincher.remediation-run.v1`, #41)
// ---------------------------------------------------------------------------

/// Incident severity taxonomy for ingested runtime signals (#41).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentSeverity {
    Sev1Critical,
    Sev2High,
    Sev3Medium,
    Sev4Low,
}

/// Ingested production/staging incident or runtime anomaly signal (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSignalRef {
    pub signal_id: String,
    pub incident_id: String,
    pub severity: IncidentSeverity,
    pub service: String,
    pub environment: String,
    pub observed_commit_sha: String,
    pub symptom_summary: String,
    #[serde(default)]
    pub telemetry_refs: Vec<String>,
    pub observed_at: DateTime<Utc>,
}

/// Domain-agnostic SDLC causal attribution kind preserving counterfactual humility (#41).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootCauseAttributionKind {
    CommitRegression,
    DependencyChange,
    IacConfigDrift,
    FeatureFlagRollout,
    BrokenAssumption,
    CauseUnknown,
}

/// Read-only `inquisition.root_cause` attribution output (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InquisitionRootCauseReport {
    pub report_id: String,
    pub incident_id: String,
    pub attribution_kind: RootCauseAttributionKind,
    #[serde(default)]
    pub suspected_commit_shas: Vec<String>,
    #[serde(default)]
    pub affected_paths: Vec<String>,
    #[serde(default)]
    pub warrant_evidence_refs: Vec<String>,
    #[serde(default)]
    pub counterfactual_notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capsule_digest: Option<String>,
    /// Inquisition root-cause reports NEVER grant readiness.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

/// Bounded counterexample reproduction outcome during incident remediation (#41).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReproductionStatus {
    Reproduced,
    NotReproduced,
    TimedOut,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CounterexampleReproduction {
    pub attempt_count: u32,
    pub max_attempts: u32,
    pub status: ReproductionStatus,
    pub reproducer_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counterexample_digest: Option<String>,
    pub notes: String,
}

/// Deterministic ordered mitigation/rollback step; NEVER self-approved (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackMitigationStep {
    pub step_index: u32,
    pub action_class: DeliveryActionClass,
    pub target_resource: String,
    pub rationale: String,
    pub requires_human_approval: bool,
}

/// Deterministic rollback/mitigation plan attached to a remediation run (#41).
/// Enforces `self_approved == false` at deserialization and runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackMitigationPlan {
    pub plan_id: String,
    pub incident_id: String,
    #[serde(default)]
    pub steps: Vec<RollbackMitigationStep>,
    /// Remediation runs NEVER self-approve rollbacks; fails closed on `true`.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub self_approved: bool,
}

impl RollbackMitigationPlan {
    pub fn validate(&self) -> Result<(), String> {
        if self.plan_id.trim().is_empty() || self.incident_id.trim().is_empty() {
            return Err("rollback plan_id and incident_id must be non-empty".to_string());
        }
        if self.self_approved {
            return Err(
                "REMEDIATION_SELF_APPROVAL_DENIED: Pincher never self-approves rollback plans"
                    .to_string(),
            );
        }
        if self.steps.is_empty() {
            return Err("rollback plan must include at least one deterministic step".to_string());
        }
        Ok(())
    }
}

fn default_institutional_lesson_schema_version() -> String {
    INSTITUTIONAL_LESSON_SCHEMA_VERSION.to_string()
}

/// Closed-loop postmortem lesson proposal (`decapod.institutional-lesson.v1`, #41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstitutionalLessonProposal {
    #[serde(default = "default_institutional_lesson_schema_version")]
    pub schema_version: String,
    pub lesson_id: String,
    pub incident_id: String,
    pub root_cause_summary: String,
    #[serde(default)]
    pub preventive_guardrails: Vec<String>,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    pub commit_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_receipt_digest: Option<String>,
    pub proposed_only: bool,
}

/// Follow-up regression task proposal emitted at the end of a remediation run (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegressionTaskProposal {
    pub proposal_id: String,
    pub title: String,
    #[serde(default)]
    pub target_paths: Vec<String>,
    pub reproducer_ref: String,
    pub linked_lesson_id: String,
    pub priority: String,
}

/// Truthful terminal status for a `pincher.remediation-run.v1` run (#41).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemediationOutcomeStatus {
    /// Fix passed authoritative `decapod validate` & proof; ready for human review/promotion.
    /// Still NEVER self-approves rollbacks or deployment!
    ValidatedFixReadyForReview,
    /// Escalated honestly (e.g. `CauseUnknown`, budget cap hit, reproduction failed, approval required).
    EscalatedForHumanDecision,
    /// Failed closed due to validation/proof/custody failure or invalid input.
    FailedClosed,
}

/// Pluggable bounded counterexample reproducer invoked during remediation (#41).
pub trait RemediationReproducer: Send + Sync {
    fn attempt_reproduce(
        &self,
        signal: &RuntimeSignalRef,
        root_cause: &InquisitionRootCauseReport,
        attempt: u32,
    ) -> (ReproductionStatus, Option<String>, String, u64);
}

/// Input specification for one `pincher.remediation-run.v1` governed run (#41).
#[derive(Debug, Clone)]
pub struct RemediationRunRequest {
    pub run_request: RunRequest,
    pub signal: RuntimeSignalRef,
    pub inquisition_capsule: Option<InquisitionContextCapsule>,
    pub root_cause: InquisitionRootCauseReport,
    pub max_reproduction_attempts: u32,
    pub budget_cap: Option<ResourceBudgetCap>,
    pub rollback_plan: RollbackMitigationPlan,
    pub model_id: String,
    pub provider_id: String,
}

fn default_remediation_run_schema_version() -> String {
    REMEDIATION_RUN_SCHEMA_VERSION.to_string()
}

/// Closed-loop postmortem receipt emitted by [`RemediationRunProfile::execute`] (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemediationPostmortemReceipt {
    #[serde(default = "default_remediation_run_schema_version")]
    pub schema_version: String,
    pub receipt_id: String,
    pub run_id: String,
    pub incident_id: String,
    pub signal_id: String,
    pub status: RemediationOutcomeStatus,
    pub root_cause_kind: RootCauseAttributionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inquisition_capsule_digest: Option<String>,
    pub reproduction: CounterexampleReproduction,
    pub governed_run_state: RunState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoritative_validation_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoritative_proof_ref: Option<String>,
    pub rollback_plan: RollbackMitigationPlan,
    /// Strictly `false`: Pincher never self-approves rollbacks.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub self_approved_rollback: bool,
    /// Strictly `false`: Pincher never self-approves completion without Decapod proof.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub self_approved_completion: bool,
    pub lesson_proposal: InstitutionalLessonProposal,
    pub regression_task_proposal: RegressionTaskProposal,
    pub resource_meter: ResourceMeterReceipt,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_envelope: Option<HandoffEnvelopeV2>,
    pub summary: String,
    pub receipt_digest: String,
    pub completed_at: DateTime<Utc>,
}

impl RemediationPostmortemReceipt {
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "receipt_id": &self.receipt_id,
            "run_id": &self.run_id,
            "incident_id": &self.incident_id,
            "signal_id": &self.signal_id,
            "status": self.status,
            "root_cause_kind": self.root_cause_kind,
            "inquisition_capsule_digest": &self.inquisition_capsule_digest,
            "reproduction": &self.reproduction,
            "governed_run_state": self.governed_run_state,
            "authoritative_validation_ref": &self.authoritative_validation_ref,
            "authoritative_proof_ref": &self.authoritative_proof_ref,
            "rollback_plan": &self.rollback_plan,
            "self_approved_rollback": false,
            "self_approved_completion": false,
            "lesson_proposal": &self.lesson_proposal,
            "regression_task_proposal": &self.regression_task_proposal,
            "resource_meter_digest": &self.resource_meter.receipt_digest,
            "handoff_envelope_digest": self.handoff_envelope.as_ref().map(|h| &h.envelope_digest),
            "summary": &self.summary,
            "completed_at": self.completed_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }
}

/// Governed incident-remediation execution profile (`pincher.remediation-run.v1`)
/// running strictly over [`GovernedRunEngine`] (#41).
pub struct RemediationRunProfile;

impl RemediationRunProfile {
    /// Execute the governed incident-remediation pipeline:
    /// 1. Validate non-self-approval invariants & Wave 1 Inquisition context hydration.
    /// 2. Check causal attribution (`CauseUnknown` escalates cleanly without guessing).
    /// 3. Run bounded counterexample reproduction under exact-integer [`ResourceBudgetCap`].
    /// 4. Delegate scoped fix + authoritative `decapod validate` + proof verification to
    ///    [`GovernedRunEngine`].
    /// 5. Emit deterministic [`RemediationPostmortemReceipt`] with [`InstitutionalLessonProposal`],
    ///    [`RegressionTaskProposal`], [`ResourceMeterReceipt`], and zero-transcript
    ///    [`HandoffEnvelopeV2`] on escalation/failure.
    pub fn execute<C, P, S>(
        engine: &mut GovernedRunEngine<C, P, S>,
        reproducer: &dyn RemediationReproducer,
        request: RemediationRunRequest,
    ) -> Result<RemediationPostmortemReceipt, String>
    where
        C: DecapodControlPlane,
        P: ProviderTurn,
        S: EventSink,
    {
        if request.root_cause.grants_readiness {
            return Err(
                "READINESS_ESCALATION_DENIED: inquisition.root_cause never grants readiness"
                    .to_string(),
            );
        }
        request.rollback_plan.validate()?;
        if let Some(ref capsule) = request.inquisition_capsule
            && capsule.grants_readiness
        {
            return Err(
                "READINESS_ESCALATION_DENIED: inquisition capsule never grants readiness"
                    .to_string(),
            );
        }

        let max_repro = request
            .max_reproduction_attempts
            .clamp(1, MAX_BOUNDED_RETRY_ATTEMPTS);
        let capsule_digest = request
            .inquisition_capsule
            .as_ref()
            .map(|c| c.capsule_digest.clone())
            .or_else(|| request.root_cause.capsule_digest.clone());

        let mut meter = ResourceMeterAccumulator::new(
            request.run_request.run_id.as_str(),
            request.run_request.custody.clone(),
            &request.model_id,
            &request.provider_id,
        )
        .with_git_anchor(Some(request.signal.observed_commit_sha.clone()), None, None);

        let build_handoff = |terminal_state: &str,
                             summary: &str,
                             obligations: Vec<String>,
                             rejected: Vec<RejectedHypothesisRecord>|
         -> Option<HandoffEnvelopeV2> {
            let repo_id = request
                .run_request
                .custody
                .repository
                .as_ref()
                .map(|r| r.as_str().to_string())
                .unwrap_or_else(|| request.signal.service.clone());
            let mut env = HandoffEnvelopeV2 {
                schema_version: HANDOFF_ENVELOPE_V2_SCHEMA_VERSION.to_string(),
                envelope_id: format!("hnd_{}", ulid::Ulid::new().to_string().to_lowercase()),
                run_id: request.run_request.run_id.as_str().to_string(),
                intent_id: request.run_request.intent_id.as_str().to_string(),
                correlation_id: request.run_request.correlation_id.as_str().to_string(),
                converged_intent: format!(
                    "Remediate incident {} ({}): {}",
                    request.signal.incident_id,
                    request.signal.service,
                    redact_secrets(&request.signal.symptom_summary)
                ),
                terminal_state: terminal_state.to_string(),
                repo_id,
                branch: None,
                commit_sha: Some(request.signal.observed_commit_sha.clone()),
                base_sha: Some(request.signal.observed_commit_sha.clone()),
                task_id: request
                    .run_request
                    .custody
                    .task
                    .as_ref()
                    .map(|t| t.as_str().to_string()),
                work_unit_id: request
                    .run_request
                    .custody
                    .work_unit
                    .as_ref()
                    .map(|w| w.as_str().to_string()),
                lease_generation: None,
                evidence_refs: request.root_cause.warrant_evidence_refs.clone(),
                unresolved_assumptions: vec![summary.to_string()],
                open_obligations: obligations,
                rejected_hypotheses: rejected,
                consumed_capsule_digests: capsule_digest.iter().cloned().collect(),
                raw_transcript_included: false,
                grants_readiness: false,
                envelope_digest: String::new(),
                created_at: Utc::now(),
            };
            env = env.finalize().ok()?;
            Some(env)
        };

        // Step 1: Counterfactual humility — CauseUnknown escalates cleanly without guessing.
        if request.root_cause.attribution_kind == RootCauseAttributionKind::CauseUnknown {
            let reproduction = CounterexampleReproduction {
                attempt_count: 0,
                max_attempts: max_repro,
                status: ReproductionStatus::Unavailable,
                reproducer_ref: format!("repro:{}", request.signal.incident_id),
                counterexample_digest: None,
                notes: "skipped reproduction because inquisition.root_cause returned cause_unknown"
                    .to_string(),
            };
            let meter_receipt = meter.finalize_receipt(request.budget_cap.as_ref());
            let summary = format!(
                "Incident {} escalated: inquisition.root_cause returned cause_unknown; refusing speculative fix or self-approved rollback",
                request.signal.incident_id
            );
            let handoff = build_handoff(
                "blocked",
                &summary,
                vec![
                    "Investigate missing telemetry/warrant evidence for root cause".to_string(),
                    "Human review required before approving any rollback step".to_string(),
                ],
                vec![],
            );
            return Ok(finalize_postmortem(
                &request,
                RemediationOutcomeStatus::EscalatedForHumanDecision,
                capsule_digest,
                reproduction,
                RunState::Blocked,
                None,
                None,
                meter_receipt,
                handoff,
                summary,
            ));
        }

        // Step 2: Bounded counterexample reproduction under exact-integer budget caps.
        let mut repro_status = ReproductionStatus::NotReproduced;
        let mut repro_digest = None;
        let mut repro_notes = String::new();
        let mut attempts_run = 0u32;
        let mut rejected_hypotheses = Vec::new();

        for attempt in 1..=max_repro {
            attempts_run = attempt;
            let (st, digest, notes, elapsed_ms) =
                reproducer.attempt_reproduce(&request.signal, &request.root_cause, attempt);
            meter.record_wall_clock_ms(elapsed_ms);
            meter.record_tool_invocation();
            if attempt > 1 {
                meter.record_retry();
            }
            repro_status = st;
            repro_digest = digest;
            repro_notes = redact_secrets(&notes);

            if let Some(ref cap) = request.budget_cap
                && let Some(esc) = meter.evaluate_budget_cap(cap)
            {
                let reproduction = CounterexampleReproduction {
                    attempt_count: attempts_run,
                    max_attempts: max_repro,
                    status: repro_status,
                    reproducer_ref: format!("repro:{}", request.signal.incident_id),
                    counterexample_digest: repro_digest,
                    notes: format!("{repro_notes} (halted by budget cap: {})", esc.summary),
                };
                let meter_receipt = meter.finalize_receipt(Some(cap));
                let summary = format!(
                    "Incident {} escalated: exact resource budget cap exceeded during reproduction ({})",
                    request.signal.incident_id, esc.summary
                );
                let handoff = build_handoff(
                    "blocked",
                    &summary,
                    vec!["Review budget escalation before continuing remediation".to_string()],
                    rejected_hypotheses,
                );
                return Ok(finalize_postmortem(
                    &request,
                    RemediationOutcomeStatus::EscalatedForHumanDecision,
                    capsule_digest,
                    reproduction,
                    RunState::Blocked,
                    None,
                    None,
                    meter_receipt,
                    handoff,
                    summary,
                ));
            }

            if repro_status == ReproductionStatus::Reproduced {
                break;
            }
            rejected_hypotheses.push(RejectedHypothesisRecord {
                hypothesis_id: format!("repro_attempt_{attempt}"),
                summary: format!("reproduction attempt {attempt}"),
                failure_reason: format!("{repro_status:?}: {repro_notes}"),
                evidence_refs: Vec::new(),
                recorded_at: Utc::now(),
            });
        }

        let reproduction = CounterexampleReproduction {
            attempt_count: attempts_run,
            max_attempts: max_repro,
            status: repro_status,
            reproducer_ref: format!("repro:{}", request.signal.incident_id),
            counterexample_digest: repro_digest.clone(),
            notes: repro_notes.clone(),
        };

        if repro_status != ReproductionStatus::Reproduced {
            let meter_receipt = meter.finalize_receipt(request.budget_cap.as_ref());
            let summary = format!(
                "Incident {} escalated: counterexample not reproduced after {attempts_run}/{max_repro} bounded attempts ({repro_status:?})",
                request.signal.incident_id
            );
            let handoff = build_handoff(
                "blocked",
                &summary,
                vec![
                    "Supply minimal deterministic counterexample or approve manual mitigation"
                        .to_string(),
                ],
                rejected_hypotheses,
            );
            return Ok(finalize_postmortem(
                &request,
                RemediationOutcomeStatus::EscalatedForHumanDecision,
                capsule_digest,
                reproduction,
                RunState::Blocked,
                None,
                None,
                meter_receipt,
                handoff,
                summary,
            ));
        }

        // Step 3: Execute scoped fix and authoritative `decapod validate` + proof via GovernedRunEngine.
        let mut governed_req = request.run_request.clone();
        if governed_req.resource_budget_cap.is_none() {
            governed_req.resource_budget_cap = request.budget_cap.clone();
        }
        let outcome = engine.run(governed_req);
        let meter_receipt = meter.finalize_receipt(request.budget_cap.as_ref());

        match outcome {
            Ok(RunOutcome::Ready(snapshot)) => {
                let val_ref = snapshot
                    .validation
                    .as_ref()
                    .map(|v| v.reference.as_str().to_string());
                let proof_ref = snapshot
                    .proof
                    .as_ref()
                    .map(|p| p.reference.as_str().to_string());
                let summary = format!(
                    "Incident {} fix validated with authoritative Decapod proof; rollback plan remains non-self-approved for operator review",
                    request.signal.incident_id
                );
                Ok(finalize_postmortem(
                    &request,
                    RemediationOutcomeStatus::ValidatedFixReadyForReview,
                    capsule_digest,
                    reproduction,
                    snapshot.state,
                    val_ref,
                    proof_ref,
                    meter_receipt,
                    None,
                    summary,
                ))
            }
            Ok(RunOutcome::Blocked(snapshot)) => {
                let summary = format!(
                    "Incident {} remediation blocked by governance gate: {:?}",
                    request.signal.incident_id, snapshot.blocked
                );
                let handoff = build_handoff(
                    "blocked",
                    &summary,
                    vec![format!("Resolve governance gate: {:?}", snapshot.blocked)],
                    rejected_hypotheses,
                );
                Ok(finalize_postmortem(
                    &request,
                    RemediationOutcomeStatus::EscalatedForHumanDecision,
                    capsule_digest,
                    reproduction,
                    snapshot.state,
                    snapshot
                        .validation
                        .as_ref()
                        .map(|v| v.reference.as_str().to_string()),
                    None,
                    meter_receipt,
                    handoff,
                    summary,
                ))
            }
            Ok(RunOutcome::Failed(snapshot)) => {
                let summary = format!(
                    "Incident {} remediation failed closed: {:?}",
                    request.signal.incident_id, snapshot.failure
                );
                let handoff = build_handoff(
                    "failed",
                    &summary,
                    vec![format!(
                        "Inspect remediation failure: {:?}",
                        snapshot.failure
                    )],
                    rejected_hypotheses,
                );
                Ok(finalize_postmortem(
                    &request,
                    RemediationOutcomeStatus::FailedClosed,
                    capsule_digest,
                    reproduction,
                    snapshot.state,
                    snapshot
                        .validation
                        .as_ref()
                        .map(|v| v.reference.as_str().to_string()),
                    None,
                    meter_receipt,
                    handoff,
                    summary,
                ))
            }
            Ok(RunOutcome::Cancelled(snapshot)) => {
                let summary = format!(
                    "Incident {} remediation cancelled cooperatively: {:?}",
                    request.signal.incident_id, snapshot.cancellation
                );
                let handoff = build_handoff(
                    "cancelled",
                    &summary,
                    vec!["Resume or discard cancelled remediation branch".to_string()],
                    rejected_hypotheses,
                );
                Ok(finalize_postmortem(
                    &request,
                    RemediationOutcomeStatus::EscalatedForHumanDecision,
                    capsule_digest,
                    reproduction,
                    snapshot.state,
                    None,
                    None,
                    meter_receipt,
                    handoff,
                    summary,
                ))
            }
            Ok(RunOutcome::HandedOff {
                terminal_state,
                snapshot,
            }) => {
                let summary = format!(
                    "Incident {} remediation handed off cleanly from terminal state {:?}",
                    request.signal.incident_id, terminal_state
                );
                let handoff = build_handoff(
                    "handed_off",
                    &summary,
                    vec!["Resume or review handed-off remediation custody".to_string()],
                    rejected_hypotheses,
                );
                Ok(finalize_postmortem(
                    &request,
                    RemediationOutcomeStatus::EscalatedForHumanDecision,
                    capsule_digest,
                    reproduction,
                    snapshot.state,
                    snapshot
                        .validation
                        .as_ref()
                        .map(|v| v.reference.as_str().to_string()),
                    None,
                    meter_receipt,
                    handoff,
                    summary,
                ))
            }
            Err(err) => {
                let summary = format!(
                    "Incident {} remediation failed closed on run engine error: {err}",
                    request.signal.incident_id
                );
                let handoff = build_handoff(
                    "failed",
                    &summary,
                    vec![format!("Repair run request/custody error: {err}")],
                    rejected_hypotheses,
                );
                Ok(finalize_postmortem(
                    &request,
                    RemediationOutcomeStatus::FailedClosed,
                    capsule_digest,
                    reproduction,
                    RunState::Failed,
                    None,
                    None,
                    meter_receipt,
                    handoff,
                    summary,
                ))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_postmortem(
    request: &RemediationRunRequest,
    status: RemediationOutcomeStatus,
    inquisition_capsule_digest: Option<String>,
    reproduction: CounterexampleReproduction,
    governed_run_state: RunState,
    authoritative_validation_ref: Option<String>,
    authoritative_proof_ref: Option<String>,
    resource_meter: ResourceMeterReceipt,
    handoff_envelope: Option<HandoffEnvelopeV2>,
    summary: String,
) -> RemediationPostmortemReceipt {
    let lesson_id = format!("les_{}", ulid::Ulid::new().to_string().to_lowercase());
    let mut evidence_refs = request.root_cause.warrant_evidence_refs.clone();
    if let Some(ref d) = reproduction.counterexample_digest {
        evidence_refs.push(format!("counterexample:{d}"));
    }
    if let Some(ref v) = authoritative_validation_ref {
        evidence_refs.push(format!("validation:{v}"));
    }
    if let Some(ref p) = authoritative_proof_ref {
        evidence_refs.push(format!("proof:{p}"));
    }
    evidence_refs.sort();
    evidence_refs.dedup();

    let lesson_proposal = InstitutionalLessonProposal {
        schema_version: INSTITUTIONAL_LESSON_SCHEMA_VERSION.to_string(),
        lesson_id: lesson_id.clone(),
        incident_id: request.signal.incident_id.clone(),
        root_cause_summary: format!(
            "{:?} on {} ({}): {}",
            request.root_cause.attribution_kind,
            request.signal.service,
            request.signal.environment,
            redact_secrets(&request.signal.symptom_summary)
        ),
        preventive_guardrails: vec![
            "Retain deterministic counterexample test in repository proof suite".to_string(),
            "Verify affected paths through decapod validate prior to release".to_string(),
        ],
        evidence_refs,
        commit_sha: request.signal.observed_commit_sha.clone(),
        validation_receipt_digest: authoritative_validation_ref.clone(),
        proposed_only: true,
    };

    let priority = match request.signal.severity {
        IncidentSeverity::Sev1Critical | IncidentSeverity::Sev2High => "high",
        IncidentSeverity::Sev3Medium => "medium",
        IncidentSeverity::Sev4Low => "low",
    };
    let regression_task_proposal = RegressionTaskProposal {
        proposal_id: format!("reg_{}", ulid::Ulid::new().to_string().to_lowercase()),
        title: format!(
            "Add permanent regression guard for incident {} ({})",
            request.signal.incident_id, request.signal.service
        ),
        target_paths: request.root_cause.affected_paths.clone(),
        reproducer_ref: reproduction.reproducer_ref.clone(),
        linked_lesson_id: lesson_id,
        priority: priority.to_string(),
    };

    let mut receipt = RemediationPostmortemReceipt {
        schema_version: REMEDIATION_RUN_SCHEMA_VERSION.to_string(),
        receipt_id: format!("rem_{}", ulid::Ulid::new().to_string().to_lowercase()),
        run_id: request.run_request.run_id.as_str().to_string(),
        incident_id: request.signal.incident_id.clone(),
        signal_id: request.signal.signal_id.clone(),
        status,
        root_cause_kind: request.root_cause.attribution_kind,
        inquisition_capsule_digest,
        reproduction,
        governed_run_state,
        authoritative_validation_ref,
        authoritative_proof_ref,
        rollback_plan: request.rollback_plan.clone(),
        self_approved_rollback: false,
        self_approved_completion: false,
        lesson_proposal,
        regression_task_proposal,
        resource_meter,
        handoff_envelope,
        summary: redact_secrets(&summary),
        receipt_digest: String::new(),
        completed_at: Utc::now(),
    };
    receipt.receipt_digest = receipt.compute_digest();
    receipt
}
