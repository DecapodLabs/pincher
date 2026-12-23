//! Versioned, host-facing contract for one Decapod-governed Pincher run.
//!
//! This module deliberately contains no provider, transport, persistence, or UI
//! implementation.  It is the narrow boundary between a host such as Amnion,
//! the Pincher loop, and the Decapod control plane.

use crate::host_contract::{
    HANDOFF_ENVELOPE_V2_SCHEMA_VERSION, HandoffEnvelopeV2, InquisitionContextCapsule,
    RejectedHypothesisRecord, redact_secrets,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use thiserror::Error;

/// Canonical schema version for exact-integer resource metering receipts (#42).
pub const RESOURCE_METER_RECEIPT_SCHEMA_VERSION: &str = "decapod.resource-meter-receipt.v1";

/// Maximum attempts any single work class may configure in [`RetryPolicy`].
/// Enforces the explicit non-goal of no unbounded retries.
pub const MAX_BOUNDED_RETRY_ATTEMPTS: u32 = 8;

/// Maximum entries retained in an in-memory [`IdempotencyLedger`].
pub const MAX_IDEMPOTENCY_LEDGER_ENTRIES: usize = 1024;

/// Stable identifier for the first host contract.
pub const GOVERNED_RUN_CONTRACT_ID: &str = "pincher.governed-run";
/// Version of [`GOVERNED_RUN_CONTRACT_ID`].
pub const GOVERNED_RUN_CONTRACT_VERSION: &str = "1.0.0";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractIdentity {
    pub id: String,
    pub version: String,
}

impl ContractIdentity {
    pub fn v1() -> Self {
        Self {
            id: GOVERNED_RUN_CONTRACT_ID.to_string(),
            version: GOVERNED_RUN_CONTRACT_VERSION.to_string(),
        }
    }

    fn is_supported(&self) -> bool {
        self.id == GOVERNED_RUN_CONTRACT_ID && self.version == GOVERNED_RUN_CONTRACT_VERSION
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContractError {
    #[error("{field} reference must not be empty")]
    EmptyReference { field: &'static str },
}

macro_rules! public_reference {
    ($name:ident, $field:literal) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, ContractError> {
                let value = value.into();
                if value.trim().is_empty() {
                    return Err(ContractError::EmptyReference { field: $field });
                }
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }
    };
}

public_reference!(RunId, "run_id");
public_reference!(IntentId, "intent_id");
public_reference!(SessionRef, "session");
public_reference!(TaskRef, "task");
public_reference!(WorkUnitRef, "work_unit");
public_reference!(RepositoryRef, "repository");
public_reference!(WorkspaceRef, "workspace");
public_reference!(CustodyReceiptRef, "custody_receipt");
public_reference!(ContextEvidenceRef, "context_evidence");
public_reference!(ApprovalInterlockRef, "approval_interlock");
public_reference!(ApprovalEvidenceRef, "approval_evidence");
public_reference!(ValidationEvidenceRef, "validation_evidence");
public_reference!(ProofEvidenceRef, "proof_evidence");
public_reference!(ProviderProposalRef, "provider_proposal");
public_reference!(CorrelationId, "correlation_id");
public_reference!(IdempotencyKey, "idempotency_key");
public_reference!(EventId, "event_id");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CustodyBinding {
    pub session: Option<SessionRef>,
    pub task: Option<TaskRef>,
    pub work_unit: Option<WorkUnitRef>,
    pub repository: Option<RepositoryRef>,
    pub workspace: Option<WorkspaceRef>,
}

impl CustodyBinding {
    pub fn complete(
        session: SessionRef,
        task: TaskRef,
        work_unit: WorkUnitRef,
        repository: RepositoryRef,
        workspace: WorkspaceRef,
    ) -> Self {
        Self {
            session: Some(session),
            task: Some(task),
            work_unit: Some(work_unit),
            repository: Some(repository),
            workspace: Some(workspace),
        }
    }

    fn missing_fields(&self) -> Vec<CustodyField> {
        let mut missing = Vec::new();
        if self.session.is_none() {
            missing.push(CustodyField::Session);
        }
        if self.task.is_none() {
            missing.push(CustodyField::Task);
        }
        if self.work_unit.is_none() {
            missing.push(CustodyField::WorkUnit);
        }
        if self.repository.is_none() {
            missing.push(CustodyField::Repository);
        }
        if self.workspace.is_none() {
            missing.push(CustodyField::Workspace);
        }
        missing
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustodyField {
    Session,
    Task,
    WorkUnit,
    Repository,
    Workspace,
}

/// Optional cross-repo input precondition verified via Decapod BEFORE `Executing` (#40).
///
/// Hard non-spoofing invariant: an upstream repo's verified receipt acts strictly as an
/// input precondition and NEVER modifies single-repository [`CustodyBinding`], NEVER
/// grants downstream readiness, and NEVER weakens downstream validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossRepoPrecondition {
    pub upstream_repo_id: String,
    pub upstream_receipt_digest: String,
    pub correlation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_check: Option<String>,
}

impl CrossRepoPrecondition {
    pub fn new(
        upstream_repo_id: impl Into<String>,
        upstream_receipt_digest: impl Into<String>,
        correlation_id: impl Into<String>,
    ) -> Self {
        Self {
            upstream_repo_id: upstream_repo_id.into(),
            upstream_receipt_digest: upstream_receipt_digest.into(),
            correlation_id: correlation_id.into(),
            upstream_commit_sha: None,
            artifact_ref: None,
            required_check: None,
        }
    }

    pub fn with_upstream_commit_sha(mut self, commit_sha: impl Into<String>) -> Self {
        self.upstream_commit_sha = Some(commit_sha.into());
        self
    }

    pub fn with_artifact_ref(mut self, artifact_ref: impl Into<String>) -> Self {
        self.artifact_ref = Some(artifact_ref.into());
        self
    }

    pub fn with_required_check(mut self, check: impl Into<String>) -> Self {
        self.required_check = Some(check.into());
        self
    }

    /// Canonical Decapod federated provenance reference (`xrepo:<repo>:receipt:<digest>`).
    pub fn canonical_xrepo_ref(&self) -> String {
        format!(
            "xrepo:{}:receipt:{}",
            self.upstream_repo_id.trim(),
            self.upstream_receipt_digest.trim()
        )
    }

    /// Validate required fields fail-closed.
    pub fn validate(&self) -> Result<(), String> {
        if self.upstream_repo_id.trim().is_empty() {
            return Err("upstream_repo_id must not be empty".to_string());
        }
        if self.upstream_receipt_digest.trim().is_empty() {
            return Err("upstream_receipt_digest must not be empty".to_string());
        }
        if self.correlation_id.trim().is_empty() {
            return Err("correlation_id must not be empty".to_string());
        }
        Ok(())
    }
}

/// Truthful verification outcome for one [`CrossRepoPrecondition`] (#40).
/// Abstentions and conflicts are preserved explicitly and NEVER coerced to allow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CrossRepoPreconditionOutcome {
    Verified {
        precondition: CrossRepoPrecondition,
        upstream_ref: String,
        verified_at: DateTime<Utc>,
        /// Always `false`: verified upstream preconditions NEVER grant downstream authority.
        grants_downstream_authority: bool,
    },
    Failed {
        precondition: CrossRepoPrecondition,
        code: String,
        reason: String,
    },
    Conflict {
        precondition: CrossRepoPrecondition,
        code: String,
        reason: String,
        conflicting_refs: Vec<String>,
    },
    Abstained {
        precondition: CrossRepoPrecondition,
        code: String,
        reason: String,
    },
}

impl CrossRepoPreconditionOutcome {
    pub fn is_verified(&self) -> bool {
        matches!(
            self,
            Self::Verified {
                grants_downstream_authority: false,
                ..
            }
        )
    }

    pub fn precondition(&self) -> &CrossRepoPrecondition {
        match self {
            Self::Verified { precondition, .. }
            | Self::Failed { precondition, .. }
            | Self::Conflict { precondition, .. }
            | Self::Abstained { precondition, .. } => precondition,
        }
    }
}

/// Aggregated fail-closed evaluation of all declared [`CrossRepoPrecondition`]s (#40).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossRepoPreconditionEvaluation {
    pub outcomes: Vec<CrossRepoPreconditionOutcome>,
    pub all_satisfied: bool,
    pub has_conflicts: bool,
    pub has_abstentions: bool,
    /// Always `false`: upstream verification NEVER substitutes for downstream validation.
    pub grants_downstream_authority: bool,
}

/// Evaluate declared cross-repo preconditions fail-closed before execution (#40).
///
/// Guarantees:
/// - Invalid/empty fields fail closed as `Failed`.
/// - Conflicting declarations for the same `(upstream_repo_id, correlation_id)` or
///   `(upstream_repo_id, artifact_ref)` / `(upstream_repo_id, required_check)` surface
///   as `Conflict` without invoking the verifier or defaulting to allow.
/// - Unsupported/unavailable control-plane checks preserve explicit `Abstained`.
/// - Any verifier attempting to set `grants_downstream_authority = true` is rejected
///   fail-closed (`CROSS_REPO_AUTHORITY_SPOOFING_DENIED`).
pub fn evaluate_cross_repo_preconditions<F>(
    preconditions: &[CrossRepoPrecondition],
    verifier: F,
) -> CrossRepoPreconditionEvaluation
where
    F: Fn(&CrossRepoPrecondition) -> Result<CrossRepoPreconditionOutcome, DecapodPortError>,
{
    if preconditions.is_empty() {
        return CrossRepoPreconditionEvaluation {
            outcomes: Vec::new(),
            all_satisfied: true,
            has_conflicts: false,
            has_abstentions: false,
            grants_downstream_authority: false,
        };
    }

    // Detect intra-request conflicts before calling external verifiers.
    let mut by_scope_key: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, pre) in preconditions.iter().enumerate() {
        let corr_key = format!(
            "corr:{}::{}",
            pre.upstream_repo_id.trim(),
            pre.correlation_id.trim()
        );
        by_scope_key.entry(corr_key).or_default().push(idx);
        if let Some(ref art) = pre.artifact_ref
            && !art.trim().is_empty()
        {
            let art_key = format!("art:{}::{}", pre.upstream_repo_id.trim(), art.trim());
            by_scope_key.entry(art_key).or_default().push(idx);
        }
        if let Some(ref chk) = pre.required_check
            && !chk.trim().is_empty()
        {
            let chk_key = format!("chk:{}::{}", pre.upstream_repo_id.trim(), chk.trim());
            by_scope_key.entry(chk_key).or_default().push(idx);
        }
    }

    let mut conflict_map: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for indices in by_scope_key.values() {
        if indices.len() < 2 {
            continue;
        }
        let first = &preconditions[indices[0]];
        let diverges = indices.iter().skip(1).any(|&i| {
            let other = &preconditions[i];
            other.upstream_receipt_digest.trim() != first.upstream_receipt_digest.trim()
                || other.upstream_commit_sha.as_deref().map(str::trim)
                    != first.upstream_commit_sha.as_deref().map(str::trim)
        });
        if diverges {
            let refs: Vec<String> = indices
                .iter()
                .map(|&i| preconditions[i].canonical_xrepo_ref())
                .collect();
            for &i in indices {
                conflict_map
                    .entry(i)
                    .or_default()
                    .extend(refs.iter().cloned());
            }
        }
    }

    let mut outcomes = Vec::with_capacity(preconditions.len());
    for (idx, pre) in preconditions.iter().enumerate() {
        if let Err(msg) = pre.validate() {
            outcomes.push(CrossRepoPreconditionOutcome::Failed {
                precondition: pre.clone(),
                code: "INVALID_CROSS_REPO_PRECONDITION".to_string(),
                reason: msg,
            });
            continue;
        }
        if let Some(mut refs) = conflict_map.remove(&idx) {
            refs.sort();
            refs.dedup();
            outcomes.push(CrossRepoPreconditionOutcome::Conflict {
                precondition: pre.clone(),
                code: "CROSS_REPO_PRECONDITION_CONFLICT".to_string(),
                reason: format!(
                    "conflicting upstream precondition declarations for `{}` ({})",
                    pre.upstream_repo_id,
                    refs.join(" vs ")
                ),
                conflicting_refs: refs,
            });
            continue;
        }
        match verifier(pre) {
            Ok(CrossRepoPreconditionOutcome::Verified {
                precondition,
                upstream_ref,
                verified_at,
                grants_downstream_authority,
            }) => {
                if grants_downstream_authority {
                    outcomes.push(CrossRepoPreconditionOutcome::Failed {
                        precondition,
                        code: "CROSS_REPO_AUTHORITY_SPOOFING_DENIED".to_string(),
                        reason: "upstream precondition attempted to claim grants_downstream_authority=true".to_string(),
                    });
                } else {
                    outcomes.push(CrossRepoPreconditionOutcome::Verified {
                        precondition,
                        upstream_ref,
                        verified_at,
                        grants_downstream_authority: false,
                    });
                }
            }
            Ok(other) => outcomes.push(other),
            Err(DecapodPortError::Unsupported { remediation, .. }) => {
                outcomes.push(CrossRepoPreconditionOutcome::Abstained {
                    precondition: pre.clone(),
                    code: "CROSS_REPO_PRECONDITION_UNSUPPORTED".to_string(),
                    reason: remediation.action,
                });
            }
            Err(DecapodPortError::ContextUnavailable { reason }) => {
                outcomes.push(CrossRepoPreconditionOutcome::Abstained {
                    precondition: pre.clone(),
                    code: "CROSS_REPO_UPSTREAM_UNAVAILABLE".to_string(),
                    reason,
                });
            }
            Err(err) => {
                outcomes.push(CrossRepoPreconditionOutcome::Failed {
                    precondition: pre.clone(),
                    code: "CROSS_REPO_PRECONDITION_ERROR".to_string(),
                    reason: err.to_string(),
                });
            }
        }
    }

    let has_conflicts = outcomes
        .iter()
        .any(|o| matches!(o, CrossRepoPreconditionOutcome::Conflict { .. }));
    let has_abstentions = outcomes
        .iter()
        .any(|o| matches!(o, CrossRepoPreconditionOutcome::Abstained { .. }));
    let all_satisfied = outcomes
        .iter()
        .all(CrossRepoPreconditionOutcome::is_verified);

    CrossRepoPreconditionEvaluation {
        outcomes,
        all_satisfied,
        has_conflicts,
        has_abstentions,
        grants_downstream_authority: false,
    }
}

/// Receipt returned when emitting a `decapod.handoff-envelope.v2` packet to Decapod (#40).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffEmissionReceipt {
    pub envelope_id: String,
    pub envelope_digest: String,
    pub emitted_via_rpc: bool,
    pub rpc_op: String,
    pub note: String,
}

// ---------------------------------------------------------------------------
// Exact-integer resource metering receipts & local budget-cap escalation (#42)
// ---------------------------------------------------------------------------

/// Exact-integer serialization contract for [`MeteredValue<T>`] (#42).
///
/// - `u64` serializes as a standard JSON unsigned integer and accepts JSON `u64`
///   or an exact base-10 unsigned string.
/// - `u128` serializes as a canonical base-10 decimal string so `serde_json`
///   (including `serde_json::Value` and tagged enum objects without
///   `arbitrary_precision`) and IEEE-754 JSON consumers preserve all 128 bits
///   losslessly, and accepts either a JSON integer or an exact base-10 decimal
///   string.
pub trait ExactMeterInt: Copy + Eq + Sized {
    fn serialize_meter_int<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error>;
    fn deserialize_meter_int<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error>;
}

impl ExactMeterInt for u64 {
    fn serialize_meter_int<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(*self)
    }

    fn deserialize_meter_int<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct U64Visitor;
        impl<'de> serde::de::Visitor<'de> for U64Visitor {
            type Value = u64;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an exact unsigned 64-bit integer or base-10 string")
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(v)
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u64::try_from(v)
                    .map_err(|_| E::custom(format!("negative integer {v} invalid for exact u64")))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                v.parse::<u64>()
                    .map_err(|e| E::custom(format!("invalid exact u64 string '{v}': {e}")))
            }
        }
        deserializer.deserialize_any(U64Visitor)
    }
}

impl ExactMeterInt for u128 {
    fn serialize_meter_int<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }

    fn deserialize_meter_int<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct U128Visitor;
        impl<'de> serde::de::Visitor<'de> for U128Visitor {
            type Value = u128;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an exact unsigned 128-bit integer or base-10 string")
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                Ok(u128::from(v))
            }
            fn visit_u128<E: serde::de::Error>(self, v: u128) -> Result<Self::Value, E> {
                Ok(v)
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u128::try_from(v)
                    .map_err(|_| E::custom(format!("negative integer {v} invalid for exact u128")))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                v.parse::<u128>()
                    .map_err(|e| E::custom(format!("invalid exact u128 string '{v}': {e}")))
            }
        }
        deserializer.deserialize_any(U128Visitor)
    }
}

struct MeterIntSerialize<'a, T: ExactMeterInt>(&'a T);
impl<T: ExactMeterInt> Serialize for MeterIntSerialize<'_, T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize_meter_int(serializer)
    }
}

struct MeterIntDeserialize<T: ExactMeterInt>(T);
impl<'de, T: ExactMeterInt> Deserialize<'de> for MeterIntDeserialize<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize_meter_int(deserializer).map(Self)
    }
}

mod exact_u128_serde {
    use super::ExactMeterInt;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(val: &u128, serializer: S) -> Result<S::Ok, S::Error> {
        val.serialize_meter_int(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u128, D::Error> {
        u128::deserialize_meter_int(deserializer)
    }
}

mod exact_opt_u128_serde {
    use super::{MeterIntDeserialize, MeterIntSerialize};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(val: &Option<u128>, serializer: S) -> Result<S::Ok, S::Error> {
        match val {
            Some(v) => serializer.serialize_some(&MeterIntSerialize(v)),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<u128>, D::Error> {
        let opt = Option::<MeterIntDeserialize<u128>>::deserialize(deserializer)?;
        Ok(opt.map(|wrapped| wrapped.0))
    }
}

/// Truthful exact-integer counter state (#42, #60).
///
/// Guarantees ZERO floating-point drift and NEVER coerces unobserved,
/// incomplete, estimated, or overflowed counters to silent `0` or measured truth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeteredValue<T> {
    Observed { value: T },
    Estimated { value: T, basis: String },
    Incomplete { partial_value: T, reason: String },
    Unobserved { reason: String },
    Overflow { reason: String },
}

impl<T: ExactMeterInt> Serialize for MeteredValue<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            Self::Observed { value } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("status", "observed")?;
                map.serialize_entry("value", &MeterIntSerialize(value))?;
                map.end()
            }
            Self::Estimated { value, basis } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("status", "estimated")?;
                map.serialize_entry("value", &MeterIntSerialize(value))?;
                map.serialize_entry("basis", basis)?;
                map.end()
            }
            Self::Incomplete {
                partial_value,
                reason,
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("status", "incomplete")?;
                map.serialize_entry("partial_value", &MeterIntSerialize(partial_value))?;
                map.serialize_entry("reason", reason)?;
                map.end()
            }
            Self::Unobserved { reason } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("status", "unobserved")?;
                map.serialize_entry("reason", reason)?;
                map.end()
            }
            Self::Overflow { reason } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("status", "overflow")?;
                map.serialize_entry("reason", reason)?;
                map.end()
            }
        }
    }
}

impl<'de, T: ExactMeterInt> Deserialize<'de> for MeteredValue<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MeteredValueVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: ExactMeterInt> serde::de::Visitor<'de> for MeteredValueVisitor<T> {
            type Value = MeteredValue<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a tagged MeteredValue object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut status: Option<String> = None;
                let mut value: Option<T> = None;
                let mut basis: Option<String> = None;
                let mut partial_value: Option<T> = None;
                let mut reason: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "status" => {
                            if status.is_some() {
                                return Err(serde::de::Error::duplicate_field("status"));
                            }
                            status = Some(map.next_value()?);
                        }
                        "value" => {
                            if value.is_some() {
                                return Err(serde::de::Error::duplicate_field("value"));
                            }
                            let parsed: MeterIntDeserialize<T> = map.next_value()?;
                            value = Some(parsed.0);
                        }
                        "basis" => {
                            if basis.is_some() {
                                return Err(serde::de::Error::duplicate_field("basis"));
                            }
                            basis = Some(map.next_value()?);
                        }
                        "partial_value" => {
                            if partial_value.is_some() {
                                return Err(serde::de::Error::duplicate_field("partial_value"));
                            }
                            let parsed: MeterIntDeserialize<T> = map.next_value()?;
                            partial_value = Some(parsed.0);
                        }
                        "reason" => {
                            if reason.is_some() {
                                return Err(serde::de::Error::duplicate_field("reason"));
                            }
                            reason = Some(map.next_value()?);
                        }
                        _ => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }

                let status = status.ok_or_else(|| serde::de::Error::missing_field("status"))?;
                match status.as_str() {
                    "observed" => Ok(MeteredValue::Observed {
                        value: value.ok_or_else(|| serde::de::Error::missing_field("value"))?,
                    }),
                    "estimated" => Ok(MeteredValue::Estimated {
                        value: value.ok_or_else(|| serde::de::Error::missing_field("value"))?,
                        basis: basis.ok_or_else(|| serde::de::Error::missing_field("basis"))?,
                    }),
                    "incomplete" => Ok(MeteredValue::Incomplete {
                        partial_value: partial_value
                            .ok_or_else(|| serde::de::Error::missing_field("partial_value"))?,
                        reason: reason.ok_or_else(|| serde::de::Error::missing_field("reason"))?,
                    }),
                    "unobserved" => Ok(MeteredValue::Unobserved {
                        reason: reason.ok_or_else(|| serde::de::Error::missing_field("reason"))?,
                    }),
                    "overflow" => Ok(MeteredValue::Overflow {
                        reason: reason.ok_or_else(|| serde::de::Error::missing_field("reason"))?,
                    }),
                    other => Err(serde::de::Error::unknown_variant(
                        other,
                        &[
                            "observed",
                            "estimated",
                            "incomplete",
                            "unobserved",
                            "overflow",
                        ],
                    )),
                }
            }
        }

        deserializer.deserialize_map(MeteredValueVisitor(std::marker::PhantomData))
    }
}

impl<T: Copy> MeteredValue<T> {
    pub fn observed(value: T) -> Self {
        Self::Observed { value }
    }

    pub fn estimated(value: T, basis: impl Into<String>) -> Self {
        Self::Estimated {
            value,
            basis: basis.into(),
        }
    }

    pub fn unobserved(reason: impl Into<String>) -> Self {
        Self::Unobserved {
            reason: reason.into(),
        }
    }

    pub fn incomplete(partial_value: T, reason: impl Into<String>) -> Self {
        Self::Incomplete {
            partial_value,
            reason: reason.into(),
        }
    }

    /// Record that an expected observation sample was missing/unavailable.
    pub fn mark_unobserved(&mut self, missing_reason: impl Into<String>) {
        let r = missing_reason.into();
        match self {
            Self::Observed { value } => {
                *self = Self::Incomplete {
                    partial_value: *value,
                    reason: r,
                };
            }
            Self::Estimated { value, basis } => {
                let prev_basis = basis.clone();
                *self = Self::Incomplete {
                    partial_value: *value,
                    reason: format!("estimated ({prev_basis}); {r}"),
                };
            }
            Self::Incomplete { .. } | Self::Unobserved { .. } | Self::Overflow { .. } => {}
        }
    }

    /// Return the exact measured value ONLY when `Observed` (NEVER `Estimated` or `Incomplete`).
    pub fn exact_observed(&self) -> Option<T> {
        match self {
            Self::Observed { value } => Some(*value),
            _ => None,
        }
    }

    /// Return `(value, basis)` ONLY when `Estimated`.
    pub fn estimated_value(&self) -> Option<(T, &str)> {
        match self {
            Self::Estimated { value, basis } => Some((*value, basis.as_str())),
            _ => None,
        }
    }

    pub fn observed_or_partial(&self) -> Option<T> {
        match self {
            Self::Observed { value } => Some(*value),
            Self::Incomplete { partial_value, .. } => Some(*partial_value),
            Self::Estimated { .. } | Self::Unobserved { .. } | Self::Overflow { .. } => None,
        }
    }

    pub fn is_estimated(&self) -> bool {
        matches!(self, Self::Estimated { .. })
    }

    pub fn is_overflow(&self) -> bool {
        matches!(self, Self::Overflow { .. })
    }

    pub fn is_complete(&self) -> bool {
        matches!(self, Self::Observed { .. })
    }
}

impl MeteredValue<u64> {
    /// Add an exact observed `u64` delta using checked integer arithmetic.
    /// Transitions cleanly to `Overflow` if `u64::MAX` would be exceeded.
    pub fn add_observed(&mut self, delta: u64) {
        match self {
            Self::Observed { value } => match value.checked_add(delta) {
                Some(sum) => *value = sum,
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: u64 counter overflow adding {delta} to {value}"
                        ),
                    };
                }
            },
            Self::Estimated { value, basis } => match value.checked_add(delta) {
                Some(sum) => {
                    *value = sum;
                    if !basis.contains("combined with observed delta") {
                        basis.push_str("; combined with observed delta");
                    }
                }
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: estimated u64 counter overflow adding {delta} to {value}"
                        ),
                    };
                }
            },
            Self::Incomplete {
                partial_value,
                reason,
            } => match partial_value.checked_add(delta) {
                Some(sum) => *partial_value = sum,
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: incomplete u64 counter overflow ({reason})"
                        ),
                    };
                }
            },
            Self::Unobserved { reason } => {
                let prev_reason = reason.clone();
                *self = Self::Incomplete {
                    partial_value: delta,
                    reason: format!("partially unobserved: {prev_reason}"),
                };
            }
            Self::Overflow { .. } => {}
        }
    }

    /// Add an estimated `u64` delta without ever upgrading the counter to `Observed`.
    pub fn add_estimated(&mut self, delta: u64, estimate_basis: impl Into<String>) {
        let basis_str = estimate_basis.into();
        match self {
            Self::Observed { value } => match value.checked_add(delta) {
                Some(sum) => {
                    *self = Self::Estimated {
                        value: sum,
                        basis: format!("observed plus estimate ({basis_str})"),
                    };
                }
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: u64 overflow adding estimate {delta} to {value}"
                        ),
                    };
                }
            },
            Self::Estimated { value, basis } => match value.checked_add(delta) {
                Some(sum) => {
                    *value = sum;
                    if !basis.contains(&basis_str) {
                        basis.push_str("; ");
                        basis.push_str(&basis_str);
                    }
                }
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: estimated u64 overflow adding {delta} to {value}"
                        ),
                    };
                }
            },
            Self::Incomplete {
                partial_value,
                reason,
            } => match partial_value.checked_add(delta) {
                Some(sum) => {
                    let prev_reason = reason.clone();
                    *self = Self::Estimated {
                        value: sum,
                        basis: format!("incomplete ({prev_reason}) plus estimate ({basis_str})"),
                    };
                }
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: incomplete u64 overflow adding estimate ({reason})"
                        ),
                    };
                }
            },
            Self::Unobserved { .. } => {
                *self = Self::Estimated {
                    value: delta,
                    basis: basis_str,
                };
            }
            Self::Overflow { .. } => {}
        }
    }
}

impl MeteredValue<u128> {
    /// Add an exact observed `u128` delta using checked integer arithmetic.
    pub fn add_observed(&mut self, delta: u128) {
        match self {
            Self::Observed { value } => match value.checked_add(delta) {
                Some(sum) => *value = sum,
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: u128 counter overflow adding {delta} to {value}"
                        ),
                    };
                }
            },
            Self::Estimated { value, basis } => match value.checked_add(delta) {
                Some(sum) => {
                    *value = sum;
                    if !basis.contains("combined with observed delta") {
                        basis.push_str("; combined with observed delta");
                    }
                }
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: estimated u128 counter overflow adding {delta} to {value}"
                        ),
                    };
                }
            },
            Self::Incomplete {
                partial_value,
                reason,
            } => match partial_value.checked_add(delta) {
                Some(sum) => *partial_value = sum,
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: incomplete u128 counter overflow ({reason})"
                        ),
                    };
                }
            },
            Self::Unobserved { reason } => {
                let prev_reason = reason.clone();
                *self = Self::Incomplete {
                    partial_value: delta,
                    reason: format!("partially unobserved: {prev_reason}"),
                };
            }
            Self::Overflow { .. } => {}
        }
    }

    /// Add an estimated `u128` delta without ever upgrading the counter to `Observed`.
    pub fn add_estimated(&mut self, delta: u128, estimate_basis: impl Into<String>) {
        let basis_str = estimate_basis.into();
        match self {
            Self::Observed { value } => match value.checked_add(delta) {
                Some(sum) => {
                    *self = Self::Estimated {
                        value: sum,
                        basis: format!("observed plus estimate ({basis_str})"),
                    };
                }
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: u128 overflow adding estimate {delta} to {value}"
                        ),
                    };
                }
            },
            Self::Estimated { value, basis } => match value.checked_add(delta) {
                Some(sum) => {
                    *value = sum;
                    if !basis.contains(&basis_str) {
                        basis.push_str("; ");
                        basis.push_str(&basis_str);
                    }
                }
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: estimated u128 overflow adding {delta} to {value}"
                        ),
                    };
                }
            },
            Self::Incomplete {
                partial_value,
                reason,
            } => match partial_value.checked_add(delta) {
                Some(sum) => {
                    let prev_reason = reason.clone();
                    *self = Self::Estimated {
                        value: sum,
                        basis: format!("incomplete ({prev_reason}) plus estimate ({basis_str})"),
                    };
                }
                None => {
                    *self = Self::Overflow {
                        reason: format!(
                            "EXACT_METER_OVERFLOW: incomplete u128 overflow adding estimate ({reason})"
                        ),
                    };
                }
            },
            Self::Unobserved { .. } => {
                *self = Self::Estimated {
                    value: delta,
                    basis: basis_str,
                };
            }
            Self::Overflow { .. } => {}
        }
    }
}

/// Overall completeness summary across all counters in a [`ResourceMeterReceipt`] (#42).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeterCompleteness {
    Complete,
    Incomplete,
    Unobserved,
    Overflowed,
}

/// Explicit billing-basis classification separating actual billed marginal API spend,
/// bundled/included subscription allowance, illustrative list-equivalent valuations,
/// and unknown billing basis (#60).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingBasis {
    /// Usage covered by a bundled seat/subscription allowance or local resource measurement.
    /// MUST NEVER be conflated with marginal metered API spend.
    IncludedOrBundled,
    /// Actual provider-billed marginal API usage/cost backed by provider metering evidence.
    MeteredApi,
    /// Illustrative list-equivalent valuation anchored to a timestamped model/rate/currency
    /// reference. MUST NEVER be presented as actual billed marginal spend.
    IllustrativeListEquivalent,
    /// Billing basis was not reported or could not be established.
    /// MUST NEVER be coerced to zero or assumed metered spend.
    #[default]
    Unknown,
}

impl BillingBasis {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IncludedOrBundled => "included_or_bundled",
            Self::MeteredApi => "metered_api",
            Self::IllustrativeListEquivalent => "illustrative_list_equivalent",
            Self::Unknown => "unknown",
        }
    }
}

/// Timestamped rate provenance attached to [`BillingBasis::IllustrativeListEquivalent`]
/// valuations without embedding internal pricing calculation tables (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IllustrativeRateReference {
    pub model_id: String,
    pub rate_id: String,
    pub currency: String,
    pub rated_at: DateTime<Utc>,
}

impl IllustrativeRateReference {
    pub fn new(
        model_id: impl Into<String>,
        rate_id: impl Into<String>,
        currency: impl Into<String>,
        rated_at: DateTime<Utc>,
    ) -> Result<Self, String> {
        let model_id = model_id.into();
        let rate_id = rate_id.into();
        let currency = currency.into();
        if model_id.trim().is_empty() {
            return Err("ILLUSTRATIVE_RATE_INVALID: model_id must not be empty".to_string());
        }
        if rate_id.trim().is_empty() {
            return Err("ILLUSTRATIVE_RATE_INVALID: rate_id must not be empty".to_string());
        }
        if currency.trim().is_empty() {
            return Err("ILLUSTRATIVE_RATE_INVALID: currency must not be empty".to_string());
        }
        Ok(Self {
            model_id,
            rate_id,
            currency,
            rated_at,
        })
    }
}

fn deserialize_non_spending_authority_flag<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = bool::deserialize(deserializer)?;
    if val {
        Err(serde::de::Error::custom(
            "SPENDING_AUTHORITY_VIOLATION: resource/account attribution never grants spending authority",
        ))
    } else {
        Ok(false)
    }
}

/// Record of an observed account switch during a session or run (#60).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSwitchRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_account_id: Option<String>,
    pub new_account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub switched_at: DateTime<Utc>,
    pub reason: String,
}

/// Source and account attribution carried on [`ResourceMeterReceipt`] across
/// account switching, retries, and usage corrections (#60).
///
/// Strictly observational: NEVER derives spending authority from API keys,
/// account IDs, or model selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceAccountAttribution {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_provider: Option<String>,
    #[serde(default)]
    pub switch_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<AccountSwitchRecord>,
    #[serde(default)]
    pub attribution_verified: bool,
    /// Fail-closed invariant: ALWAYS `false`.
    #[serde(default, deserialize_with = "deserialize_non_spending_authority_flag")]
    pub grants_spending_authority: bool,
}

impl Default for ResourceAccountAttribution {
    fn default() -> Self {
        Self {
            account_id: None,
            harness_id: None,
            source_provider: None,
            switch_count: 0,
            switches: Vec::new(),
            attribution_verified: false,
            grants_spending_authority: false,
        }
    }
}

/// Optional vendor-neutral exact-integer micro-unit cost representation (#42, #60).
/// Uses strictly `u128` numerator and exact integer denominator (ZERO floats)
/// and carries explicit [`BillingBasis`] separation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExactMicroCost {
    pub micro_units: MeteredValue<u128>,
    #[serde(with = "exact_u128_serde")]
    pub denominator: u128,
    pub unit: String,
    #[serde(default)]
    pub billing_basis: BillingBasis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_reference: Option<IllustrativeRateReference>,
}

impl ExactMicroCost {
    /// Construct an exact-integer micro-unit cost value (`denominator` must be >= 1).
    pub fn new(
        micro_units: MeteredValue<u128>,
        denominator: u128,
        unit: impl Into<String>,
    ) -> Result<Self, String> {
        Self::with_basis(micro_units, denominator, unit, BillingBasis::Unknown, None)
    }

    /// Construct an exact-integer cost tagged with explicit [`BillingBasis`] and
    /// optional [`IllustrativeRateReference`].
    pub fn with_basis(
        micro_units: MeteredValue<u128>,
        denominator: u128,
        unit: impl Into<String>,
        billing_basis: BillingBasis,
        rate_reference: Option<IllustrativeRateReference>,
    ) -> Result<Self, String> {
        if denominator == 0 {
            return Err("EXACT_COST_INVALID_DENOMINATOR: denominator must be >= 1".to_string());
        }
        let unit_str = unit.into();
        if unit_str.trim().is_empty() {
            return Err("EXACT_COST_INVALID_UNIT: unit must not be empty".to_string());
        }
        if billing_basis == BillingBasis::IllustrativeListEquivalent && rate_reference.is_none() {
            return Err(
                "ILLUSTRATIVE_RATE_REQUIRED: illustrative_list_equivalent cost requires timestamped model/rate/currency reference"
                    .to_string(),
            );
        }
        Ok(Self {
            micro_units,
            denominator,
            unit: unit_str,
            billing_basis,
            rate_reference,
        })
    }

    /// Construct actual provider-billed marginal API spend (`BillingBasis::MeteredApi`).
    pub fn metered_api(
        micro_units: MeteredValue<u128>,
        denominator: u128,
        unit: impl Into<String>,
    ) -> Result<Self, String> {
        Self::with_basis(
            micro_units,
            denominator,
            unit,
            BillingBasis::MeteredApi,
            None,
        )
    }

    /// Construct bundled/included allowance measurement (`BillingBasis::IncludedOrBundled`).
    pub fn included_or_bundled(
        micro_units: MeteredValue<u128>,
        denominator: u128,
        unit: impl Into<String>,
    ) -> Result<Self, String> {
        Self::with_basis(
            micro_units,
            denominator,
            unit,
            BillingBasis::IncludedOrBundled,
            None,
        )
    }

    /// Construct illustrative list-equivalent estimate (`BillingBasis::IllustrativeListEquivalent`).
    pub fn illustrative_list_equivalent(
        micro_units: MeteredValue<u128>,
        denominator: u128,
        unit: impl Into<String>,
        rate_reference: IllustrativeRateReference,
    ) -> Result<Self, String> {
        Self::with_basis(
            micro_units,
            denominator,
            unit,
            BillingBasis::IllustrativeListEquivalent,
            Some(rate_reference),
        )
    }

    /// Add exact integer micro-units with checked `u128` overflow handling.
    pub fn add_micro_units(&mut self, delta: u128) {
        self.micro_units.add_observed(delta);
    }
}

/// Action taken when an optional local [`ResourceBudgetCap`] is exceeded (#42).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetCapAction {
    #[default]
    EscalateHumanDecision,
    HaltBlocked,
}

/// Optional exact-integer local budget caps for a governed run (#42).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ResourceBudgetCap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_waste_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wall_clock_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_sandbox_cpu_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_invocations: Option<u64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "exact_opt_u128_serde"
    )]
    pub max_bytes_written: Option<u128>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "exact_opt_u128_serde"
    )]
    pub max_micro_cost_units: Option<u128>,
    #[serde(default)]
    pub action: BudgetCapAction,
}

/// Structured escalation record emitted when a local [`ResourceBudgetCap`] is crossed (#42).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetCapEscalation {
    pub exceeded_dimensions: Vec<String>,
    pub action: BudgetCapAction,
    pub summary: String,
}

fn default_resource_meter_schema_version() -> String {
    RESOURCE_METER_RECEIPT_SCHEMA_VERSION.to_string()
}

/// Exact-integer resource metering receipt bound to [`CustodyBinding`] and exact
/// `(commit_sha, branch, tag)` (#42).
///
/// Guarantees:
/// - Strictly exact `u64` / `u128` counters (ZERO floating-point types or drift).
/// - Incomplete, unobserved, estimated, and overflowed counters are surfaced
///   explicitly via [`MeteredValue`] — NEVER silently reported as `0` or measured.
/// - Actual billed marginal API spend (`micro_cost`), bundled/included allowance
///   (`included_allowance_usage`), and illustrative list-equivalent estimates
///   (`illustrative_list_equivalent`) are strictly separated by [`BillingBasis`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceMeterReceipt {
    #[serde(default = "default_resource_meter_schema_version")]
    pub schema_version: String,
    pub receipt_id: String,
    pub run_id: String,
    pub custody: CustodyBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub model_id: String,
    pub provider_id: String,
    pub input_tokens: MeteredValue<u64>,
    pub output_tokens: MeteredValue<u64>,
    pub cached_input_tokens: MeteredValue<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<MeteredValue<u64>>,
    pub reasoning_tokens: MeteredValue<u64>,
    pub retry_waste_tokens: MeteredValue<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_tokens: Option<MeteredValue<u64>>,
    pub wall_clock_ms: MeteredValue<u64>,
    pub sandbox_cpu_ms: MeteredValue<u64>,
    pub bytes_read: MeteredValue<u128>,
    pub bytes_written: MeteredValue<u128>,
    pub tool_invocations: MeteredValue<u64>,
    pub retry_count: MeteredValue<u64>,
    #[serde(default)]
    pub billing_basis: BillingBasis,
    /// Actual provider-billed marginal API spend (NEVER bundled allowance or illustrative list-equivalent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub micro_cost: Option<ExactMicroCost>,
    /// Usage accounted under an included/bundled plan allowance (strictly separated from `micro_cost`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_allowance_usage: Option<ExactMicroCost>,
    /// Illustrative list-equivalent valuation with timestamped model/rate/currency provenance
    /// (strictly separated from `micro_cost`; zero internal pricing tables).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub illustrative_list_equivalent: Option<ExactMicroCost>,
    /// Observational source/account attribution across switching, retries, and corrections (#60).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_attribution: Option<ResourceAccountAttribution>,
    pub completeness: MeterCompleteness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_escalation: Option<BudgetCapEscalation>,
    pub receipt_digest: String,
    pub recorded_at: DateTime<Utc>,
}

impl ResourceMeterReceipt {
    /// Compute deterministic SHA-256 digest over all metered dimensions and custody anchors.
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "receipt_id": &self.receipt_id,
            "run_id": &self.run_id,
            "custody": &self.custody,
            "commit_sha": &self.commit_sha,
            "branch": &self.branch,
            "tag": &self.tag,
            "model_id": &self.model_id,
            "provider_id": &self.provider_id,
            "input_tokens": &self.input_tokens,
            "output_tokens": &self.output_tokens,
            "cached_input_tokens": &self.cached_input_tokens,
            "cache_write_tokens": &self.cache_write_tokens,
            "reasoning_tokens": &self.reasoning_tokens,
            "retry_waste_tokens": &self.retry_waste_tokens,
            "compaction_tokens": &self.compaction_tokens,
            "wall_clock_ms": &self.wall_clock_ms,
            "sandbox_cpu_ms": &self.sandbox_cpu_ms,
            "bytes_read": &self.bytes_read,
            "bytes_written": &self.bytes_written,
            "tool_invocations": &self.tool_invocations,
            "retry_count": &self.retry_count,
            "billing_basis": self.billing_basis,
            "micro_cost": &self.micro_cost,
            "included_allowance_usage": &self.included_allowance_usage,
            "illustrative_list_equivalent": &self.illustrative_list_equivalent,
            "account_attribution": &self.account_attribution,
            "completeness": self.completeness,
            "budget_escalation": &self.budget_escalation,
            "recorded_at": self.recorded_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }
}

/// Deterministic exact-integer accumulator producing [`ResourceMeterReceipt`]s (#42, #60).
#[derive(Debug, Clone)]
pub struct ResourceMeterAccumulator {
    pub run_id: String,
    pub custody: CustodyBinding,
    pub commit_sha: Option<String>,
    pub branch: Option<String>,
    pub tag: Option<String>,
    pub model_id: String,
    pub provider_id: String,
    pub input_tokens: MeteredValue<u64>,
    pub output_tokens: MeteredValue<u64>,
    pub cached_input_tokens: MeteredValue<u64>,
    pub cache_write_tokens: Option<MeteredValue<u64>>,
    pub reasoning_tokens: MeteredValue<u64>,
    pub retry_waste_tokens: MeteredValue<u64>,
    pub compaction_tokens: Option<MeteredValue<u64>>,
    pub wall_clock_ms: MeteredValue<u64>,
    pub sandbox_cpu_ms: MeteredValue<u64>,
    pub bytes_read: MeteredValue<u128>,
    pub bytes_written: MeteredValue<u128>,
    pub tool_invocations: MeteredValue<u64>,
    pub retry_count: MeteredValue<u64>,
    pub billing_basis: BillingBasis,
    pub micro_cost: Option<ExactMicroCost>,
    pub included_allowance_usage: Option<ExactMicroCost>,
    pub illustrative_list_equivalent: Option<ExactMicroCost>,
    pub account_attribution: Option<ResourceAccountAttribution>,
    any_provider_sample_recorded: bool,
    any_sandbox_sample_recorded: bool,
}

impl ResourceMeterAccumulator {
    pub fn new(
        run_id: impl Into<String>,
        custody: CustodyBinding,
        model_id: impl Into<String>,
        provider_id: impl Into<String>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            custody,
            commit_sha: None,
            branch: None,
            tag: None,
            model_id: model_id.into(),
            provider_id: provider_id.into(),
            input_tokens: MeteredValue::unobserved("no provider token usage observed yet"),
            output_tokens: MeteredValue::unobserved("no provider token usage observed yet"),
            cached_input_tokens: MeteredValue::unobserved(
                "no cached input token usage observed yet",
            ),
            cache_write_tokens: None,
            reasoning_tokens: MeteredValue::unobserved("no reasoning token usage observed yet"),
            retry_waste_tokens: MeteredValue::observed(0),
            compaction_tokens: None,
            wall_clock_ms: MeteredValue::observed(0),
            sandbox_cpu_ms: MeteredValue::unobserved("no confined sandbox CPU sample recorded"),
            bytes_read: MeteredValue::observed(0),
            bytes_written: MeteredValue::observed(0),
            tool_invocations: MeteredValue::observed(0),
            retry_count: MeteredValue::observed(0),
            billing_basis: BillingBasis::Unknown,
            micro_cost: None,
            included_allowance_usage: None,
            illustrative_list_equivalent: None,
            account_attribution: None,
            any_provider_sample_recorded: false,
            any_sandbox_sample_recorded: false,
        }
    }

    pub fn with_git_anchor(
        mut self,
        commit_sha: Option<String>,
        branch: Option<String>,
        tag: Option<String>,
    ) -> Self {
        self.commit_sha = commit_sha;
        self.branch = branch;
        self.tag = tag;
        self
    }

    pub fn update_git_anchor(
        &mut self,
        commit_sha: Option<String>,
        branch: Option<String>,
        tag: Option<String>,
    ) {
        if commit_sha.is_some() {
            self.commit_sha = commit_sha;
        }
        if branch.is_some() {
            self.branch = branch;
        }
        if tag.is_some() {
            self.tag = tag;
        }
    }

    /// Record exact token counts reported by a model provider turn.
    pub fn record_token_usage(
        &mut self,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cached_input_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
        is_retry_attempt: bool,
    ) {
        let first = !self.any_provider_sample_recorded;
        self.any_provider_sample_recorded = true;

        let apply = |counter: &mut MeteredValue<u64>, sample: Option<u64>, label: &str| match sample
        {
            Some(n) => {
                if first && matches!(counter, MeteredValue::Unobserved { .. }) {
                    *counter = MeteredValue::observed(n);
                } else {
                    counter.add_observed(n);
                }
            }
            None => {
                counter.mark_unobserved(format!("provider omitted {label} count"));
            }
        };

        apply(&mut self.input_tokens, input_tokens, "input_tokens");
        apply(&mut self.output_tokens, output_tokens, "output_tokens");
        apply(
            &mut self.cached_input_tokens,
            cached_input_tokens,
            "cached_input_tokens",
        );
        apply(
            &mut self.reasoning_tokens,
            reasoning_tokens,
            "reasoning_tokens",
        );

        if is_retry_attempt {
            match (input_tokens, output_tokens) {
                (Some(i), Some(o)) => match i.checked_add(o) {
                    Some(waste) => self.retry_waste_tokens.add_observed(waste),
                    None => {
                        self.retry_waste_tokens = MeteredValue::Overflow {
                            reason: "EXACT_METER_OVERFLOW: retry_waste_tokens overflow".to_string(),
                        };
                    }
                },
                (Some(i), None) => {
                    self.retry_waste_tokens.add_observed(i);
                    self.retry_waste_tokens
                        .mark_unobserved("retry attempt omitted output_tokens");
                }
                (None, Some(o)) => {
                    self.retry_waste_tokens.add_observed(o);
                    self.retry_waste_tokens
                        .mark_unobserved("retry attempt omitted input_tokens");
                }
                (None, None) => {
                    self.retry_waste_tokens
                        .mark_unobserved("retry attempt omitted provider token usage");
                }
            }
        }
    }

    /// Record extended exact token dimensions including cache writes and compaction (#60).
    #[allow(clippy::too_many_arguments)]
    pub fn record_extended_token_usage(
        &mut self,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cache_read_tokens: Option<u64>,
        cache_write_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
        compaction_tokens: Option<u64>,
        is_retry_attempt: bool,
    ) {
        self.record_token_usage(
            input_tokens,
            output_tokens,
            cache_read_tokens,
            reasoning_tokens,
            is_retry_attempt,
        );
        self.record_cache_write_tokens(cache_write_tokens);
        self.record_compaction_tokens(compaction_tokens);
    }

    /// Record exact or missing cache-write token usage without fabricating `0` (#60).
    pub fn record_cache_write_tokens(&mut self, sample: Option<u64>) {
        match (&mut self.cache_write_tokens, sample) {
            (None, Some(n)) => {
                self.cache_write_tokens = Some(MeteredValue::observed(n));
            }
            (None, None) => {
                self.cache_write_tokens = Some(MeteredValue::unobserved(
                    "provider omitted cache_write_tokens count",
                ));
            }
            (Some(counter), Some(n)) => {
                counter.add_observed(n);
            }
            (Some(counter), None) => {
                counter.mark_unobserved("provider omitted cache_write_tokens count");
            }
        }
    }

    /// Record exact or missing context-compaction token usage without fabricating `0` (#60).
    pub fn record_compaction_tokens(&mut self, sample: Option<u64>) {
        match (&mut self.compaction_tokens, sample) {
            (None, Some(n)) => {
                self.compaction_tokens = Some(MeteredValue::observed(n));
            }
            (None, None) => {
                self.compaction_tokens = Some(MeteredValue::unobserved(
                    "provider omitted compaction_tokens count",
                ));
            }
            (Some(counter), Some(n)) => {
                counter.add_observed(n);
            }
            (Some(counter), None) => {
                counter.mark_unobserved("provider omitted compaction_tokens count");
            }
        }
    }

    /// Record explicitly estimated token counts without ever upgrading them to `Observed` (#60).
    pub fn record_estimated_token_usage(
        &mut self,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        basis: impl Into<String>,
    ) {
        let basis_str = basis.into();
        self.any_provider_sample_recorded = true;
        if let Some(n) = input_tokens {
            self.input_tokens.add_estimated(n, basis_str.clone());
        }
        if let Some(n) = output_tokens {
            self.output_tokens.add_estimated(n, basis_str);
        }
    }

    /// Record a provider turn where usage telemetry was completely omitted.
    pub fn record_token_usage_unobserved(&mut self, reason: impl Into<String>, is_retry: bool) {
        let r = reason.into();
        self.any_provider_sample_recorded = true;
        self.input_tokens.mark_unobserved(r.clone());
        self.output_tokens.mark_unobserved(r.clone());
        self.cached_input_tokens.mark_unobserved(r.clone());
        if let Some(ref mut cw) = self.cache_write_tokens {
            cw.mark_unobserved(r.clone());
        }
        self.reasoning_tokens.mark_unobserved(r.clone());
        if let Some(ref mut ct) = self.compaction_tokens {
            ct.mark_unobserved(r.clone());
        }
        if is_retry {
            self.retry_waste_tokens.mark_unobserved(r);
        }
    }

    pub fn record_wall_clock_ms(&mut self, ms: u64) {
        self.wall_clock_ms.add_observed(ms);
    }

    pub fn record_sandbox_cpu_ms(&mut self, ms: u64) {
        if !self.any_sandbox_sample_recorded
            && matches!(self.sandbox_cpu_ms, MeteredValue::Unobserved { .. })
        {
            self.sandbox_cpu_ms = MeteredValue::observed(ms);
        } else {
            self.sandbox_cpu_ms.add_observed(ms);
        }
        self.any_sandbox_sample_recorded = true;
    }

    pub fn record_sandbox_cpu_unobserved(&mut self, reason: impl Into<String>) {
        self.any_sandbox_sample_recorded = true;
        self.sandbox_cpu_ms.mark_unobserved(reason);
    }

    pub fn record_tool_invocation(&mut self) {
        self.tool_invocations.add_observed(1);
    }

    pub fn record_retry(&mut self) {
        self.retry_count.add_observed(1);
    }

    pub fn record_bytes_read(&mut self, bytes: u128) {
        self.bytes_read.add_observed(bytes);
    }

    pub fn record_bytes_written(&mut self, bytes: u128) {
        self.bytes_written.add_observed(bytes);
    }

    pub fn set_or_add_micro_cost(
        &mut self,
        micro_units: u128,
        denominator: u128,
        unit: impl Into<String>,
    ) -> Result<(), String> {
        if let Some(ref mut existing) = self.micro_cost {
            if existing.denominator != denominator {
                return Err(format!(
                    "EXACT_COST_DENOMINATOR_MISMATCH: expected {}, got {denominator}",
                    existing.denominator
                ));
            }
            existing.add_micro_units(micro_units);
            Ok(())
        } else {
            self.micro_cost = Some(ExactMicroCost::new(
                MeteredValue::observed(micro_units),
                denominator,
                unit,
            )?);
            Ok(())
        }
    }

    /// Record actual provider-billed marginal API cost (`BillingBasis::MeteredApi`) (#60).
    /// Strictly separated from bundled allowance and illustrative list-equivalent valuations.
    pub fn record_metered_api_cost(
        &mut self,
        micro_units: u128,
        denominator: u128,
        unit: impl Into<String>,
    ) -> Result<(), String> {
        if self.billing_basis == BillingBasis::Unknown {
            self.billing_basis = BillingBasis::MeteredApi;
        }
        if let Some(ref mut existing) = self.micro_cost {
            if existing.billing_basis == BillingBasis::IncludedOrBundled
                || existing.billing_basis == BillingBasis::IllustrativeListEquivalent
            {
                return Err(
                    "BILLING_BASIS_SEPARATION_VIOLATION: cannot mix bundled/illustrative cost into metered_api micro_cost"
                        .to_string(),
                );
            }
            if existing.denominator != denominator {
                return Err(format!(
                    "EXACT_COST_DENOMINATOR_MISMATCH: expected {}, got {denominator}",
                    existing.denominator
                ));
            }
            existing.billing_basis = BillingBasis::MeteredApi;
            existing.add_micro_units(micro_units);
            Ok(())
        } else {
            self.micro_cost = Some(ExactMicroCost::metered_api(
                MeteredValue::observed(micro_units),
                denominator,
                unit,
            )?);
            Ok(())
        }
    }

    /// Record a typed [`ExactMicroCost`] as actual billed marginal spend, refusing bundled
    /// or illustrative costs fail-closed (#60).
    pub fn set_or_add_typed_micro_cost(&mut self, cost: ExactMicroCost) -> Result<(), String> {
        match cost.billing_basis {
            BillingBasis::IncludedOrBundled => {
                return Err(
                    "BILLING_BASIS_SEPARATION_VIOLATION: included_or_bundled usage must be recorded via record_bundled_allowance_usage, never as metered micro_cost"
                        .to_string(),
                );
            }
            BillingBasis::IllustrativeListEquivalent => {
                return Err(
                    "BILLING_BASIS_SEPARATION_VIOLATION: illustrative_list_equivalent must be recorded via record_illustrative_list_equivalent, never as billed micro_cost"
                        .to_string(),
                );
            }
            BillingBasis::MeteredApi | BillingBasis::Unknown => {}
        }
        if cost.billing_basis == BillingBasis::MeteredApi
            && self.billing_basis == BillingBasis::Unknown
        {
            self.billing_basis = BillingBasis::MeteredApi;
        }
        if let Some(ref mut existing) = self.micro_cost {
            if existing.denominator != cost.denominator {
                return Err(format!(
                    "EXACT_COST_DENOMINATOR_MISMATCH: expected {}, got {}",
                    existing.denominator, cost.denominator
                ));
            }
            match cost.micro_units {
                MeteredValue::Observed { value } => existing.micro_units.add_observed(value),
                MeteredValue::Estimated { value, basis } => {
                    existing.micro_units.add_estimated(value, basis)
                }
                MeteredValue::Incomplete {
                    partial_value,
                    reason,
                } => {
                    existing.micro_units.add_observed(partial_value);
                    existing.micro_units.mark_unobserved(reason);
                }
                MeteredValue::Unobserved { reason } => existing.micro_units.mark_unobserved(reason),
                MeteredValue::Overflow { reason } => {
                    existing.micro_units = MeteredValue::Overflow { reason };
                }
            }
            Ok(())
        } else {
            self.micro_cost = Some(cost);
            Ok(())
        }
    }

    /// Record included/bundled subscription allowance usage (`BillingBasis::IncludedOrBundled`)
    /// without ever polluting actual marginal `micro_cost` (#60).
    pub fn record_bundled_allowance_usage(
        &mut self,
        allowance_units: MeteredValue<u128>,
        denominator: u128,
        unit: impl Into<String>,
    ) -> Result<(), String> {
        if self.billing_basis == BillingBasis::Unknown {
            self.billing_basis = BillingBasis::IncludedOrBundled;
        }
        if let Some(ref mut existing) = self.included_allowance_usage {
            if existing.denominator != denominator {
                return Err(format!(
                    "EXACT_COST_DENOMINATOR_MISMATCH: expected {}, got {denominator}",
                    existing.denominator
                ));
            }
            match allowance_units {
                MeteredValue::Observed { value } => existing.micro_units.add_observed(value),
                MeteredValue::Estimated { value, basis } => {
                    existing.micro_units.add_estimated(value, basis)
                }
                MeteredValue::Incomplete {
                    partial_value,
                    reason,
                } => {
                    existing.micro_units.add_observed(partial_value);
                    existing.micro_units.mark_unobserved(reason);
                }
                MeteredValue::Unobserved { reason } => existing.micro_units.mark_unobserved(reason),
                MeteredValue::Overflow { reason } => {
                    existing.micro_units = MeteredValue::Overflow { reason };
                }
            }
            Ok(())
        } else {
            self.included_allowance_usage = Some(ExactMicroCost::included_or_bundled(
                allowance_units,
                denominator,
                unit,
            )?);
            Ok(())
        }
    }

    /// Record an externally supplied illustrative list-equivalent valuation anchored to a
    /// timestamped `(model_id, rate_id, currency, rated_at)` reference without adding internal
    /// pricing calculation logic and without ever modifying actual billed `micro_cost` (#60).
    pub fn record_illustrative_list_equivalent(
        &mut self,
        micro_units: MeteredValue<u128>,
        denominator: u128,
        unit: impl Into<String>,
        rate_reference: IllustrativeRateReference,
    ) -> Result<(), String> {
        if let Some(ref mut existing) = self.illustrative_list_equivalent {
            if existing.denominator != denominator {
                return Err(format!(
                    "EXACT_COST_DENOMINATOR_MISMATCH: expected {}, got {denominator}",
                    existing.denominator
                ));
            }
            match micro_units {
                MeteredValue::Observed { value } => existing.micro_units.add_observed(value),
                MeteredValue::Estimated { value, basis } => {
                    existing.micro_units.add_estimated(value, basis)
                }
                MeteredValue::Incomplete {
                    partial_value,
                    reason,
                } => {
                    existing.micro_units.add_observed(partial_value);
                    existing.micro_units.mark_unobserved(reason);
                }
                MeteredValue::Unobserved { reason } => existing.micro_units.mark_unobserved(reason),
                MeteredValue::Overflow { reason } => {
                    existing.micro_units = MeteredValue::Overflow { reason };
                }
            }
            existing.rate_reference = Some(rate_reference);
            Ok(())
        } else {
            self.illustrative_list_equivalent = Some(ExactMicroCost::illustrative_list_equivalent(
                micro_units,
                denominator,
                unit,
                rate_reference,
            )?);
            Ok(())
        }
    }

    /// Attach or update observational source/account attribution (#60).
    /// Always forces `grants_spending_authority = false`.
    pub fn set_account_attribution(&mut self, mut attribution: ResourceAccountAttribution) {
        attribution.grants_spending_authority = false;
        self.account_attribution = Some(attribution);
    }

    /// Record an observed account switch while preserving prior switch history and
    /// never granting spending authority (#60).
    pub fn record_account_switch(
        &mut self,
        new_account_id: impl Into<String>,
        provider_id: Option<String>,
        switched_at: DateTime<Utc>,
        reason: impl Into<String>,
    ) {
        let new_id = new_account_id.into();
        let entry = self
            .account_attribution
            .get_or_insert_with(ResourceAccountAttribution::default);
        let prev = entry.account_id.clone();
        if prev.as_deref() != Some(new_id.as_str()) {
            entry.switch_count = entry.switch_count.saturating_add(1);
            entry.switches.push(AccountSwitchRecord {
                previous_account_id: prev,
                new_account_id: new_id.clone(),
                provider_id: provider_id.clone(),
                switched_at,
                reason: reason.into(),
            });
            entry.account_id = Some(new_id);
        }
        if let Some(p) = provider_id {
            entry.source_provider = Some(p);
        }
        entry.grants_spending_authority = false;
    }

    /// Evaluate optional local [`ResourceBudgetCap`] against exact-integer counters.
    /// Overflowed counters fail closed and trigger escalation whenever a cap exists on that dimension.
    pub fn evaluate_budget_cap(&self, cap: &ResourceBudgetCap) -> Option<BudgetCapEscalation> {
        let mut exceeded = Vec::new();
        let check_u64 =
            |name: &str, meter: &MeteredValue<u64>, limit: Option<u64>, out: &mut Vec<String>| {
                let Some(max_val) = limit else {
                    return;
                };
                match meter {
                    MeteredValue::Observed { value } if *value > max_val => {
                        out.push(format!("{name}={value} > cap={max_val}"));
                    }
                    MeteredValue::Estimated { value, .. } if *value > max_val => {
                        out.push(format!("{name}~={value} (estimated) > cap={max_val}"));
                    }
                    MeteredValue::Incomplete { partial_value, .. } if *partial_value > max_val => {
                        out.push(format!(
                            "{name}>={partial_value} (incomplete) > cap={max_val}"
                        ));
                    }
                    MeteredValue::Overflow { .. } => {
                        out.push(format!("{name}=overflow > cap={max_val}"));
                    }
                    _ => {}
                }
            };

        check_u64(
            "input_tokens",
            &self.input_tokens,
            cap.max_input_tokens,
            &mut exceeded,
        );
        check_u64(
            "output_tokens",
            &self.output_tokens,
            cap.max_output_tokens,
            &mut exceeded,
        );
        check_u64(
            "retry_waste_tokens",
            &self.retry_waste_tokens,
            cap.max_retry_waste_tokens,
            &mut exceeded,
        );
        check_u64(
            "wall_clock_ms",
            &self.wall_clock_ms,
            cap.max_wall_clock_ms,
            &mut exceeded,
        );
        check_u64(
            "sandbox_cpu_ms",
            &self.sandbox_cpu_ms,
            cap.max_sandbox_cpu_ms,
            &mut exceeded,
        );
        check_u64(
            "tool_invocations",
            &self.tool_invocations,
            cap.max_tool_invocations,
            &mut exceeded,
        );

        if let Some(max_total) = cap.max_total_tokens {
            if self.input_tokens.is_overflow() || self.output_tokens.is_overflow() {
                exceeded.push(format!("total_tokens=overflow > cap={max_total}"));
            } else if let (Some(i), Some(o)) = (
                self.input_tokens.observed_or_partial(),
                self.output_tokens.observed_or_partial(),
            ) {
                match i.checked_add(o) {
                    Some(total) if total > max_total => {
                        exceeded.push(format!("total_tokens={total} > cap={max_total}"));
                    }
                    None => {
                        exceeded.push(format!("total_tokens=overflow > cap={max_total}"));
                    }
                    _ => {}
                }
            }
        }

        if let Some(max_bytes) = cap.max_bytes_written {
            match &self.bytes_written {
                MeteredValue::Observed { value } if *value > max_bytes => {
                    exceeded.push(format!("bytes_written={value} > cap={max_bytes}"));
                }
                MeteredValue::Estimated { value, .. } if *value > max_bytes => {
                    exceeded.push(format!(
                        "bytes_written~={value} (estimated) > cap={max_bytes}"
                    ));
                }
                MeteredValue::Incomplete { partial_value, .. } if *partial_value > max_bytes => {
                    exceeded.push(format!(
                        "bytes_written>={partial_value} (incomplete) > cap={max_bytes}"
                    ));
                }
                MeteredValue::Overflow { .. } => {
                    exceeded.push(format!("bytes_written=overflow > cap={max_bytes}"));
                }
                _ => {}
            }
        }

        // Budget caps on actual micro_cost apply ONLY to billed `micro_cost`, NEVER
        // conflating bundled allowance or illustrative list-equivalent valuations.
        if let Some(max_cost) = cap.max_micro_cost_units
            && let Some(ref cost) = self.micro_cost
        {
            match &cost.micro_units {
                MeteredValue::Observed { value } if *value > max_cost => {
                    exceeded.push(format!(
                        "micro_cost={value}/{} > cap={max_cost}",
                        cost.denominator
                    ));
                }
                MeteredValue::Estimated { value, .. } if *value > max_cost => {
                    exceeded.push(format!(
                        "micro_cost~={value}/{} (estimated) > cap={max_cost}",
                        cost.denominator
                    ));
                }
                MeteredValue::Incomplete { partial_value, .. } if *partial_value > max_cost => {
                    exceeded.push(format!(
                        "micro_cost>={partial_value}/{} > cap={max_cost}",
                        cost.denominator
                    ));
                }
                MeteredValue::Overflow { .. } => {
                    exceeded.push(format!("micro_cost=overflow > cap={max_cost}"));
                }
                _ => {}
            }
        }

        if exceeded.is_empty() {
            None
        } else {
            let summary = format!("RESOURCE_BUDGET_CAP_EXCEEDED: {}", exceeded.join(", "));
            Some(BudgetCapEscalation {
                exceeded_dimensions: exceeded,
                action: cap.action,
                summary,
            })
        }
    }

    /// Derive truthful aggregate completeness across all exact-integer counters.
    /// Estimated counters are NEVER treated as `Complete`.
    pub fn completeness(&self) -> MeterCompleteness {
        let u64_meters = [
            &self.input_tokens,
            &self.output_tokens,
            &self.cached_input_tokens,
            &self.reasoning_tokens,
            &self.retry_waste_tokens,
            &self.wall_clock_ms,
            &self.sandbox_cpu_ms,
            &self.tool_invocations,
            &self.retry_count,
        ];
        let u128_meters = [&self.bytes_read, &self.bytes_written];

        if u64_meters.iter().any(|m| m.is_overflow())
            || u128_meters.iter().any(|m| m.is_overflow())
            || self
                .cache_write_tokens
                .as_ref()
                .is_some_and(|m| m.is_overflow())
            || self
                .compaction_tokens
                .as_ref()
                .is_some_and(|m| m.is_overflow())
            || self
                .micro_cost
                .as_ref()
                .is_some_and(|c| c.micro_units.is_overflow())
            || self
                .included_allowance_usage
                .as_ref()
                .is_some_and(|c| c.micro_units.is_overflow())
            || self
                .illustrative_list_equivalent
                .as_ref()
                .is_some_and(|c| c.micro_units.is_overflow())
        {
            return MeterCompleteness::Overflowed;
        }
        let all_complete = u64_meters.iter().all(|m| m.is_complete())
            && u128_meters.iter().all(|m| m.is_complete())
            && self
                .cache_write_tokens
                .as_ref()
                .is_none_or(|m| m.is_complete())
            && self
                .compaction_tokens
                .as_ref()
                .is_none_or(|m| m.is_complete())
            && self
                .micro_cost
                .as_ref()
                .is_none_or(|c| c.micro_units.is_complete())
            && self
                .included_allowance_usage
                .as_ref()
                .is_none_or(|c| c.micro_units.is_complete())
            && self
                .illustrative_list_equivalent
                .as_ref()
                .is_none_or(|c| c.micro_units.is_complete());
        if all_complete {
            return MeterCompleteness::Complete;
        }
        let any_signal = u64_meters.iter().any(|m| {
            matches!(
                m,
                MeteredValue::Observed { .. }
                    | MeteredValue::Estimated { .. }
                    | MeteredValue::Incomplete { .. }
            )
        }) || u128_meters.iter().any(|m| {
            matches!(
                m,
                MeteredValue::Observed { .. }
                    | MeteredValue::Estimated { .. }
                    | MeteredValue::Incomplete { .. }
            )
        }) || self.cache_write_tokens.as_ref().is_some_and(|m| {
            matches!(
                m,
                MeteredValue::Observed { .. }
                    | MeteredValue::Estimated { .. }
                    | MeteredValue::Incomplete { .. }
            )
        }) || self.compaction_tokens.as_ref().is_some_and(|m| {
            matches!(
                m,
                MeteredValue::Observed { .. }
                    | MeteredValue::Estimated { .. }
                    | MeteredValue::Incomplete { .. }
            )
        });
        if any_signal {
            MeterCompleteness::Incomplete
        } else {
            MeterCompleteness::Unobserved
        }
    }

    /// Finalize into a digest-bound [`ResourceMeterReceipt`].
    pub fn finalize_receipt(&self, budget_cap: Option<&ResourceBudgetCap>) -> ResourceMeterReceipt {
        let escalation = budget_cap.and_then(|c| self.evaluate_budget_cap(c));
        let mut receipt = ResourceMeterReceipt {
            schema_version: RESOURCE_METER_RECEIPT_SCHEMA_VERSION.to_string(),
            receipt_id: format!("rmr_{}", ulid::Ulid::new().to_string().to_lowercase()),
            run_id: self.run_id.clone(),
            custody: self.custody.clone(),
            commit_sha: self.commit_sha.clone(),
            branch: self.branch.clone(),
            tag: self.tag.clone(),
            model_id: self.model_id.clone(),
            provider_id: self.provider_id.clone(),
            input_tokens: self.input_tokens.clone(),
            output_tokens: self.output_tokens.clone(),
            cached_input_tokens: self.cached_input_tokens.clone(),
            cache_write_tokens: self.cache_write_tokens.clone(),
            reasoning_tokens: self.reasoning_tokens.clone(),
            retry_waste_tokens: self.retry_waste_tokens.clone(),
            compaction_tokens: self.compaction_tokens.clone(),
            wall_clock_ms: self.wall_clock_ms.clone(),
            sandbox_cpu_ms: self.sandbox_cpu_ms.clone(),
            bytes_read: self.bytes_read.clone(),
            bytes_written: self.bytes_written.clone(),
            tool_invocations: self.tool_invocations.clone(),
            retry_count: self.retry_count.clone(),
            billing_basis: self.billing_basis,
            micro_cost: self.micro_cost.clone(),
            included_allowance_usage: self.included_allowance_usage.clone(),
            illustrative_list_equivalent: self.illustrative_list_equivalent.clone(),
            account_attribution: self.account_attribution.clone(),
            completeness: self.completeness(),
            budget_escalation: escalation,
            receipt_digest: String::new(),
            recorded_at: Utc::now(),
        };
        receipt.receipt_digest = receipt.compute_digest();
        receipt
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequest {
    pub contract: ContractIdentity,
    pub run_id: RunId,
    pub intent_id: IntentId,
    pub correlation_id: CorrelationId,
    pub idempotency_key: IdempotencyKey,
    pub custody: CustodyBinding,
    /// Optional upstream cross-repo input preconditions verified via Decapod before
    /// `Executing` while keeping [`CustodyBinding`] strictly single-repository (#40).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cross_repo_preconditions: Vec<CrossRepoPrecondition>,
    /// Optional exact-integer local resource budget cap for this run (#42).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_budget_cap: Option<ResourceBudgetCap>,
}

impl RunRequest {
    pub fn v1(
        run_id: RunId,
        intent_id: IntentId,
        correlation_id: CorrelationId,
        idempotency_key: IdempotencyKey,
        custody: CustodyBinding,
    ) -> Self {
        Self {
            contract: ContractIdentity::v1(),
            run_id,
            intent_id,
            correlation_id,
            idempotency_key,
            custody,
            cross_repo_preconditions: Vec::new(),
            resource_budget_cap: None,
        }
    }

    pub fn with_cross_repo_precondition(mut self, precondition: CrossRepoPrecondition) -> Self {
        self.cross_repo_preconditions.push(precondition);
        self
    }

    pub fn with_cross_repo_preconditions(
        mut self,
        preconditions: Vec<CrossRepoPrecondition>,
    ) -> Self {
        self.cross_repo_preconditions = preconditions;
        self
    }

    pub fn with_resource_budget_cap(mut self, cap: ResourceBudgetCap) -> Self {
        self.resource_budget_cap = Some(cap);
        self
    }

    pub fn validate(&self) -> Result<(), RunFailure> {
        if !self.contract.is_supported() {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::UnsupportedContract {
                    id: self.contract.id.clone(),
                    version: self.contract.version.clone(),
                },
                remediation: Some(Remediation::new(
                    "use pincher.governed-run contract version 1.0.0",
                )),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustodyEvidence {
    pub session: SessionRef,
    pub task: TaskRef,
    pub work_unit: WorkUnitRef,
    pub repository: RepositoryRef,
    pub workspace: WorkspaceRef,
    pub receipt: CustodyReceiptRef,
    pub workspace_allowed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextEvidence {
    pub reference: ContextEvidenceRef,
    pub resolved: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationEvidence {
    pub reference: ValidationEvidenceRef,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofEvidence {
    pub reference: ProofEvidenceRef,
    pub backed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalEvidence {
    pub reference: ApprovalEvidenceRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdvisoryEvidence {
    pub reference: Option<ApprovalInterlockRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InterlockDecision {
    Allow {
        advisory: Option<AdvisoryEvidence>,
    },
    Block {
        reference: ApprovalInterlockRef,
        remediation: Remediation,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ApprovalStatus {
    #[default]
    NotRequired,
    Granted {
        evidence: ApprovalEvidence,
    },
    Pending {
        reference: ApprovalInterlockRef,
        remediation: Remediation,
    },
    Denied {
        reference: ApprovalInterlockRef,
        remediation: Remediation,
    },
}

/// The only Decapod operations the core engine requires for one run.
///
/// Implementations must return authoritative references from Decapod.  They
/// must not manufacture validation, approval, or proof success locally.
pub trait DecapodControlPlane {
    fn validate_custody(
        &self,
        binding: &CustodyBinding,
    ) -> Result<CustodyEvidence, DecapodPortError>;

    fn resolve_context(
        &self,
        custody: &CustodyEvidence,
        intent: &IntentId,
    ) -> Result<ContextEvidence, DecapodPortError>;

    fn evaluate_interlocks(
        &self,
        custody: &CustodyEvidence,
        context: &ContextEvidence,
    ) -> Result<InterlockDecision, DecapodPortError>;

    fn approval_status(
        &self,
        custody: &CustodyEvidence,
        context: &ContextEvidence,
    ) -> Result<ApprovalStatus, DecapodPortError>;

    fn validate(
        &self,
        custody: &CustodyEvidence,
        context: &ContextEvidence,
        proposal: &ProviderProposal,
    ) -> Result<ValidationEvidence, DecapodPortError>;

    fn obtain_proof(
        &self,
        custody: &CustodyEvidence,
        validation: &ValidationEvidence,
    ) -> Result<ProofEvidence, DecapodPortError>;

    /// Optionally hydrate bounded, read-only Inquisition (`inquisition.handoff`,
    /// `inquisition.impact`) and `sdlc_observations` capsules during `ContextResolved` (#40).
    ///
    /// Default returns `Ok(None)` so minimal/legacy control-plane mocks preserve
    /// their exact event sequence while real adapters return explicit `Some(capsule)`
    /// (with truthful `unavailable`/`stale` surfaces when optional RPCs are absent).
    fn hydrate_inquisition_capsule(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<Option<InquisitionContextCapsule>, DecapodPortError> {
        Ok(None)
    }

    /// Verify a single upstream [`CrossRepoPrecondition`] via Decapod BEFORE `Executing` (#40).
    ///
    /// Fail-closed default: returns explicit `Abstained` (NEVER defaults to allow).
    fn verify_cross_repo_precondition(
        &self,
        _custody: &CustodyEvidence,
        precondition: &CrossRepoPrecondition,
    ) -> Result<CrossRepoPreconditionOutcome, DecapodPortError> {
        Ok(CrossRepoPreconditionOutcome::Abstained {
            precondition: precondition.clone(),
            code: "CROSS_REPO_PRECONDITION_UNSUPPORTED".to_string(),
            reason: "control-plane adapter does not implement cross-repo precondition verification"
                .to_string(),
        })
    }

    /// Emit a `decapod.handoff-envelope.v2` zero-transcript custody packet back through
    /// Decapod RPCs on `Blocked`, `Failed`, or `Cancelled` runs (#40).
    fn emit_handoff_envelope(
        &self,
        _custody: &CustodyEvidence,
        envelope: &HandoffEnvelopeV2,
    ) -> Result<HandoffEmissionReceipt, DecapodPortError> {
        Ok(HandoffEmissionReceipt {
            envelope_id: envelope.envelope_id.clone(),
            envelope_digest: envelope.envelope_digest.clone(),
            emitted_via_rpc: false,
            rpc_op: "handoff.emit".to_string(),
            note: "control-plane adapter retained handoff envelope locally without remote RPC"
                .to_string(),
        })
    }

    /// Record an exact-integer [`ResourceMeterReceipt`] back through Decapod (#42).
    fn record_resource_meter(
        &self,
        _custody: &CustodyEvidence,
        _receipt: &ResourceMeterReceipt,
    ) -> Result<bool, DecapodPortError> {
        Ok(false)
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecapodPortError {
    #[error("Decapod operation is unsupported: {operation}")]
    Unsupported {
        operation: String,
        remediation: Remediation,
    },
    #[error("Decapod rejected custody: {reason:?}")]
    CustodyRejected { reason: CustodyFailure },
    #[error("Decapod context resolution failed: {reason}")]
    ContextUnavailable { reason: String },
    #[error("Decapod operation {operation} is incomplete: {reason}")]
    Incomplete { operation: String, reason: String },
    #[error("Decapod operation {operation} encountered a transient error: {reason}")]
    Transient { operation: String, reason: String },
    #[error("Decapod operation {operation} ended with an uncertain effect: {reason}")]
    UncertainEffect { operation: String, reason: String },
}

impl DecapodPortError {
    pub fn disposition(&self) -> ErrorDisposition {
        match self {
            Self::Transient { .. } => ErrorDisposition::Transient,
            Self::UncertainEffect { .. } => ErrorDisposition::UncertainEffect,
            Self::Unsupported { .. }
            | Self::CustodyRejected { .. }
            | Self::ContextUnavailable { .. }
            | Self::Incomplete { .. } => ErrorDisposition::Permanent,
        }
    }
}

/// Explicit adapter placeholder.  It fails closed until the concrete Decapod
/// CLI/RPC envelope is proven by the follow-up adapter-conformance issue.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedDecapodControlPlane;

impl UnsupportedDecapodControlPlane {
    fn unsupported(operation: &str) -> DecapodPortError {
        DecapodPortError::Unsupported {
            operation: operation.to_string(),
            remediation: Remediation::new("implement the Decapod adapter conformance contract"),
        }
    }
}

impl DecapodControlPlane for UnsupportedDecapodControlPlane {
    fn validate_custody(
        &self,
        _binding: &CustodyBinding,
    ) -> Result<CustodyEvidence, DecapodPortError> {
        Err(Self::unsupported("validate_custody"))
    }

    fn resolve_context(
        &self,
        _custody: &CustodyEvidence,
        _intent: &IntentId,
    ) -> Result<ContextEvidence, DecapodPortError> {
        Err(Self::unsupported("resolve_context"))
    }

    fn evaluate_interlocks(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<InterlockDecision, DecapodPortError> {
        Err(Self::unsupported("evaluate_interlocks"))
    }

    fn approval_status(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<ApprovalStatus, DecapodPortError> {
        Err(Self::unsupported("approval_status"))
    }

    fn validate(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
        _proposal: &ProviderProposal,
    ) -> Result<ValidationEvidence, DecapodPortError> {
        Err(Self::unsupported("validate"))
    }

    fn obtain_proof(
        &self,
        _custody: &CustodyEvidence,
        _validation: &ValidationEvidence,
    ) -> Result<ProofEvidence, DecapodPortError> {
        Err(Self::unsupported("obtain_proof"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovernedInferenceRequest {
    pub contract: ContractIdentity,
    pub run_id: RunId,
    pub intent_id: IntentId,
    pub correlation_id: CorrelationId,
    pub custody: CustodyEvidence,
    pub context: ContextEvidence,
    /// Bounded read-only Inquisition context capsule (`grants_readiness == false`) (#40).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inquisition_capsule: Option<InquisitionContextCapsule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProposal {
    pub reference: ProviderProposalRef,
    pub output_digest: String,
}

pub trait ProviderTurn {
    fn infer(&self, request: GovernedInferenceRequest) -> Result<ProviderProposal, ProviderError>;
}

#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderError {
    #[error("provider is unavailable: {reason}")]
    Unavailable { reason: String },
    #[error("provider rejected governed request: {reason}")]
    Rejected { reason: String },
    #[error("provider rate limited governed request: {reason}")]
    RateLimited { reason: String },
    #[error("provider timed out on governed request: {reason}")]
    Timeout { reason: String },
    #[error("provider outcome is uncertain: {reason}")]
    UncertainEffect { reason: String },
    #[error("provider turn was cancelled: {reason}")]
    Cancelled { reason: String },
}

impl ProviderError {
    pub fn disposition(&self) -> ErrorDisposition {
        match self {
            Self::Unavailable { .. } | Self::RateLimited { .. } | Self::Timeout { .. } => {
                ErrorDisposition::Transient
            }
            Self::Rejected { .. } => ErrorDisposition::Permanent,
            Self::UncertainEffect { .. } => ErrorDisposition::UncertainEffect,
            Self::Cancelled { .. } => ErrorDisposition::Cancelled,
        }
    }
}

/// Bounded work class governing retry budgets and reconciliation rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkClass {
    ControlPlaneRead,
    ProviderInference,
    Validation,
    Proof,
    SideEffectAction,
}

/// Typed classification of an observed failure or gate condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorDisposition {
    Transient,
    Permanent,
    UncertainEffect,
    Cancelled,
    ApprovalRequired,
    TerminalBlocker,
}

/// Bounded retry budget for a single [`WorkClass`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkClassRetryBudget {
    pub max_attempts: u32,
    pub initial_backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub allow_uncertain_effect_retry: bool,
}

impl WorkClassRetryBudget {
    pub fn no_retry() -> Self {
        Self {
            max_attempts: 1,
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
            allow_uncertain_effect_retry: false,
        }
    }

    pub fn backoff_ms_for_retry(&self, retry_index: u32) -> u64 {
        let shift = retry_index.min(16);
        self.initial_backoff_ms
            .saturating_mul(1u64 << shift)
            .min(self.max_backoff_ms)
    }

    fn validate(&self, class: WorkClass) -> Result<(), RunFailure> {
        if self.max_attempts == 0 || self.max_attempts > MAX_BOUNDED_RETRY_ATTEMPTS {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::InvalidRetryPolicy {
                    reason: format!(
                        "work class {class:?} max_attempts {} must be in 1..={MAX_BOUNDED_RETRY_ATTEMPTS}",
                        self.max_attempts
                    ),
                },
                remediation: Some(Remediation::new(format!(
                    "configure max_attempts between 1 and {MAX_BOUNDED_RETRY_ATTEMPTS}"
                ))),
            });
        }
        if self.initial_backoff_ms > self.max_backoff_ms {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::InvalidRetryPolicy {
                    reason: format!(
                        "work class {class:?} initial_backoff_ms {} exceeds max_backoff_ms {}",
                        self.initial_backoff_ms, self.max_backoff_ms
                    ),
                },
                remediation: Some(Remediation::new(
                    "ensure initial_backoff_ms <= max_backoff_ms",
                )),
            });
        }
        if matches!(
            class,
            WorkClass::SideEffectAction | WorkClass::ProviderInference
        ) && self.allow_uncertain_effect_retry
        {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::InvalidRetryPolicy {
                    reason: format!(
                        "work class {class:?} must not enable automatic retry on uncertain effects without reconciliation"
                    ),
                },
                remediation: Some(Remediation::new(
                    "set allow_uncertain_effect_retry = false and reconcile uncertain effects before retrying",
                )),
            });
        }
        Ok(())
    }
}

/// Explicit bounded retry policy partitioned by [`WorkClass`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub control_plane_read: WorkClassRetryBudget,
    pub provider_inference: WorkClassRetryBudget,
    pub validation: WorkClassRetryBudget,
    pub proof: WorkClassRetryBudget,
    pub side_effect_action: WorkClassRetryBudget,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self::bounded_default()
    }
}

impl RetryPolicy {
    pub fn bounded_default() -> Self {
        Self {
            control_plane_read: WorkClassRetryBudget {
                max_attempts: 3,
                initial_backoff_ms: 50,
                max_backoff_ms: 500,
                allow_uncertain_effect_retry: false,
            },
            provider_inference: WorkClassRetryBudget {
                max_attempts: 3,
                initial_backoff_ms: 100,
                max_backoff_ms: 2_000,
                allow_uncertain_effect_retry: false,
            },
            validation: WorkClassRetryBudget {
                max_attempts: 2,
                initial_backoff_ms: 100,
                max_backoff_ms: 1_000,
                allow_uncertain_effect_retry: false,
            },
            proof: WorkClassRetryBudget {
                max_attempts: 2,
                initial_backoff_ms: 100,
                max_backoff_ms: 1_000,
                allow_uncertain_effect_retry: false,
            },
            side_effect_action: WorkClassRetryBudget::no_retry(),
        }
    }

    pub fn no_retry() -> Self {
        Self {
            control_plane_read: WorkClassRetryBudget::no_retry(),
            provider_inference: WorkClassRetryBudget::no_retry(),
            validation: WorkClassRetryBudget::no_retry(),
            proof: WorkClassRetryBudget::no_retry(),
            side_effect_action: WorkClassRetryBudget::no_retry(),
        }
    }

    pub fn budget(&self, class: WorkClass) -> &WorkClassRetryBudget {
        match class {
            WorkClass::ControlPlaneRead => &self.control_plane_read,
            WorkClass::ProviderInference => &self.provider_inference,
            WorkClass::Validation => &self.validation,
            WorkClass::Proof => &self.proof,
            WorkClass::SideEffectAction => &self.side_effect_action,
        }
    }

    pub fn validate(&self) -> Result<(), RunFailure> {
        self.control_plane_read
            .validate(WorkClass::ControlPlaneRead)?;
        self.provider_inference
            .validate(WorkClass::ProviderInference)?;
        self.validation.validate(WorkClass::Validation)?;
        self.proof.validate(WorkClass::Proof)?;
        self.side_effect_action
            .validate(WorkClass::SideEffectAction)?;
        Ok(())
    }
}

/// Explicit poison-work quarantine policy preventing infinite failure loops.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoisonPolicy {
    pub max_consecutive_failures: u32,
    pub max_total_failures: u32,
    pub quarantine_on_uncertain_effect: bool,
}

impl Default for PoisonPolicy {
    fn default() -> Self {
        Self::bounded_default()
    }
}

impl PoisonPolicy {
    pub fn bounded_default() -> Self {
        Self {
            max_consecutive_failures: 3,
            max_total_failures: 6,
            quarantine_on_uncertain_effect: false,
        }
    }

    pub fn validate(&self) -> Result<(), RunFailure> {
        if self.max_consecutive_failures == 0 || self.max_total_failures == 0 {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::InvalidRetryPolicy {
                    reason: "poison policy thresholds must be >= 1".to_string(),
                },
                remediation: Some(Remediation::new(
                    "configure max_consecutive_failures and max_total_failures >= 1",
                )),
            });
        }
        if self.max_consecutive_failures > self.max_total_failures {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::InvalidRetryPolicy {
                    reason: "max_consecutive_failures must not exceed max_total_failures"
                        .to_string(),
                },
                remediation: Some(Remediation::new(
                    "set max_consecutive_failures <= max_total_failures",
                )),
            });
        }
        Ok(())
    }
}

/// Observable record of one bounded retry attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryAttemptRecord {
    pub work_class: WorkClass,
    pub attempt: u32,
    pub max_attempts: u32,
    pub disposition: ErrorDisposition,
    pub reason: String,
    pub backoff_ms: u64,
    pub occurred_at: DateTime<Utc>,
}

/// Preserved historical failure entry surviving transitions and resumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureRecord {
    pub work_class: WorkClass,
    pub attempt: u32,
    pub disposition: ErrorDisposition,
    pub failure: RunFailure,
    pub occurred_at: DateTime<Utc>,
}

/// Explicit quarantine record emitted when work crosses [`PoisonPolicy`] bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoisonRecord {
    pub reason: String,
    pub failure_count: u32,
    pub work_class: WorkClass,
    pub last_failure_code: FailureCode,
    pub original_failure: Box<RunFailure>,
    pub quarantined_at: DateTime<Utc>,
    pub remediation: Remediation,
}

/// Stage at which cooperative cancellation was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationStage {
    BeforeStart,
    Custody,
    Context,
    Interlocks,
    Approval,
    Inference,
    Validation,
    Proof,
    PostTerminal,
}

/// Typed outcome describing how a cancellation raced with execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationRaceOutcome {
    CancelledBeforeStart,
    CancelledBeforeEffect,
    RacedAfterEffectCommitted,
    AlreadyTerminal,
}

/// Typed record of an observed cancellation and any preserved committed evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancellationRecord {
    pub stage: CancellationStage,
    pub reason: String,
    pub race_outcome: CancellationRaceOutcome,
    pub preserved_proposal: Option<ProviderProposalRef>,
    pub preserved_validation: Option<ValidationEvidenceRef>,
    pub preserved_proof: Option<ProofEvidenceRef>,
    pub observed_at: DateTime<Utc>,
}

/// Cooperative cancellation signal shared across one governed run invocation.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
    reason: Arc<Mutex<Option<String>>>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self, reason: impl Into<String>) {
        if let Ok(mut guard) = self.reason.lock()
            && guard.is_none()
        {
            *guard = Some(reason.into());
        }
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub fn reason(&self) -> Option<String> {
        self.reason.lock().ok().and_then(|guard| guard.clone())
    }
}

/// Outcome of reconciling an uncertain side effect before allowing a retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationStatus {
    NotRequired,
    VerifiedNotApplied,
    VerifiedApplied {
        proposal: Option<ProviderProposal>,
        validation: Option<ValidationEvidence>,
        proof: Option<ProofEvidence>,
    },
    StillUncertain {
        reason: String,
    },
}

/// Authoritative effect reconciler consulted before retrying uncertain effects.
pub trait EffectReconciler {
    fn reconcile_uncertain_effect(
        &self,
        custody: &CustodyEvidence,
        key: &IdempotencyKey,
        work_class: WorkClass,
    ) -> Result<ReconciliationStatus, DecapodPortError>;
}

/// Fail-closed default reconciler: refuses to assume an uncertain effect was not applied.
#[derive(Debug, Default, Clone, Copy)]
pub struct FailClosedReconciler;

impl EffectReconciler for FailClosedReconciler {
    fn reconcile_uncertain_effect(
        &self,
        _custody: &CustodyEvidence,
        _key: &IdempotencyKey,
        work_class: WorkClass,
    ) -> Result<ReconciliationStatus, DecapodPortError> {
        Ok(ReconciliationStatus::StillUncertain {
            reason: format!(
                "no authoritative effect reconciler configured for uncertain {work_class:?} effect"
            ),
        })
    }
}

/// Explicit continuation request for resuming a blocked, cancelled, or transiently failed run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeRequest {
    pub expected_custody: CustodyBinding,
    pub expected_intent_id: IntentId,
    pub expected_correlation_id: CorrelationId,
    pub expected_idempotency_key: IdempotencyKey,
    pub expected_approval_ref: Option<ApprovalEvidenceRef>,
    pub expected_interlock_ref: Option<ApprovalInterlockRef>,
    #[serde(default)]
    pub consumed_approval_refs: Vec<ApprovalEvidenceRef>,
    #[serde(default)]
    pub reconciliation: Option<ReconciliationStatus>,
}

impl ResumeRequest {
    pub fn from_snapshot(snapshot: &RunSnapshot) -> Self {
        Self {
            expected_custody: snapshot.request.custody.clone(),
            expected_intent_id: snapshot.request.intent_id.clone(),
            expected_correlation_id: snapshot.request.correlation_id.clone(),
            expected_idempotency_key: snapshot.request.idempotency_key.clone(),
            expected_approval_ref: None,
            expected_interlock_ref: snapshot.blocked.as_ref().map(|reason| match reason {
                BlockedReason::Interlock { reference, .. }
                | BlockedReason::ApprovalPending { reference, .. }
                | BlockedReason::ApprovalDenied { reference, .. }
                | BlockedReason::CrossRepoPrecondition { reference, .. } => reference.clone(),
            }),
            consumed_approval_refs: Vec::new(),
            reconciliation: None,
        }
    }
}

/// Canonical headless escalation disposition mapped from governed runtime state (#8 / Decapod #2271).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationDisposition {
    Proceed,
    Reflect,
    HumanDecision,
    Blocked,
    Cancelled,
    Poisoned,
}

/// Typed non-blocking runtime classification distinguishing actionable missing authority
/// from terminal blockers without blocking on terminal input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscalationOutcome {
    pub disposition: EscalationDisposition,
    pub actionable_missing_authority: bool,
    pub terminal_blocker: bool,
    pub unresolved_decision_ref: Option<ApprovalInterlockRef>,
    pub remediation: Option<Remediation>,
    pub can_resume_independently: bool,
}

/// Result classification for [`GovernedRunEngine::run_idempotent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdempotencyDisposition {
    Executed,
    Replayed,
}

/// Outcome paired with its idempotency execution/replay disposition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IdempotentRunResult {
    pub disposition: IdempotencyDisposition,
    pub outcome: RunOutcome,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct IdempotencyEntry {
    request_fingerprint: String,
    run_id: RunId,
    outcome: RunOutcome,
    committed_proposal: Option<ProviderProposal>,
    poisoned: bool,
}

/// Bounded in-memory runtime deduplication ledger keyed by [`IdempotencyKey`].
///
/// This is strictly a non-authoritative runtime coordination surface (never a
/// Pincher-owned governance database); Decapod remains authoritative for custody,
/// approvals, validation, and proof.
#[derive(Debug, Clone, Default)]
pub struct IdempotencyLedger {
    entries: HashMap<IdempotencyKey, IdempotencyEntry>,
    insertion_order: Vec<IdempotencyKey>,
}

impl IdempotencyLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn fingerprint(request: &RunRequest) -> String {
        let mut hasher = Sha256::new();
        hasher.update(request.contract.id.as_bytes());
        hasher.update(b"|");
        hasher.update(request.contract.version.as_bytes());
        hasher.update(b"|");
        hasher.update(request.run_id.as_str().as_bytes());
        hasher.update(b"|");
        hasher.update(request.intent_id.as_str().as_bytes());
        hasher.update(b"|");
        hasher.update(request.correlation_id.as_str().as_bytes());
        hasher.update(b"|");
        hasher.update(
            request
                .custody
                .session
                .as_ref()
                .map_or("", SessionRef::as_str)
                .as_bytes(),
        );
        hasher.update(b"|");
        hasher.update(
            request
                .custody
                .task
                .as_ref()
                .map_or("", TaskRef::as_str)
                .as_bytes(),
        );
        hasher.update(b"|");
        hasher.update(
            request
                .custody
                .work_unit
                .as_ref()
                .map_or("", WorkUnitRef::as_str)
                .as_bytes(),
        );
        hasher.update(b"|");
        hasher.update(
            request
                .custody
                .repository
                .as_ref()
                .map_or("", RepositoryRef::as_str)
                .as_bytes(),
        );
        hasher.update(b"|");
        hasher.update(
            request
                .custody
                .workspace
                .as_ref()
                .map_or("", WorkspaceRef::as_str)
                .as_bytes(),
        );
        for pre in &request.cross_repo_preconditions {
            hasher.update(b"|xrepo:");
            hasher.update(pre.upstream_repo_id.as_bytes());
            hasher.update(b":");
            hasher.update(pre.upstream_receipt_digest.as_bytes());
            hasher.update(b":");
            hasher.update(pre.correlation_id.as_bytes());
            if let Some(ref sha) = pre.upstream_commit_sha {
                hasher.update(b":sha:");
                hasher.update(sha.as_bytes());
            }
            if let Some(ref art) = pre.artifact_ref {
                hasher.update(b":art:");
                hasher.update(art.as_bytes());
            }
            if let Some(ref chk) = pre.required_check {
                hasher.update(b":chk:");
                hasher.update(chk.as_bytes());
            }
        }
        format!("sha256:{:x}", hasher.finalize())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn is_poisoned(&self, key: &IdempotencyKey) -> bool {
        self.entries.get(key).is_some_and(|entry| entry.poisoned)
    }

    pub fn committed_proposal(&self, key: &IdempotencyKey) -> Option<&ProviderProposal> {
        self.entries
            .get(key)
            .and_then(|entry| entry.committed_proposal.as_ref())
    }

    fn check_conflict(
        &self,
        request: &RunRequest,
    ) -> Result<Option<&IdempotencyEntry>, RunFailure> {
        let Some(existing) = self.entries.get(&request.idempotency_key) else {
            return Ok(None);
        };
        let fp = Self::fingerprint(request);
        if existing.request_fingerprint != fp {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::IdempotencyConflict {
                    key: request.idempotency_key.clone(),
                    existing_run_id: existing.run_id.clone(),
                },
                remediation: Some(Remediation::new(
                    "use a distinct idempotency_key for a different run request or replay the exact original request",
                )),
            });
        }
        Ok(Some(existing))
    }

    fn record(&mut self, request: &RunRequest, outcome: &RunOutcome) {
        let key = request.idempotency_key.clone();
        let snapshot = outcome.snapshot();
        let entry = IdempotencyEntry {
            request_fingerprint: Self::fingerprint(request),
            run_id: request.run_id.clone(),
            outcome: outcome.clone(),
            committed_proposal: snapshot.proposal.clone(),
            poisoned: snapshot.poison.is_some(),
        };
        if !self.entries.contains_key(&key) {
            if self.insertion_order.len() >= MAX_IDEMPOTENCY_LEDGER_ENTRIES {
                let oldest = self.insertion_order.remove(0);
                self.entries.remove(&oldest);
            }
            self.insertion_order.push(key.clone());
        }
        self.entries.insert(key, entry);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventKind(String);

impl EventKind {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn state(name: &str) -> Self {
        Self::new(format!("run.state.{name}"))
    }

    fn activity(name: &str) -> Self {
        Self::new(format!("run.activity.{name}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventCustody {
    pub session: SessionRef,
    pub task: TaskRef,
    pub work_unit: WorkUnitRef,
    pub repository: RepositoryRef,
    pub workspace: WorkspaceRef,
}

impl From<&CustodyEvidence> for EventCustody {
    fn from(evidence: &CustodyEvidence) -> Self {
        Self {
            session: evidence.session.clone(),
            task: evidence.task.clone(),
            work_unit: evidence.work_unit.clone(),
            repository: evidence.repository.clone(),
            workspace: evidence.workspace.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEvent {
    pub contract: ContractIdentity,
    pub event_id: EventId,
    pub run_id: RunId,
    pub correlation_id: CorrelationId,
    pub sequence: u64,
    pub occurred_at: DateTime<Utc>,
    pub source: String,
    pub kind: EventKind,
    pub state: Option<RunState>,
    pub custody: Option<EventCustody>,
    pub advisory_ref: Option<ApprovalInterlockRef>,
    pub approval_ref: Option<ApprovalInterlockRef>,
    pub approval_evidence_ref: Option<ApprovalEvidenceRef>,
    pub validation_ref: Option<ValidationEvidenceRef>,
    pub proof_ref: Option<ProofEvidenceRef>,
    pub failure: Option<FailureCode>,
    pub payload: serde_json::Value,
}

pub trait EventSink {
    fn publish(&mut self, event: RunEvent) -> Result<(), EventSinkError>;
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("event sink rejected event: {reason}")]
pub struct EventSinkError {
    pub reason: String,
}

#[derive(Debug, Default, Clone)]
pub struct InMemoryEventSink {
    events: Vec<RunEvent>,
}

impl InMemoryEventSink {
    pub fn events(&self) -> &[RunEvent] {
        &self.events
    }
}

impl EventSink for InMemoryEventSink {
    fn publish(&mut self, event: RunEvent) -> Result<(), EventSinkError> {
        self.events.push(event);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Prepared,
    ContextResolved,
    Executing,
    AwaitingApproval,
    Verifying,
    Ready,
    Blocked,
    Failed,
    Cancelled,
    HandedOff,
}

impl RunState {
    fn can_transition_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Prepared,
                Self::ContextResolved | Self::Failed | Self::Cancelled
            ) | (
                Self::ContextResolved,
                Self::Executing | Self::AwaitingApproval | Self::Failed | Self::Cancelled
            ) | (
                Self::AwaitingApproval,
                Self::Executing | Self::Blocked | Self::Failed | Self::Cancelled
            ) | (
                Self::Executing,
                Self::Verifying | Self::Failed | Self::Cancelled
            ) | (
                Self::Verifying,
                Self::Ready | Self::Failed | Self::Cancelled
            ) | (Self::Ready, Self::HandedOff)
                | (Self::Blocked, Self::Prepared | Self::HandedOff)
                | (Self::Failed, Self::Prepared | Self::HandedOff)
                | (Self::Cancelled, Self::Prepared | Self::HandedOff)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateTransition {
    pub from: RunState,
    pub to: RunState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remediation {
    pub action: String,
}

impl Remediation {
    pub fn new(action: impl Into<String>) -> Self {
        Self {
            action: action.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CustodyFailure {
    Missing {
        fields: Vec<CustodyField>,
    },
    WorkspaceNotAllowed {
        workspace: WorkspaceRef,
    },
    Rejected {
        reason: String,
    },
    ScopeDrift {
        field: CustodyField,
        expected: String,
        observed: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InvalidRequestReason {
    UnsupportedContract {
        id: String,
        version: String,
    },
    MissingCustody {
        fields: Vec<CustodyField>,
    },
    IdempotencyConflict {
        key: IdempotencyKey,
        existing_run_id: RunId,
    },
    InvalidRetryPolicy {
        reason: String,
    },
    InvalidResume {
        reason: String,
    },
    ApprovalMismatch {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ValidationFailure {
    DecapodRejected,
    EvidenceMissing,
    ControlPlane { source: DecapodPortError },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProofFailure {
    DecapodRejected,
    EvidenceMissing,
    ControlPlane { source: DecapodPortError },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureCode {
    InvalidRequest,
    Custody,
    Context,
    Provider,
    Validation,
    Proof,
    ControlPlane,
    EventSink,
    IllegalTransition,
    Cancelled,
    Poisoned,
    UncertainEffect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunFailure {
    InvalidRequest {
        reason: InvalidRequestReason,
        remediation: Option<Remediation>,
    },
    Custody {
        reason: CustodyFailure,
        receipt: Option<CustodyReceiptRef>,
        remediation: Option<Remediation>,
    },
    Context {
        reason: String,
        remediation: Option<Remediation>,
    },
    Provider {
        reason: ProviderError,
        remediation: Option<Remediation>,
    },
    Validation {
        reason: ValidationFailure,
        evidence: Option<ValidationEvidenceRef>,
        remediation: Option<Remediation>,
    },
    Proof {
        reason: ProofFailure,
        evidence: Option<ProofEvidenceRef>,
        remediation: Option<Remediation>,
    },
    Cancelled {
        stage: CancellationStage,
        reason: String,
        remediation: Option<Remediation>,
    },
    Poisoned {
        reason: String,
        original_code: FailureCode,
        remediation: Option<Remediation>,
    },
    UncertainEffect {
        work_class: WorkClass,
        reason: String,
        reconciliation: Box<ReconciliationStatus>,
        remediation: Option<Remediation>,
    },
}

impl RunFailure {
    pub fn code(&self) -> FailureCode {
        match self {
            Self::InvalidRequest { .. } => FailureCode::InvalidRequest,
            Self::Custody { .. } => FailureCode::Custody,
            Self::Context { .. } => FailureCode::Context,
            Self::Provider { .. } => FailureCode::Provider,
            Self::Validation { .. } => FailureCode::Validation,
            Self::Proof { .. } => FailureCode::Proof,
            Self::Cancelled { .. } => FailureCode::Cancelled,
            Self::Poisoned { .. } => FailureCode::Poisoned,
            Self::UncertainEffect { .. } => FailureCode::UncertainEffect,
        }
    }

    pub fn remediation(&self) -> Option<&Remediation> {
        match self {
            Self::InvalidRequest { remediation, .. }
            | Self::Custody { remediation, .. }
            | Self::Context { remediation, .. }
            | Self::Provider { remediation, .. }
            | Self::Validation { remediation, .. }
            | Self::Proof { remediation, .. }
            | Self::Cancelled { remediation, .. }
            | Self::Poisoned { remediation, .. }
            | Self::UncertainEffect { remediation, .. } => remediation.as_ref(),
        }
    }

    pub fn disposition(&self) -> ErrorDisposition {
        match self {
            Self::Provider { reason, .. } => reason.disposition(),
            Self::Validation {
                reason: ValidationFailure::ControlPlane { source },
                ..
            }
            | Self::Proof {
                reason: ProofFailure::ControlPlane { source },
                ..
            } => source.disposition(),
            Self::UncertainEffect { .. } => ErrorDisposition::UncertainEffect,
            Self::Cancelled { .. } => ErrorDisposition::Cancelled,
            Self::Poisoned { .. } => ErrorDisposition::TerminalBlocker,
            Self::InvalidRequest { .. }
            | Self::Custody { .. }
            | Self::Context { .. }
            | Self::Validation { .. }
            | Self::Proof { .. } => ErrorDisposition::Permanent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockedReason {
    Interlock {
        reference: ApprovalInterlockRef,
        remediation: Remediation,
    },
    ApprovalPending {
        reference: ApprovalInterlockRef,
        remediation: Remediation,
    },
    ApprovalDenied {
        reference: ApprovalInterlockRef,
        remediation: Remediation,
    },
    CrossRepoPrecondition {
        reference: ApprovalInterlockRef,
        upstream_repo_id: String,
        remediation: Remediation,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub contract: ContractIdentity,
    pub request: RunRequest,
    pub state: RunState,
    pub custody: Option<CustodyEvidence>,
    pub context: Option<ContextEvidence>,
    pub advisory: Option<AdvisoryEvidence>,
    pub approval: Option<ApprovalEvidence>,
    pub validation: Option<ValidationEvidence>,
    pub proof: Option<ProofEvidence>,
    pub blocked: Option<BlockedReason>,
    pub failure: Option<RunFailure>,
    pub transitions: Vec<StateTransition>,
    pub event_count: u64,
    #[serde(default)]
    pub proposal: Option<ProviderProposal>,
    #[serde(default)]
    pub original_failure: Option<RunFailure>,
    #[serde(default)]
    pub failure_history: Vec<FailureRecord>,
    #[serde(default)]
    pub retry_history: Vec<RetryAttemptRecord>,
    #[serde(default)]
    pub cancellation: Option<CancellationRecord>,
    #[serde(default)]
    pub poison: Option<PoisonRecord>,
    #[serde(default)]
    pub attempt_count: u32,
    /// Bounded read-only Inquisition context capsule hydrated during `ContextResolved` (#40).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inquisition_capsule: Option<InquisitionContextCapsule>,
    /// Evaluation of optional cross-repo preconditions verified before `Executing` (#40).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_repo_preconditions: Option<CrossRepoPreconditionEvaluation>,
    /// Zero-transcript custody handoff envelope emitted on `Blocked`/`Failed`/`Cancelled` (#40).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_envelope: Option<HandoffEnvelopeV2>,
    /// Structured receipt from emitting the handoff envelope via Decapod RPC (#40).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_emission_receipt: Option<HandoffEmissionReceipt>,
    /// Rejected hypotheses captured across blocked/failed attempts (#40).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rejected_hypotheses: Vec<RejectedHypothesisRecord>,
    /// Exact-integer resource metering receipt bound to custody and revision (#42).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_meter: Option<ResourceMeterReceipt>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RunOutcome {
    Ready(RunSnapshot),
    Blocked(RunSnapshot),
    Failed(RunSnapshot),
    Cancelled(RunSnapshot),
    HandedOff {
        terminal_state: RunState,
        snapshot: RunSnapshot,
    },
}

impl RunOutcome {
    pub fn snapshot(&self) -> &RunSnapshot {
        match self {
            Self::Ready(snapshot)
            | Self::Blocked(snapshot)
            | Self::Failed(snapshot)
            | Self::Cancelled(snapshot)
            | Self::HandedOff { snapshot, .. } => snapshot,
        }
    }

    /// Map this governed run outcome into a canonical non-blocking escalation
    /// disposition distinguishing actionable missing authority from terminal
    /// blockers (#8 / Decapod #2271).
    pub fn escalation_outcome(&self) -> EscalationOutcome {
        match self {
            Self::Ready(_)
            | Self::HandedOff {
                terminal_state: RunState::Ready,
                ..
            } => EscalationOutcome {
                disposition: EscalationDisposition::Proceed,
                actionable_missing_authority: false,
                terminal_blocker: false,
                unresolved_decision_ref: None,
                remediation: None,
                can_resume_independently: false,
            },
            Self::Blocked(snapshot)
            | Self::HandedOff {
                terminal_state: RunState::Blocked,
                snapshot,
            } => match &snapshot.blocked {
                Some(
                    BlockedReason::ApprovalPending {
                        reference,
                        remediation,
                    }
                    | BlockedReason::Interlock {
                        reference,
                        remediation,
                    },
                ) => EscalationOutcome {
                    disposition: EscalationDisposition::HumanDecision,
                    actionable_missing_authority: true,
                    terminal_blocker: false,
                    unresolved_decision_ref: Some(reference.clone()),
                    remediation: Some(remediation.clone()),
                    can_resume_independently: snapshot.state != RunState::HandedOff
                        && snapshot.poison.is_none(),
                },
                Some(BlockedReason::ApprovalDenied {
                    reference,
                    remediation,
                }) => EscalationOutcome {
                    disposition: EscalationDisposition::Blocked,
                    actionable_missing_authority: false,
                    terminal_blocker: true,
                    unresolved_decision_ref: Some(reference.clone()),
                    remediation: Some(remediation.clone()),
                    can_resume_independently: false,
                },
                Some(BlockedReason::CrossRepoPrecondition {
                    reference,
                    remediation,
                    ..
                }) => {
                    let has_conflicts = snapshot
                        .cross_repo_preconditions
                        .as_ref()
                        .is_some_and(|e| e.has_conflicts);
                    let only_abstentions =
                        snapshot.cross_repo_preconditions.as_ref().is_some_and(|e| {
                            e.has_abstentions
                                && !e.has_conflicts
                                && !e.outcomes.iter().any(|o| {
                                    matches!(o, CrossRepoPreconditionOutcome::Failed { .. })
                                })
                        });
                    EscalationOutcome {
                        disposition: EscalationDisposition::Blocked,
                        actionable_missing_authority: false,
                        terminal_blocker: !only_abstentions || has_conflicts,
                        unresolved_decision_ref: Some(reference.clone()),
                        remediation: Some(remediation.clone()),
                        can_resume_independently: only_abstentions
                            && snapshot.state != RunState::HandedOff
                            && snapshot.poison.is_none(),
                    }
                }
                None => EscalationOutcome {
                    disposition: EscalationDisposition::Blocked,
                    actionable_missing_authority: false,
                    terminal_blocker: true,
                    unresolved_decision_ref: None,
                    remediation: None,
                    can_resume_independently: false,
                },
            },
            Self::Cancelled(snapshot)
            | Self::HandedOff {
                terminal_state: RunState::Cancelled,
                snapshot,
            } => EscalationOutcome {
                disposition: EscalationDisposition::Cancelled,
                actionable_missing_authority: false,
                terminal_blocker: false,
                unresolved_decision_ref: None,
                remediation: Some(Remediation::new(
                    "resume from fresh authoritative Decapod state when ready to continue",
                )),
                can_resume_independently: snapshot.state != RunState::HandedOff
                    && snapshot.poison.is_none(),
            },
            Self::Failed(snapshot)
            | Self::HandedOff {
                terminal_state: RunState::Failed,
                snapshot,
            } => {
                if let Some(poison) = &snapshot.poison {
                    return EscalationOutcome {
                        disposition: EscalationDisposition::Poisoned,
                        actionable_missing_authority: false,
                        terminal_blocker: true,
                        unresolved_decision_ref: None,
                        remediation: Some(poison.remediation.clone()),
                        can_resume_independently: false,
                    };
                }
                if matches!(snapshot.failure, Some(RunFailure::Poisoned { .. })) {
                    return EscalationOutcome {
                        disposition: EscalationDisposition::Poisoned,
                        actionable_missing_authority: false,
                        terminal_blocker: true,
                        unresolved_decision_ref: None,
                        remediation: snapshot
                            .failure
                            .as_ref()
                            .and_then(RunFailure::remediation)
                            .cloned(),
                        can_resume_independently: false,
                    };
                }
                let disposition = snapshot
                    .failure
                    .as_ref()
                    .map(RunFailure::disposition)
                    .unwrap_or(ErrorDisposition::Permanent);
                let resumable = snapshot.state != RunState::HandedOff
                    && matches!(
                        disposition,
                        ErrorDisposition::Transient | ErrorDisposition::UncertainEffect
                    );
                EscalationOutcome {
                    disposition: if resumable {
                        EscalationDisposition::Reflect
                    } else {
                        EscalationDisposition::Blocked
                    },
                    actionable_missing_authority: false,
                    terminal_blocker: !resumable,
                    unresolved_decision_ref: None,
                    remediation: snapshot
                        .failure
                        .as_ref()
                        .and_then(RunFailure::remediation)
                        .cloned(),
                    can_resume_independently: resumable,
                }
            }
            Self::HandedOff { snapshot, .. } => EscalationOutcome {
                disposition: EscalationDisposition::Blocked,
                actionable_missing_authority: false,
                terminal_blocker: true,
                unresolved_decision_ref: None,
                remediation: snapshot
                    .failure
                    .as_ref()
                    .and_then(RunFailure::remediation)
                    .cloned(),
                can_resume_independently: false,
            },
        }
    }

    pub fn handoff(mut self) -> Result<Self, RunError> {
        let (terminal_state, snapshot) = match &mut self {
            Self::Ready(snapshot) => (RunState::Ready, snapshot),
            Self::Blocked(snapshot) => (RunState::Blocked, snapshot),
            Self::Failed(snapshot) => (RunState::Failed, snapshot),
            Self::Cancelled(snapshot) => (RunState::Cancelled, snapshot),
            Self::HandedOff { .. } => {
                return Err(RunError::IllegalTransition {
                    from: RunState::HandedOff,
                    to: RunState::HandedOff,
                });
            }
        };

        if !snapshot.state.can_transition_to(RunState::HandedOff) {
            return Err(RunError::IllegalTransition {
                from: snapshot.state,
                to: RunState::HandedOff,
            });
        }
        snapshot.transitions.push(StateTransition {
            from: snapshot.state,
            to: RunState::HandedOff,
        });
        snapshot.state = RunState::HandedOff;
        Ok(Self::HandedOff {
            terminal_state,
            snapshot: snapshot.clone(),
        })
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RunError {
    #[error("illegal run transition from {from:?} to {to:?}")]
    IllegalTransition { from: RunState, to: RunState },
    #[error(transparent)]
    EventSink(#[from] EventSinkError),
}

pub struct GovernedRunEngine<C, P, S> {
    control_plane: C,
    provider: P,
    event_sink: S,
    source: String,
    retry_policy: RetryPolicy,
    poison_policy: PoisonPolicy,
    ledger: IdempotencyLedger,
}

impl<C, P, S> GovernedRunEngine<C, P, S>
where
    C: DecapodControlPlane,
    P: ProviderTurn,
    S: EventSink,
{
    pub fn new(control_plane: C, provider: P, event_sink: S) -> Self {
        Self {
            control_plane,
            provider,
            event_sink,
            source: "pincher.governed-run".to_string(),
            retry_policy: RetryPolicy::bounded_default(),
            poison_policy: PoisonPolicy::bounded_default(),
            ledger: IdempotencyLedger::new(),
        }
    }

    pub fn with_retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    pub fn with_poison_policy(mut self, poison_policy: PoisonPolicy) -> Self {
        self.poison_policy = poison_policy;
        self
    }

    pub fn with_idempotency_ledger(mut self, ledger: IdempotencyLedger) -> Self {
        self.ledger = ledger;
        self
    }

    pub fn retry_policy(&self) -> &RetryPolicy {
        &self.retry_policy
    }

    pub fn poison_policy(&self) -> &PoisonPolicy {
        &self.poison_policy
    }

    pub fn idempotency_ledger(&self) -> &IdempotencyLedger {
        &self.ledger
    }

    pub fn run(&mut self, request: RunRequest) -> Result<RunOutcome, RunError> {
        let cancel = CancellationToken::new();
        self.run_with_cancellation(request, &cancel)
    }

    pub fn run_with_cancellation(
        &mut self,
        request: RunRequest,
        cancel: &CancellationToken,
    ) -> Result<RunOutcome, RunError> {
        if let Err(failure) = self.retry_policy.validate() {
            return self.failed_without_started_run(request, failure);
        }
        if let Err(failure) = self.poison_policy.validate() {
            return self.failed_without_started_run(request, failure);
        }
        if let Err(failure) = request.validate() {
            return self.failed_without_started_run(request, failure);
        }
        if let Err(failure) = self.ledger.check_conflict(&request) {
            return self.failed_without_started_run(request, failure);
        }
        if self.ledger.is_poisoned(&request.idempotency_key) {
            let failure = RunFailure::Poisoned {
                reason: format!(
                    "idempotency key `{}` is quarantined as poison work",
                    request.idempotency_key
                ),
                original_code: FailureCode::Poisoned,
                remediation: Some(Remediation::new(
                    "resolve the underlying failure and start a new governed work unit with a fresh idempotency_key",
                )),
            };
            return self.failed_without_started_run(request, failure);
        }

        let ctx = EngineCtx {
            control_plane: &self.control_plane,
            provider: &self.provider,
            retry_policy: &self.retry_policy,
            poison_policy: &self.poison_policy,
        };
        let mut session = RunSession::new(request.clone(), &self.source, &mut self.event_sink);
        session.snapshot.attempt_count = 1;
        session.emit_state(RunState::Prepared)?;

        if cancel.is_cancelled() {
            let outcome = session.finish_cancelled(
                CancellationStage::BeforeStart,
                cancel
                    .reason()
                    .unwrap_or_else(|| "cancelled before execution".to_string()),
                CancellationRaceOutcome::CancelledBeforeStart,
            )?;
            self.ledger.record(&request, &outcome);
            return Ok(outcome);
        }

        let missing = session.snapshot.request.custody.missing_fields();
        if !missing.is_empty() {
            let failure = RunFailure::InvalidRequest {
                reason: InvalidRequestReason::MissingCustody { fields: missing },
                remediation: Some(Remediation::new(
                    "bind the run to an active session, task, work unit, repository, and isolated workspace",
                )),
            };
            let outcome = session.finish_failure(
                WorkClass::ControlPlaneRead,
                ErrorDisposition::Permanent,
                failure,
                ctx.poison_policy,
            )?;
            self.ledger.record(&request, &outcome);
            return Ok(outcome);
        }

        let outcome = Self::execute_pipeline(&ctx, session, None, cancel)?;
        self.ledger.record(&request, &outcome);
        Ok(outcome)
    }

    /// Execute a request idempotently against the engine's [`IdempotencyLedger`].
    ///
    /// - Exact duplicate `(idempotency_key, fingerprint)` replays the recorded
    ///   [`RunOutcome`] with zero duplicate control-plane or provider calls.
    /// - Conflicting reuse of an `idempotency_key` with different request fields
    ///   fails closed with [`InvalidRequestReason::IdempotencyConflict`].
    pub fn run_idempotent(
        &mut self,
        request: RunRequest,
        cancel: &CancellationToken,
    ) -> Result<IdempotentRunResult, RunError> {
        if let Err(failure) = request.validate() {
            let outcome = self.failed_without_started_run(request, failure)?;
            return Ok(IdempotentRunResult {
                disposition: IdempotencyDisposition::Executed,
                outcome,
            });
        }
        match self.ledger.check_conflict(&request) {
            Ok(Some(existing)) => {
                return Ok(IdempotentRunResult {
                    disposition: IdempotencyDisposition::Replayed,
                    outcome: existing.outcome.clone(),
                });
            }
            Ok(None) => {}
            Err(failure) => {
                let outcome = self.failed_without_started_run(request, failure)?;
                return Ok(IdempotentRunResult {
                    disposition: IdempotencyDisposition::Executed,
                    outcome,
                });
            }
        }
        let outcome = self.run_with_cancellation(request, cancel)?;
        Ok(IdempotentRunResult {
            disposition: IdempotencyDisposition::Executed,
            outcome,
        })
    }

    /// Resume a blocked, cancelled, or transiently failed run from fresh
    /// authoritative Decapod state using the fail-closed default effect reconciler.
    pub fn resume(
        &mut self,
        previous: RunOutcome,
        resume_request: ResumeRequest,
    ) -> Result<RunOutcome, RunError> {
        let cancel = CancellationToken::new();
        self.resume_with_reconciler(previous, resume_request, &cancel, &FailClosedReconciler)
    }

    /// Resume with a cooperative [`CancellationToken`] and fail-closed default reconciler.
    pub fn resume_with_cancellation(
        &mut self,
        previous: RunOutcome,
        resume_request: ResumeRequest,
        cancel: &CancellationToken,
    ) -> Result<RunOutcome, RunError> {
        self.resume_with_reconciler(previous, resume_request, cancel, &FailClosedReconciler)
    }

    /// Resume from fresh authoritative Decapod state with an explicit [`EffectReconciler`]
    /// consulted whenever the prior attempt terminated in an uncertain-effect state.
    pub fn resume_with_reconciler<R: EffectReconciler>(
        &mut self,
        previous: RunOutcome,
        resume_request: ResumeRequest,
        cancel: &CancellationToken,
        reconciler: &R,
    ) -> Result<RunOutcome, RunError> {
        if let Err(failure) = self.retry_policy.validate() {
            return Ok(RunOutcome::Failed(Self::snapshot_with_failure(
                previous.snapshot().clone(),
                failure,
            )));
        }
        if let Err(failure) = self.poison_policy.validate() {
            return Ok(RunOutcome::Failed(Self::snapshot_with_failure(
                previous.snapshot().clone(),
                failure,
            )));
        }

        let prev_snapshot = match previous {
            RunOutcome::Ready(snapshot) => {
                return Err(RunError::IllegalTransition {
                    from: snapshot.state,
                    to: RunState::Prepared,
                });
            }
            RunOutcome::HandedOff { snapshot, .. } => {
                return Err(RunError::IllegalTransition {
                    from: snapshot.state,
                    to: RunState::Prepared,
                });
            }
            RunOutcome::Blocked(snapshot)
            | RunOutcome::Failed(snapshot)
            | RunOutcome::Cancelled(snapshot) => snapshot,
        };

        let request = prev_snapshot.request.clone();
        let ledger_poisoned = self.ledger.is_poisoned(&request.idempotency_key);
        let committed_from_ledger = self
            .ledger
            .committed_proposal(&request.idempotency_key)
            .cloned();
        let ctx = EngineCtx {
            control_plane: &self.control_plane,
            provider: &self.provider,
            retry_policy: &self.retry_policy,
            poison_policy: &self.poison_policy,
        };
        let mut session =
            RunSession::from_existing(prev_snapshot, &self.source, &mut self.event_sink);

        // 1. Quarantined poison work fails closed before touching control plane or provider.
        if session.snapshot.poison.is_some()
            || ledger_poisoned
            || matches!(session.snapshot.failure, Some(RunFailure::Poisoned { .. }))
        {
            let original_code = session
                .snapshot
                .original_failure
                .as_ref()
                .or(session.snapshot.failure.as_ref())
                .map(RunFailure::code)
                .unwrap_or(FailureCode::Poisoned);
            let failure = RunFailure::Poisoned {
                reason: format!(
                    "run `{}` is quarantined as poison work and cannot be resumed",
                    request.run_id
                ),
                original_code,
                remediation: Some(Remediation::new(
                    "inspect preserved original_failure and open a fresh governed work unit after root-cause repair",
                )),
            };
            session.transition(RunState::Prepared)?;
            session.emit_activity(
                EventKind::activity("poison_rejected"),
                serde_json::json!({ "idempotency_key": request.idempotency_key }),
            )?;
            let outcome = session.finish_failure(
                WorkClass::ControlPlaneRead,
                ErrorDisposition::TerminalBlocker,
                failure,
                &self.poison_policy,
            )?;
            self.ledger.record(&request, &outcome);
            return Ok(outcome);
        }

        // 2. Approval denial is a terminal blocker; refuse automatic resume without new work unit.
        if let Some(BlockedReason::ApprovalDenied {
            reference,
            remediation,
        }) = &session.snapshot.blocked
        {
            let failure = RunFailure::InvalidRequest {
                reason: InvalidRequestReason::InvalidResume {
                    reason: format!(
                        "approval `{reference}` was explicitly denied; cannot resume without new governed authority"
                    ),
                },
                remediation: Some(remediation.clone()),
            };
            session.transition(RunState::Prepared)?;
            let outcome = session.finish_failure(
                WorkClass::ControlPlaneRead,
                ErrorDisposition::TerminalBlocker,
                failure,
                &self.poison_policy,
            )?;
            self.ledger.record(&request, &outcome);
            return Ok(outcome);
        }

        // 3. Custody and scope immutability check — resume CANNOT silently alter custody or scope.
        if let Err(failure) = Self::verify_resume_scope(&session.snapshot, &resume_request) {
            session.transition(RunState::Prepared)?;
            let outcome = session.finish_failure(
                WorkClass::ControlPlaneRead,
                ErrorDisposition::Permanent,
                failure,
                &self.poison_policy,
            )?;
            self.ledger.record(&request, &outcome);
            return Ok(outcome);
        }

        // 4. Transition back to Prepared for fresh authoritative Decapod readback.
        session.snapshot.attempt_count = session.snapshot.attempt_count.saturating_add(1);
        session.transition(RunState::Prepared)?;
        session.emit_activity(
            EventKind::activity("resumed"),
            serde_json::json!({
                "attempt": session.snapshot.attempt_count,
                "idempotency_key": request.idempotency_key,
            }),
        )?;
        session.emit_state(RunState::Prepared)?;

        if cancel.is_cancelled() {
            let outcome = session.finish_cancelled(
                CancellationStage::BeforeStart,
                cancel
                    .reason()
                    .unwrap_or_else(|| "cancelled before resume readback".to_string()),
                CancellationRaceOutcome::CancelledBeforeStart,
            )?;
            self.ledger.record(&request, &outcome);
            return Ok(outcome);
        }

        // 5. Reconcile any prior uncertain effect BEFORE executing provider/validation again.
        let uncertain_class = Self::pending_uncertain_work_class(&session.snapshot);
        if let Some(work_class) = uncertain_class {
            // Re-validate custody first so reconciler receives authoritative custody evidence.
            let custody = match Self::read_custody_bounded(&ctx, &mut session, cancel)? {
                StepResult::Ok(custody) => custody,
                StepResult::Done(outcome) => {
                    self.ledger.record(&request, &outcome);
                    return Ok(*outcome);
                }
            };
            if let Err(failure) =
                Self::verify_custody_evidence_matches_binding(&request.custody, &custody)
            {
                let outcome = session.finish_failure(
                    WorkClass::ControlPlaneRead,
                    ErrorDisposition::Permanent,
                    failure,
                    &self.poison_policy,
                )?;
                self.ledger.record(&request, &outcome);
                return Ok(outcome);
            }
            let status = match &resume_request.reconciliation {
                Some(explicit) => explicit.clone(),
                None => match reconciler.reconcile_uncertain_effect(
                    &custody,
                    &request.idempotency_key,
                    work_class,
                ) {
                    Ok(status) => status,
                    Err(err) => ReconciliationStatus::StillUncertain {
                        reason: err.to_string(),
                    },
                },
            };
            session.emit_activity(
                EventKind::activity("effect_reconciled"),
                serde_json::json!({
                    "work_class": work_class,
                    "status": status,
                }),
            )?;
            match status {
                ReconciliationStatus::VerifiedNotApplied => {
                    session.snapshot.failure = None;
                }
                ReconciliationStatus::VerifiedApplied {
                    proposal,
                    validation,
                    proof,
                } => {
                    if let Some(p) = proposal {
                        session.snapshot.proposal = Some(p);
                    }
                    if let Some(v) = validation {
                        session.snapshot.validation = Some(v);
                    }
                    if let Some(p) = proof {
                        session.snapshot.proof = Some(p);
                    }
                    session.snapshot.failure = None;
                }
                ReconciliationStatus::StillUncertain { reason } => {
                    let failure = RunFailure::UncertainEffect {
                        work_class,
                        reason: reason.clone(),
                        reconciliation: Box::new(ReconciliationStatus::StillUncertain { reason }),
                        remediation: Some(Remediation::new(
                            "reconcile the uncertain side effect with authoritative Decapod state before retrying",
                        )),
                    };
                    let outcome = session.finish_failure(
                        work_class,
                        ErrorDisposition::UncertainEffect,
                        failure,
                        &self.poison_policy,
                    )?;
                    self.ledger.record(&request, &outcome);
                    return Ok(outcome);
                }
                ReconciliationStatus::NotRequired => {
                    let failure = RunFailure::UncertainEffect {
                        work_class,
                        reason: "resume of an uncertain effect requires explicit VerifiedNotApplied or VerifiedApplied reconciliation".to_string(),
                        reconciliation: Box::new(ReconciliationStatus::NotRequired),
                        remediation: Some(Remediation::new(
                            "provide authoritative effect reconciliation before retrying",
                        )),
                    };
                    let outcome = session.finish_failure(
                        work_class,
                        ErrorDisposition::UncertainEffect,
                        failure,
                        &self.poison_policy,
                    )?;
                    self.ledger.record(&request, &outcome);
                    return Ok(outcome);
                }
            }
        }

        // Preserve any previously committed proposal from the ledger if snapshot did not retain it.
        if session.snapshot.proposal.is_none()
            && let Some(committed) = committed_from_ledger
        {
            session.snapshot.proposal = Some(committed);
        }

        let outcome = Self::execute_pipeline(&ctx, session, Some(&resume_request), cancel)?;
        self.ledger.record(&request, &outcome);
        Ok(outcome)
    }

    /// Handle a cancellation request that raced with an already-terminal outcome.
    ///
    /// Terminal authority (`Ready`, `Blocked`, `Failed`, `Cancelled`, `HandedOff`)
    /// is never overwritten; the race is recorded as an observable event and
    /// returned explicitly as [`CancellationRaceOutcome::AlreadyTerminal`].
    pub fn cancel_outcome(
        &mut self,
        outcome: RunOutcome,
        reason: impl Into<String>,
    ) -> Result<(RunOutcome, CancellationRaceOutcome), RunError> {
        let reason = reason.into();
        let snapshot = outcome.snapshot();
        let event = RunEvent {
            contract: snapshot.contract.clone(),
            event_id: EventId::new(format!(
                "{}-cancel-race-{}",
                snapshot.request.run_id,
                snapshot.event_count + 1
            ))
            .map_err(|_| RunError::IllegalTransition {
                from: snapshot.state,
                to: snapshot.state,
            })?,
            run_id: snapshot.request.run_id.clone(),
            correlation_id: snapshot.request.correlation_id.clone(),
            sequence: snapshot.event_count + 1,
            occurred_at: Utc::now(),
            source: self.source.clone(),
            kind: EventKind::activity("cancellation_raced_terminal"),
            state: Some(snapshot.state),
            custody: snapshot.custody.as_ref().map(EventCustody::from),
            advisory_ref: snapshot
                .advisory
                .as_ref()
                .and_then(|evidence| evidence.reference.clone()),
            approval_ref: snapshot.blocked.as_ref().map(|reason| match reason {
                BlockedReason::Interlock { reference, .. }
                | BlockedReason::ApprovalPending { reference, .. }
                | BlockedReason::ApprovalDenied { reference, .. }
                | BlockedReason::CrossRepoPrecondition { reference, .. } => reference.clone(),
            }),
            approval_evidence_ref: snapshot
                .approval
                .as_ref()
                .map(|evidence| evidence.reference.clone()),
            validation_ref: snapshot.validation.as_ref().map(|e| e.reference.clone()),
            proof_ref: snapshot.proof.as_ref().map(|e| e.reference.clone()),
            failure: snapshot.failure.as_ref().map(RunFailure::code),
            payload: serde_json::json!({
                "race_outcome": CancellationRaceOutcome::AlreadyTerminal,
                "terminal_state": snapshot.state,
                "reason": reason,
            }),
        };
        self.event_sink.publish(event)?;
        Ok((outcome, CancellationRaceOutcome::AlreadyTerminal))
    }

    fn execute_pipeline(
        ctx: &EngineCtx<'_, C, P>,
        mut session: RunSession<'_>,
        resume_request: Option<&ResumeRequest>,
        cancel: &CancellationToken,
    ) -> Result<RunOutcome, RunError> {
        let pipeline_started = Instant::now();
        // 1. Fresh authoritative custody readback.
        let custody = match Self::read_custody_bounded(ctx, &mut session, cancel)? {
            StepResult::Ok(custody) => custody,
            StepResult::Done(outcome) => {
                return Ok(Self::attach_handoff_and_meter(
                    ctx.control_plane,
                    *outcome,
                    pipeline_started,
                ));
            }
        };
        if let Err(failure) = Self::verify_custody_evidence_matches_binding(
            &session.snapshot.request.custody,
            &custody,
        ) {
            let outcome = session.finish_failure(
                WorkClass::ControlPlaneRead,
                ErrorDisposition::Permanent,
                failure,
                ctx.poison_policy,
            )?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }
        if !custody.workspace_allowed {
            let outcome = session.finish_failure(
                WorkClass::ControlPlaneRead,
                ErrorDisposition::Permanent,
                RunFailure::Custody {
                    reason: CustodyFailure::WorkspaceNotAllowed {
                        workspace: custody.workspace.clone(),
                    },
                    receipt: Some(custody.receipt.clone()),
                    remediation: Some(Remediation::new(
                        "enter the Decapod-approved isolated workspace",
                    )),
                },
                ctx.poison_policy,
            )?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }

        if cancel.is_cancelled() {
            session.snapshot.custody = Some(custody);
            let outcome = session.finish_cancelled(
                CancellationStage::Custody,
                cancel
                    .reason()
                    .unwrap_or_else(|| "cancelled after custody validation".to_string()),
                CancellationRaceOutcome::CancelledBeforeEffect,
            )?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }

        // 2. Fresh authoritative context readback.
        let context = match Self::read_context_bounded(ctx, &mut session, &custody, cancel)? {
            StepResult::Ok(context) => context,
            StepResult::Done(outcome) => {
                return Ok(Self::attach_handoff_and_meter(
                    ctx.control_plane,
                    *outcome,
                    pipeline_started,
                ));
            }
        };

        session.snapshot.custody = Some(custody.clone());
        session.snapshot.context = Some(context.clone());
        session.transition(RunState::ContextResolved)?;
        session.emit_state(RunState::ContextResolved)?;

        // 2b. Optional bounded read-only Inquisition context capsule hydration (#40).
        // `grants_readiness == false` is strictly enforced fail-closed; unavailable optional
        // surfaces stay honestly `unavailable` / `stale`.
        match ctx
            .control_plane
            .hydrate_inquisition_capsule(&custody, &context)
        {
            Ok(Some(capsule)) => {
                if capsule.grants_readiness
                    || capsule.handoff.grants_readiness
                    || capsule.impact.grants_readiness
                    || capsule.sdlc_observations.iter().any(|o| o.grants_readiness)
                {
                    let failure = RunFailure::Context {
                        reason: "READINESS_ESCALATION_DENIED: Inquisition context capsule attempted to claim grants_readiness=true".to_string(),
                        remediation: Some(Remediation::new(
                            "ensure Decapod Inquisition context capsules strictly enforce grants_readiness=false",
                        )),
                    };
                    let outcome = session.finish_failure(
                        WorkClass::ControlPlaneRead,
                        ErrorDisposition::Permanent,
                        failure,
                        ctx.poison_policy,
                    )?;
                    return Ok(Self::attach_handoff_and_meter(
                        ctx.control_plane,
                        outcome,
                        pipeline_started,
                    ));
                }
                session.snapshot.inquisition_capsule = Some(capsule.clone());
                session.emit_activity(
                    EventKind::activity("inquisition_hydrated"),
                    serde_json::json!({
                        "capsule_digest": capsule.capsule_digest,
                        "freshness": capsule.freshness,
                        "grants_readiness": false,
                        "unavailable_surfaces": capsule.unavailable_surfaces,
                        "sdlc_observation_count": capsule.sdlc_observations.len(),
                    }),
                )?;
            }
            Ok(None) => {}
            Err(err) => {
                let fallback = InquisitionContextCapsule::unavailable(
                    None,
                    format!("inquisition hydration unavailable: {err}"),
                );
                session.snapshot.inquisition_capsule = Some(fallback.clone());
                session.emit_activity(
                    EventKind::activity("inquisition_hydrated"),
                    serde_json::json!({
                        "capsule_digest": fallback.capsule_digest,
                        "freshness": fallback.freshness,
                        "grants_readiness": false,
                        "unavailable_surfaces": fallback.unavailable_surfaces,
                    }),
                )?;
            }
        }

        if cancel.is_cancelled() {
            let outcome = session.finish_cancelled(
                CancellationStage::Context,
                cancel
                    .reason()
                    .unwrap_or_else(|| "cancelled after context resolution".to_string()),
                CancellationRaceOutcome::CancelledBeforeEffect,
            )?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }

        // 2c. Optional cross-repo input preconditions verified via Decapod BEFORE Executing (#40).
        // CustodyBinding remains strictly single-repository; abstentions/conflicts NEVER default to allow.
        if !session.snapshot.request.cross_repo_preconditions.is_empty() {
            let preconditions = session.snapshot.request.cross_repo_preconditions.clone();
            let evaluation = evaluate_cross_repo_preconditions(&preconditions, |pre| {
                ctx.control_plane
                    .verify_cross_repo_precondition(&custody, pre)
            });
            session.snapshot.cross_repo_preconditions = Some(evaluation.clone());
            session.emit_activity(
                EventKind::activity("cross_repo_preconditions_evaluated"),
                serde_json::json!({
                    "all_satisfied": evaluation.all_satisfied,
                    "has_conflicts": evaluation.has_conflicts,
                    "has_abstentions": evaluation.has_abstentions,
                    "grants_downstream_authority": false,
                    "count": evaluation.outcomes.len(),
                }),
            )?;
            if !evaluation.all_satisfied {
                let (upstream_repo_id, code, reason) = evaluation
                    .outcomes
                    .iter()
                    .find_map(|o| match o {
                        CrossRepoPreconditionOutcome::Conflict {
                            precondition,
                            code,
                            reason,
                            ..
                        }
                        | CrossRepoPreconditionOutcome::Failed {
                            precondition,
                            code,
                            reason,
                        }
                        | CrossRepoPreconditionOutcome::Abstained {
                            precondition,
                            code,
                            reason,
                        } => Some((
                            precondition.upstream_repo_id.clone(),
                            code.clone(),
                            reason.clone(),
                        )),
                        CrossRepoPreconditionOutcome::Verified { .. } => None,
                    })
                    .unwrap_or_else(|| {
                        (
                            "unknown".to_string(),
                            "CROSS_REPO_PRECONDITION_UNSATISFIED".to_string(),
                            "one or more cross-repo preconditions were not verified".to_string(),
                        )
                    });
                session
                    .snapshot
                    .rejected_hypotheses
                    .push(RejectedHypothesisRecord {
                        hypothesis_id: format!(
                            "hyp_{}",
                            ulid::Ulid::new().to_string().to_lowercase()
                        ),
                        summary: format!(
                            "Proceed to Executing with cross-repo precondition on `{upstream_repo_id}`"
                        ),
                        failure_reason: format!("{code}: {reason}"),
                        evidence_refs: preconditions
                            .iter()
                            .map(CrossRepoPrecondition::canonical_xrepo_ref)
                            .collect(),
                        recorded_at: Utc::now(),
                    });
                let reference = ApprovalInterlockRef::new(format!(
                    "xrepo:precondition:{code}:{upstream_repo_id}"
                ))
                .unwrap_or_else(|_| {
                    ApprovalInterlockRef::new("xrepo:precondition:unsatisfied")
                        .expect("non-empty ref")
                });
                let outcome = session.finish_blocked(BlockedReason::CrossRepoPrecondition {
                    reference,
                    upstream_repo_id,
                    remediation: Remediation::new(format!("{code}: {reason}")),
                })?;
                return Ok(Self::attach_handoff_and_meter(
                    ctx.control_plane,
                    outcome,
                    pipeline_started,
                ));
            }
        }

        // 3. Fresh authoritative interlock evaluation.
        let interlocks =
            match Self::evaluate_interlocks_bounded(ctx, &mut session, &custody, &context, cancel)?
            {
                StepResult::Ok(decision) => decision,
                StepResult::Done(outcome) => return Ok(*outcome),
            };

        if let InterlockDecision::Block {
            reference,
            remediation,
        } = &interlocks
        {
            let outcome = session.finish_blocked(BlockedReason::Interlock {
                reference: reference.clone(),
                remediation: remediation.clone(),
            })?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }

        if let InterlockDecision::Allow { advisory } = interlocks {
            session.snapshot.advisory = advisory;
            if session.snapshot.advisory.is_some() {
                session.emit_activity(EventKind::activity("advisory"), serde_json::Value::Null)?;
            }
        }

        if cancel.is_cancelled() {
            return session.finish_cancelled(
                CancellationStage::Interlocks,
                cancel
                    .reason()
                    .unwrap_or_else(|| "cancelled after interlock evaluation".to_string()),
                CancellationRaceOutcome::CancelledBeforeEffect,
            );
        }

        // 4. Fresh authoritative approval status readback.
        let approval =
            match Self::read_approval_bounded(ctx, &mut session, &custody, &context, cancel)? {
                StepResult::Ok(status) => status,
                StepResult::Done(outcome) => return Ok(*outcome),
            };

        let was_blocked_for_approval = matches!(
            session.snapshot.blocked,
            Some(BlockedReason::ApprovalPending { .. } | BlockedReason::Interlock { .. })
        );

        match approval {
            ApprovalStatus::NotRequired => {
                if let Some(resume_req) = resume_request
                    && let Some(expected_ref) = &resume_req.expected_approval_ref
                {
                    return session.finish_failure(
                        WorkClass::ControlPlaneRead,
                        ErrorDisposition::Permanent,
                        RunFailure::InvalidRequest {
                            reason: InvalidRequestReason::ApprovalMismatch {
                                reason: format!(
                                    "expected approval `{expected_ref}` but Decapod reported NotRequired"
                                ),
                            },
                            remediation: Some(Remediation::new(
                                "verify authoritative Decapod approval status before resuming",
                            )),
                        },
                        ctx.poison_policy,
                    );
                }
                session.snapshot.blocked = None;
            }
            ApprovalStatus::Granted { evidence } => {
                if let Some(resume_req) = resume_request {
                    if let Some(expected_ref) = &resume_req.expected_approval_ref
                        && &evidence.reference != expected_ref
                    {
                        return session.finish_failure(
                            WorkClass::ControlPlaneRead,
                            ErrorDisposition::Permanent,
                            RunFailure::InvalidRequest {
                                reason: InvalidRequestReason::ApprovalMismatch {
                                    reason: format!(
                                        "Decapod returned approval `{}` which does not match expected `{expected_ref}`",
                                        evidence.reference
                                    ),
                                },
                                remediation: Some(Remediation::new(
                                    "reject foreign or stale approval and re-read authoritative Decapod decision",
                                )),
                            },
                            ctx.poison_policy,
                        );
                    }
                    if resume_req
                        .consumed_approval_refs
                        .contains(&evidence.reference)
                    {
                        return session.finish_failure(
                            WorkClass::ControlPlaneRead,
                            ErrorDisposition::Permanent,
                            RunFailure::InvalidRequest {
                                reason: InvalidRequestReason::ApprovalMismatch {
                                    reason: format!(
                                        "approval `{}` was already consumed and cannot be replayed",
                                        evidence.reference
                                    ),
                                },
                                remediation: Some(Remediation::new(
                                    "obtain a fresh Decapod approval receipt for this work unit",
                                )),
                            },
                            ctx.poison_policy,
                        );
                    }
                }
                session.snapshot.approval = Some(evidence.clone());
                session.snapshot.blocked = None;
                if was_blocked_for_approval {
                    session.emit_activity(
                        EventKind::activity("approval_resumed"),
                        serde_json::json!({ "approval_evidence_ref": evidence.reference }),
                    )?;
                }
            }
            ApprovalStatus::Pending {
                reference,
                remediation,
            } => {
                let outcome = session.finish_blocked(BlockedReason::ApprovalPending {
                    reference,
                    remediation,
                })?;
                return Ok(Self::attach_handoff_and_meter(
                    ctx.control_plane,
                    outcome,
                    pipeline_started,
                ));
            }
            ApprovalStatus::Denied {
                reference,
                remediation,
            } => {
                let outcome = session.finish_blocked(BlockedReason::ApprovalDenied {
                    reference,
                    remediation,
                })?;
                return Ok(Self::attach_handoff_and_meter(
                    ctx.control_plane,
                    outcome,
                    pipeline_started,
                ));
            }
        }

        if cancel.is_cancelled() {
            let outcome = session.finish_cancelled(
                CancellationStage::Approval,
                cancel
                    .reason()
                    .unwrap_or_else(|| "cancelled before inference".to_string()),
                CancellationRaceOutcome::CancelledBeforeEffect,
            )?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }

        session.transition(RunState::Executing)?;
        session.emit_state(RunState::Executing)?;

        // 5. Provider turn — reuse already-committed proposal on resume to prevent duplicate side effects.
        let proposal = if let Some(existing_proposal) = session.snapshot.proposal.clone() {
            session.emit_activity(
                EventKind::activity("proposal_reused"),
                serde_json::json!({
                    "proposal_ref": existing_proposal.reference,
                    "idempotency_key": session.snapshot.request.idempotency_key,
                }),
            )?;
            existing_proposal
        } else {
            let inferred = match Self::infer_bounded(ctx, &mut session, &custody, &context, cancel)?
            {
                StepResult::Ok(proposal) => proposal,
                StepResult::Done(outcome) => {
                    return Ok(Self::attach_handoff_and_meter(
                        ctx.control_plane,
                        *outcome,
                        pipeline_started,
                    ));
                }
            };
            session.snapshot.proposal = Some(inferred.clone());
            session.emit_activity(
                EventKind::activity("proposal_received"),
                serde_json::json!({ "proposal_ref": inferred.reference }),
            )?;
            if cancel.is_cancelled() {
                let outcome = session.finish_cancelled(
                    CancellationStage::Inference,
                    cancel.reason().unwrap_or_else(|| {
                        "cancelled after provider proposal committed".to_string()
                    }),
                    CancellationRaceOutcome::RacedAfterEffectCommitted,
                )?;
                return Ok(Self::attach_handoff_and_meter(
                    ctx.control_plane,
                    outcome,
                    pipeline_started,
                ));
            }
            inferred
        };

        session.transition(RunState::Verifying)?;
        session.emit_state(RunState::Verifying)?;

        // 6. Authoritative validation (always re-checked unless verified applied by reconciler).
        let validation =
            match Self::validate_bounded(ctx, &mut session, &custody, &context, &proposal, cancel)?
            {
                StepResult::Ok(validation) => validation,
                StepResult::Done(outcome) => {
                    return Ok(Self::attach_handoff_and_meter(
                        ctx.control_plane,
                        *outcome,
                        pipeline_started,
                    ));
                }
            };
        session.snapshot.validation = Some(validation.clone());
        if !validation.passed {
            let outcome = session.finish_failure(
                WorkClass::Validation,
                ErrorDisposition::Permanent,
                RunFailure::Validation {
                    reason: ValidationFailure::DecapodRejected,
                    evidence: Some(validation.reference),
                    remediation: Some(Remediation::new(
                        "resolve the failed Decapod validation gate",
                    )),
                },
                ctx.poison_policy,
            )?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }

        if cancel.is_cancelled() {
            let outcome = session.finish_cancelled(
                CancellationStage::Validation,
                cancel
                    .reason()
                    .unwrap_or_else(|| "cancelled after validation evidence recorded".to_string()),
                CancellationRaceOutcome::RacedAfterEffectCommitted,
            )?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }

        // 7. Authoritative proof acquisition.
        let proof =
            match Self::obtain_proof_bounded(ctx, &mut session, &custody, &validation, cancel)? {
                StepResult::Ok(proof) => proof,
                StepResult::Done(outcome) => {
                    return Ok(Self::attach_handoff_and_meter(
                        ctx.control_plane,
                        *outcome,
                        pipeline_started,
                    ));
                }
            };
        session.snapshot.proof = Some(proof.clone());
        if !proof.backed {
            let outcome = session.finish_failure(
                WorkClass::Proof,
                ErrorDisposition::Permanent,
                RunFailure::Proof {
                    reason: ProofFailure::DecapodRejected,
                    evidence: Some(proof.reference),
                    remediation: Some(Remediation::new(
                        "resolve the missing or failed Decapod proof gate",
                    )),
                },
                ctx.poison_policy,
            )?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }

        if cancel.is_cancelled() {
            let outcome = session.finish_cancelled(
                CancellationStage::Proof,
                cancel
                    .reason()
                    .unwrap_or_else(|| "cancelled after proof evidence recorded".to_string()),
                CancellationRaceOutcome::RacedAfterEffectCommitted,
            )?;
            return Ok(Self::attach_handoff_and_meter(
                ctx.control_plane,
                outcome,
                pipeline_started,
            ));
        }

        session.snapshot.failure = None;
        session.transition(RunState::Ready)?;
        session.emit_state(RunState::Ready)?;
        Ok(Self::attach_handoff_and_meter(
            ctx.control_plane,
            RunOutcome::Ready(session.snapshot),
            pipeline_started,
        ))
    }

    fn attach_handoff_and_meter(
        control_plane: &C,
        mut outcome: RunOutcome,
        started: Instant,
    ) -> RunOutcome {
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let is_non_ready_terminal = matches!(
            outcome,
            RunOutcome::Blocked(_) | RunOutcome::Failed(_) | RunOutcome::Cancelled(_)
        );

        let snapshot = match &mut outcome {
            RunOutcome::Ready(s)
            | RunOutcome::Blocked(s)
            | RunOutcome::Failed(s)
            | RunOutcome::Cancelled(s)
            | RunOutcome::HandedOff { snapshot: s, .. } => s,
        };

        // 1. Emit exact-integer ResourceMeterReceipt bound to CustodyBinding (#42).
        let mut meter = ResourceMeterAccumulator::new(
            snapshot.request.run_id.as_str(),
            snapshot.request.custody.clone(),
            "governed_provider_turn",
            "governed_run_engine",
        );
        meter.record_wall_clock_ms(elapsed_ms);
        for _ in 0..snapshot.retry_history.len() {
            meter.record_retry();
        }
        let receipt = meter.finalize_receipt(snapshot.request.resource_budget_cap.as_ref());
        if let Some(ref custody) = snapshot.custody {
            let _ = control_plane.record_resource_meter(custody, &receipt);
        }
        snapshot.resource_meter = Some(receipt);

        // 2. On Blocked / Failed / Cancelled runs, emit decapod.handoff-envelope.v2
        //    zero-transcript custody packet + rejected-hypothesis records back through
        //    Decapod RPCs (#40).
        if is_non_ready_terminal {
            let terminal_state = match snapshot.state {
                RunState::Blocked => "blocked",
                RunState::Failed => "failed",
                RunState::Cancelled => "cancelled",
                _ => "interrupted",
            };
            let mut evidence_refs = Vec::new();
            if let Some(ref c) = snapshot.custody {
                evidence_refs.push(c.receipt.as_str().to_string());
            }
            if let Some(ref ctx_ev) = snapshot.context {
                evidence_refs.push(ctx_ev.reference.as_str().to_string());
            }
            if let Some(ref val) = snapshot.validation {
                evidence_refs.push(val.reference.as_str().to_string());
            }
            if let Some(ref prf) = snapshot.proof {
                evidence_refs.push(prf.reference.as_str().to_string());
            }
            let mut open_obligations = Vec::new();
            if let Some(ref blocked) = snapshot.blocked {
                match blocked {
                    BlockedReason::Interlock {
                        reference,
                        remediation,
                    }
                    | BlockedReason::ApprovalPending {
                        reference,
                        remediation,
                    }
                    | BlockedReason::ApprovalDenied {
                        reference,
                        remediation,
                    }
                    | BlockedReason::CrossRepoPrecondition {
                        reference,
                        remediation,
                        ..
                    } => {
                        evidence_refs.push(reference.as_str().to_string());
                        open_obligations.push(redact_secrets(&remediation.action));
                    }
                }
            }
            if let Some(ref failure) = snapshot.failure {
                if let Some(rem) = failure.remediation() {
                    open_obligations.push(redact_secrets(&rem.action));
                }
                if snapshot.rejected_hypotheses.is_empty() {
                    snapshot.rejected_hypotheses.push(RejectedHypothesisRecord {
                        hypothesis_id: format!(
                            "hyp_{}",
                            ulid::Ulid::new().to_string().to_lowercase()
                        ),
                        summary: format!(
                            "Attempted governed execution for {}",
                            snapshot.request.intent_id
                        ),
                        failure_reason: redact_secrets(&format!("{failure:?}")),
                        evidence_refs: evidence_refs.clone(),
                        recorded_at: Utc::now(),
                    });
                }
            }
            let mut unresolved_assumptions = Vec::new();
            let mut consumed_capsule_digests = Vec::new();
            if let Some(ref cap) = snapshot.inquisition_capsule {
                consumed_capsule_digests.push(cap.capsule_digest.clone());
                unresolved_assumptions.extend(cap.handoff.epistemic_unknowns.iter().cloned());
                open_obligations.extend(cap.handoff.open_obligations.iter().cloned());
            }
            let repo_id = snapshot
                .custody
                .as_ref()
                .map(|c| c.repository.as_str().to_string())
                .or_else(|| {
                    snapshot
                        .request
                        .custody
                        .repository
                        .as_ref()
                        .map(|r| r.as_str().to_string())
                })
                .unwrap_or_else(|| "unknown-repo".to_string());
            let commit_sha = snapshot
                .inquisition_capsule
                .as_ref()
                .and_then(|c| c.anchor.as_ref())
                .map(|a| a.commit_sha.clone());
            let envelope = HandoffEnvelopeV2 {
                schema_version: HANDOFF_ENVELOPE_V2_SCHEMA_VERSION.to_string(),
                envelope_id: format!("hndv2_{}", ulid::Ulid::new().to_string().to_lowercase()),
                run_id: snapshot.request.run_id.as_str().to_string(),
                intent_id: snapshot.request.intent_id.as_str().to_string(),
                correlation_id: snapshot.request.correlation_id.as_str().to_string(),
                converged_intent: snapshot.request.intent_id.as_str().to_string(),
                terminal_state: terminal_state.to_string(),
                repo_id,
                branch: snapshot
                    .custody
                    .as_ref()
                    .map(|c| c.workspace.as_str().to_string()),
                commit_sha,
                base_sha: None,
                task_id: snapshot
                    .custody
                    .as_ref()
                    .map(|c| c.task.as_str().to_string())
                    .or_else(|| {
                        snapshot
                            .request
                            .custody
                            .task
                            .as_ref()
                            .map(|t| t.as_str().to_string())
                    }),
                work_unit_id: snapshot
                    .custody
                    .as_ref()
                    .map(|c| c.work_unit.as_str().to_string())
                    .or_else(|| {
                        snapshot
                            .request
                            .custody
                            .work_unit
                            .as_ref()
                            .map(|w| w.as_str().to_string())
                    }),
                lease_generation: None,
                evidence_refs,
                unresolved_assumptions,
                open_obligations,
                rejected_hypotheses: snapshot.rejected_hypotheses.clone(),
                consumed_capsule_digests,
                raw_transcript_included: false,
                grants_readiness: false,
                envelope_digest: String::new(),
                created_at: Utc::now(),
            };
            if let Ok(finalized) = envelope.finalize() {
                if let Some(ref custody) = snapshot.custody
                    && let Ok(emission) = control_plane.emit_handoff_envelope(custody, &finalized)
                {
                    snapshot.handoff_emission_receipt = Some(emission);
                }
                snapshot.handoff_envelope = Some(finalized);
            }
        }

        outcome
    }

    fn read_custody_bounded(
        ctx: &EngineCtx<'_, C, P>,
        session: &mut RunSession<'_>,
        cancel: &CancellationToken,
    ) -> Result<StepResult<CustodyEvidence>, RunError> {
        let budget = ctx.retry_policy.budget(WorkClass::ControlPlaneRead).clone();
        let binding = session.snapshot.request.custody.clone();
        for attempt in 1..=budget.max_attempts {
            if cancel.is_cancelled() {
                return Ok(StepResult::Done(Box::new(
                    session.finish_cancelled_in_place(
                        CancellationStage::Custody,
                        cancel
                            .reason()
                            .unwrap_or_else(|| "cancelled before custody validation".to_string()),
                        CancellationRaceOutcome::CancelledBeforeEffect,
                    )?,
                )));
            }
            match ctx.control_plane.validate_custody(&binding) {
                Ok(custody) => return Ok(StepResult::Ok(custody)),
                Err(error) => {
                    let disposition = error.disposition();
                    let failure = RunFailure::Custody {
                        reason: CustodyFailure::Rejected {
                            reason: error.to_string(),
                        },
                        receipt: None,
                        remediation: Some(Remediation::new(
                            "resolve the Decapod custody rejection before retrying",
                        )),
                    };
                    if let Some(done) = session.handle_retryable_failure(
                        WorkClass::ControlPlaneRead,
                        attempt,
                        &budget,
                        disposition,
                        error.to_string(),
                        failure,
                        ctx.poison_policy,
                    )? {
                        return Ok(StepResult::Done(Box::new(done)));
                    }
                }
            }
        }
        unreachable!("bounded retry loop always returns on max_attempts")
    }

    fn read_context_bounded(
        ctx: &EngineCtx<'_, C, P>,
        session: &mut RunSession<'_>,
        custody: &CustodyEvidence,
        cancel: &CancellationToken,
    ) -> Result<StepResult<ContextEvidence>, RunError> {
        let budget = ctx.retry_policy.budget(WorkClass::ControlPlaneRead).clone();
        let intent_id = session.snapshot.request.intent_id.clone();
        for attempt in 1..=budget.max_attempts {
            if cancel.is_cancelled() {
                return Ok(StepResult::Done(Box::new(
                    session.finish_cancelled_in_place(
                        CancellationStage::Context,
                        cancel
                            .reason()
                            .unwrap_or_else(|| "cancelled before context resolution".to_string()),
                        CancellationRaceOutcome::CancelledBeforeEffect,
                    )?,
                )));
            }
            match ctx.control_plane.resolve_context(custody, &intent_id) {
                Ok(context) if context.resolved => return Ok(StepResult::Ok(context)),
                Ok(_) => {
                    let failure = RunFailure::Context {
                        reason: "Decapod returned no resolved context evidence".to_string(),
                        remediation: Some(Remediation::new(
                            "resolve governed context through Decapod before inference",
                        )),
                    };
                    return Ok(StepResult::Done(Box::new(
                        session.finish_failure_in_place(
                            WorkClass::ControlPlaneRead,
                            ErrorDisposition::Permanent,
                            failure,
                            ctx.poison_policy,
                        )?,
                    )));
                }
                Err(error) => {
                    let disposition = error.disposition();
                    let failure = RunFailure::Context {
                        reason: error.to_string(),
                        remediation: Some(Remediation::new(
                            "resolve governed context through Decapod before inference",
                        )),
                    };
                    if let Some(done) = session.handle_retryable_failure(
                        WorkClass::ControlPlaneRead,
                        attempt,
                        &budget,
                        disposition,
                        error.to_string(),
                        failure,
                        ctx.poison_policy,
                    )? {
                        return Ok(StepResult::Done(Box::new(done)));
                    }
                }
            }
        }
        unreachable!("bounded retry loop always returns on max_attempts")
    }

    fn evaluate_interlocks_bounded(
        ctx: &EngineCtx<'_, C, P>,
        session: &mut RunSession<'_>,
        custody: &CustodyEvidence,
        context: &ContextEvidence,
        cancel: &CancellationToken,
    ) -> Result<StepResult<InterlockDecision>, RunError> {
        let budget = ctx.retry_policy.budget(WorkClass::ControlPlaneRead).clone();
        for attempt in 1..=budget.max_attempts {
            if cancel.is_cancelled() {
                return Ok(StepResult::Done(Box::new(
                    session.finish_cancelled_in_place(
                        CancellationStage::Interlocks,
                        cancel
                            .reason()
                            .unwrap_or_else(|| "cancelled before interlock evaluation".to_string()),
                        CancellationRaceOutcome::CancelledBeforeEffect,
                    )?,
                )));
            }
            match ctx.control_plane.evaluate_interlocks(custody, context) {
                Ok(decision) => return Ok(StepResult::Ok(decision)),
                Err(error) => {
                    let disposition = error.disposition();
                    let failure = RunFailure::Context {
                        reason: error.to_string(),
                        remediation: Some(Remediation::new(
                            "obtain authoritative Decapod interlock status",
                        )),
                    };
                    if let Some(done) = session.handle_retryable_failure(
                        WorkClass::ControlPlaneRead,
                        attempt,
                        &budget,
                        disposition,
                        error.to_string(),
                        failure,
                        ctx.poison_policy,
                    )? {
                        return Ok(StepResult::Done(Box::new(done)));
                    }
                }
            }
        }
        unreachable!("bounded retry loop always returns on max_attempts")
    }

    fn read_approval_bounded(
        ctx: &EngineCtx<'_, C, P>,
        session: &mut RunSession<'_>,
        custody: &CustodyEvidence,
        context: &ContextEvidence,
        cancel: &CancellationToken,
    ) -> Result<StepResult<ApprovalStatus>, RunError> {
        let budget = ctx.retry_policy.budget(WorkClass::ControlPlaneRead).clone();
        for attempt in 1..=budget.max_attempts {
            if cancel.is_cancelled() {
                return Ok(StepResult::Done(Box::new(
                    session.finish_cancelled_in_place(
                        CancellationStage::Approval,
                        cancel
                            .reason()
                            .unwrap_or_else(|| "cancelled before approval readback".to_string()),
                        CancellationRaceOutcome::CancelledBeforeEffect,
                    )?,
                )));
            }
            match ctx.control_plane.approval_status(custody, context) {
                Ok(status) => return Ok(StepResult::Ok(status)),
                Err(error) => {
                    let disposition = error.disposition();
                    let failure = RunFailure::Context {
                        reason: error.to_string(),
                        remediation: Some(Remediation::new(
                            "obtain authoritative Decapod approval status",
                        )),
                    };
                    if let Some(done) = session.handle_retryable_failure(
                        WorkClass::ControlPlaneRead,
                        attempt,
                        &budget,
                        disposition,
                        error.to_string(),
                        failure,
                        ctx.poison_policy,
                    )? {
                        return Ok(StepResult::Done(Box::new(done)));
                    }
                }
            }
        }
        unreachable!("bounded retry loop always returns on max_attempts")
    }

    fn infer_bounded(
        ctx: &EngineCtx<'_, C, P>,
        session: &mut RunSession<'_>,
        custody: &CustodyEvidence,
        context: &ContextEvidence,
        cancel: &CancellationToken,
    ) -> Result<StepResult<ProviderProposal>, RunError> {
        let budget = ctx
            .retry_policy
            .budget(WorkClass::ProviderInference)
            .clone();
        for attempt in 1..=budget.max_attempts {
            if cancel.is_cancelled() {
                return Ok(StepResult::Done(Box::new(
                    session.finish_cancelled_in_place(
                        CancellationStage::Inference,
                        cancel
                            .reason()
                            .unwrap_or_else(|| "cancelled before provider inference".to_string()),
                        CancellationRaceOutcome::CancelledBeforeEffect,
                    )?,
                )));
            }
            let inference_request = GovernedInferenceRequest {
                contract: session.snapshot.contract.clone(),
                run_id: session.snapshot.request.run_id.clone(),
                intent_id: session.snapshot.request.intent_id.clone(),
                correlation_id: session.snapshot.request.correlation_id.clone(),
                custody: custody.clone(),
                context: context.clone(),
                inquisition_capsule: session.snapshot.inquisition_capsule.clone(),
            };
            match ctx.provider.infer(inference_request) {
                Ok(proposal) => return Ok(StepResult::Ok(proposal)),
                Err(ProviderError::Cancelled { reason }) => {
                    return Ok(StepResult::Done(Box::new(
                        session.finish_cancelled_in_place(
                            CancellationStage::Inference,
                            reason,
                            CancellationRaceOutcome::CancelledBeforeEffect,
                        )?,
                    )));
                }
                Err(ProviderError::UncertainEffect { reason }) => {
                    let failure = RunFailure::UncertainEffect {
                        work_class: WorkClass::ProviderInference,
                        reason: reason.clone(),
                        reconciliation: Box::new(ReconciliationStatus::StillUncertain {
                            reason: reason.clone(),
                        }),
                        remediation: Some(Remediation::new(
                            "reconcile uncertain provider effect before retrying to avoid duplicate work",
                        )),
                    };
                    return Ok(StepResult::Done(Box::new(
                        session.finish_failure_in_place(
                            WorkClass::ProviderInference,
                            ErrorDisposition::UncertainEffect,
                            failure,
                            ctx.poison_policy,
                        )?,
                    )));
                }
                Err(error) => {
                    let disposition = error.disposition();
                    let reason_text = error.to_string();
                    let failure = RunFailure::Provider {
                        reason: error,
                        remediation: Some(Remediation::new(
                            "inspect the typed provider failure before retrying",
                        )),
                    };
                    if let Some(done) = session.handle_retryable_failure(
                        WorkClass::ProviderInference,
                        attempt,
                        &budget,
                        disposition,
                        reason_text,
                        failure,
                        ctx.poison_policy,
                    )? {
                        return Ok(StepResult::Done(Box::new(done)));
                    }
                }
            }
        }
        unreachable!("bounded retry loop always returns on max_attempts")
    }

    fn validate_bounded(
        ctx: &EngineCtx<'_, C, P>,
        session: &mut RunSession<'_>,
        custody: &CustodyEvidence,
        context: &ContextEvidence,
        proposal: &ProviderProposal,
        cancel: &CancellationToken,
    ) -> Result<StepResult<ValidationEvidence>, RunError> {
        let budget = ctx.retry_policy.budget(WorkClass::Validation).clone();
        for attempt in 1..=budget.max_attempts {
            if cancel.is_cancelled() {
                return Ok(StepResult::Done(Box::new(
                    session.finish_cancelled_in_place(
                        CancellationStage::Validation,
                        cancel
                            .reason()
                            .unwrap_or_else(|| "cancelled before validation".to_string()),
                        CancellationRaceOutcome::RacedAfterEffectCommitted,
                    )?,
                )));
            }
            match ctx.control_plane.validate(custody, context, proposal) {
                Ok(validation) => return Ok(StepResult::Ok(validation)),
                Err(error) => {
                    let disposition = error.disposition();
                    let reason_text = error.to_string();
                    let failure = if disposition == ErrorDisposition::UncertainEffect {
                        RunFailure::UncertainEffect {
                            work_class: WorkClass::Validation,
                            reason: reason_text.clone(),
                            reconciliation: Box::new(ReconciliationStatus::StillUncertain {
                                reason: reason_text.clone(),
                            }),
                            remediation: Some(Remediation::new(
                                "reconcile authoritative Decapod validation receipt before retrying",
                            )),
                        }
                    } else {
                        RunFailure::Validation {
                            reason: ValidationFailure::ControlPlane { source: error },
                            evidence: None,
                            remediation: Some(Remediation::new(
                                "obtain an authoritative Decapod validation receipt",
                            )),
                        }
                    };
                    if let Some(done) = session.handle_retryable_failure(
                        WorkClass::Validation,
                        attempt,
                        &budget,
                        disposition,
                        reason_text,
                        failure,
                        ctx.poison_policy,
                    )? {
                        return Ok(StepResult::Done(Box::new(done)));
                    }
                }
            }
        }
        unreachable!("bounded retry loop always returns on max_attempts")
    }

    fn obtain_proof_bounded(
        ctx: &EngineCtx<'_, C, P>,
        session: &mut RunSession<'_>,
        custody: &CustodyEvidence,
        validation: &ValidationEvidence,
        cancel: &CancellationToken,
    ) -> Result<StepResult<ProofEvidence>, RunError> {
        let budget = ctx.retry_policy.budget(WorkClass::Proof).clone();
        for attempt in 1..=budget.max_attempts {
            if cancel.is_cancelled() {
                return Ok(StepResult::Done(Box::new(
                    session.finish_cancelled_in_place(
                        CancellationStage::Proof,
                        cancel
                            .reason()
                            .unwrap_or_else(|| "cancelled before proof acquisition".to_string()),
                        CancellationRaceOutcome::RacedAfterEffectCommitted,
                    )?,
                )));
            }
            match ctx.control_plane.obtain_proof(custody, validation) {
                Ok(proof) => return Ok(StepResult::Ok(proof)),
                Err(error) => {
                    let disposition = error.disposition();
                    let reason_text = error.to_string();
                    let failure = if disposition == ErrorDisposition::UncertainEffect {
                        RunFailure::UncertainEffect {
                            work_class: WorkClass::Proof,
                            reason: reason_text.clone(),
                            reconciliation: Box::new(ReconciliationStatus::StillUncertain {
                                reason: reason_text.clone(),
                            }),
                            remediation: Some(Remediation::new(
                                "reconcile authoritative Decapod proof evidence before retrying",
                            )),
                        }
                    } else {
                        RunFailure::Proof {
                            reason: ProofFailure::ControlPlane { source: error },
                            evidence: None,
                            remediation: Some(Remediation::new(
                                "obtain authoritative Decapod proof evidence",
                            )),
                        }
                    };
                    if let Some(done) = session.handle_retryable_failure(
                        WorkClass::Proof,
                        attempt,
                        &budget,
                        disposition,
                        reason_text,
                        failure,
                        ctx.poison_policy,
                    )? {
                        return Ok(StepResult::Done(Box::new(done)));
                    }
                }
            }
        }
        unreachable!("bounded retry loop always returns on max_attempts")
    }

    fn verify_resume_scope(
        snapshot: &RunSnapshot,
        resume_request: &ResumeRequest,
    ) -> Result<(), RunFailure> {
        let req = &snapshot.request;
        if resume_request.expected_intent_id != req.intent_id {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::InvalidResume {
                    reason: format!(
                        "resume cannot change intent_id from `{}` to `{}`",
                        req.intent_id, resume_request.expected_intent_id
                    ),
                },
                remediation: Some(Remediation::new(
                    "preserve original intent_id on resume or start a new governed run",
                )),
            });
        }
        if resume_request.expected_correlation_id != req.correlation_id {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::InvalidResume {
                    reason: format!(
                        "resume cannot change correlation_id from `{}` to `{}`",
                        req.correlation_id, resume_request.expected_correlation_id
                    ),
                },
                remediation: Some(Remediation::new(
                    "preserve original correlation_id across resume transitions",
                )),
            });
        }
        if resume_request.expected_idempotency_key != req.idempotency_key {
            return Err(RunFailure::InvalidRequest {
                reason: InvalidRequestReason::InvalidResume {
                    reason: format!(
                        "resume cannot change idempotency_key from `{}` to `{}`",
                        req.idempotency_key, resume_request.expected_idempotency_key
                    ),
                },
                remediation: Some(Remediation::new(
                    "preserve original idempotency_key across resume transitions",
                )),
            });
        }

        let check_field = |field: CustodyField,
                           orig: Option<&str>,
                           next: Option<&str>|
         -> Result<(), RunFailure> {
            if orig != next {
                return Err(RunFailure::Custody {
                    reason: CustodyFailure::ScopeDrift {
                        field,
                        expected: orig.unwrap_or("<missing>").to_string(),
                        observed: next.unwrap_or("<missing>").to_string(),
                    },
                    receipt: snapshot.custody.as_ref().map(|c| c.receipt.clone()),
                    remediation: Some(Remediation::new(
                        "resume must preserve exact session, task, work_unit, repository, and workspace custody",
                    )),
                });
            }
            Ok(())
        };

        check_field(
            CustodyField::Session,
            req.custody.session.as_ref().map(SessionRef::as_str),
            resume_request
                .expected_custody
                .session
                .as_ref()
                .map(SessionRef::as_str),
        )?;
        check_field(
            CustodyField::Task,
            req.custody.task.as_ref().map(TaskRef::as_str),
            resume_request
                .expected_custody
                .task
                .as_ref()
                .map(TaskRef::as_str),
        )?;
        check_field(
            CustodyField::WorkUnit,
            req.custody.work_unit.as_ref().map(WorkUnitRef::as_str),
            resume_request
                .expected_custody
                .work_unit
                .as_ref()
                .map(WorkUnitRef::as_str),
        )?;
        check_field(
            CustodyField::Repository,
            req.custody.repository.as_ref().map(RepositoryRef::as_str),
            resume_request
                .expected_custody
                .repository
                .as_ref()
                .map(RepositoryRef::as_str),
        )?;
        check_field(
            CustodyField::Workspace,
            req.custody.workspace.as_ref().map(WorkspaceRef::as_str),
            resume_request
                .expected_custody
                .workspace
                .as_ref()
                .map(WorkspaceRef::as_str),
        )?;

        if let Some(expected_interlock) = &resume_request.expected_interlock_ref
            && let Some(blocked) = &snapshot.blocked
        {
            let actual_interlock = match blocked {
                BlockedReason::Interlock { reference, .. }
                | BlockedReason::ApprovalPending { reference, .. }
                | BlockedReason::ApprovalDenied { reference, .. }
                | BlockedReason::CrossRepoPrecondition { reference, .. } => reference,
            };
            if expected_interlock != actual_interlock {
                return Err(RunFailure::InvalidRequest {
                    reason: InvalidRequestReason::ApprovalMismatch {
                        reason: format!(
                            "resume interlock `{expected_interlock}` does not match blocked interlock `{actual_interlock}`"
                        ),
                    },
                    remediation: Some(Remediation::new(
                        "target the exact blocked approval interlock reference when resuming",
                    )),
                });
            }
        }

        Ok(())
    }

    fn verify_custody_evidence_matches_binding(
        binding: &CustodyBinding,
        evidence: &CustodyEvidence,
    ) -> Result<(), RunFailure> {
        let check = |field: CustodyField, expected: Option<&str>, observed: &str| {
            if expected != Some(observed) {
                return Err(RunFailure::Custody {
                    reason: CustodyFailure::ScopeDrift {
                        field,
                        expected: expected.unwrap_or("<missing>").to_string(),
                        observed: observed.to_string(),
                    },
                    receipt: Some(evidence.receipt.clone()),
                    remediation: Some(Remediation::new(
                        "Decapod custody readback drifted from bound run scope; start a new run under the new custody",
                    )),
                });
            }
            Ok(())
        };
        check(
            CustodyField::Session,
            binding.session.as_ref().map(SessionRef::as_str),
            evidence.session.as_str(),
        )?;
        check(
            CustodyField::Task,
            binding.task.as_ref().map(TaskRef::as_str),
            evidence.task.as_str(),
        )?;
        check(
            CustodyField::WorkUnit,
            binding.work_unit.as_ref().map(WorkUnitRef::as_str),
            evidence.work_unit.as_str(),
        )?;
        check(
            CustodyField::Repository,
            binding.repository.as_ref().map(RepositoryRef::as_str),
            evidence.repository.as_str(),
        )?;
        check(
            CustodyField::Workspace,
            binding.workspace.as_ref().map(WorkspaceRef::as_str),
            evidence.workspace.as_str(),
        )?;
        Ok(())
    }

    fn pending_uncertain_work_class(snapshot: &RunSnapshot) -> Option<WorkClass> {
        match &snapshot.failure {
            Some(RunFailure::UncertainEffect { work_class, .. }) => Some(*work_class),
            Some(RunFailure::Provider {
                reason: ProviderError::UncertainEffect { .. },
                ..
            }) => Some(WorkClass::ProviderInference),
            Some(RunFailure::Validation {
                reason:
                    ValidationFailure::ControlPlane {
                        source: DecapodPortError::UncertainEffect { .. },
                    },
                ..
            }) => Some(WorkClass::Validation),
            Some(RunFailure::Proof {
                reason:
                    ProofFailure::ControlPlane {
                        source: DecapodPortError::UncertainEffect { .. },
                    },
                ..
            }) => Some(WorkClass::Proof),
            _ => None,
        }
    }

    fn snapshot_with_failure(mut snapshot: RunSnapshot, failure: RunFailure) -> RunSnapshot {
        if snapshot.original_failure.is_none() {
            snapshot.original_failure = Some(failure.clone());
        }
        snapshot.failure = Some(failure);
        snapshot.state = RunState::Failed;
        snapshot
    }

    pub fn handoff(&mut self, outcome: RunOutcome) -> Result<RunOutcome, RunError> {
        let mut outcome = outcome.handoff()?;
        let snapshot = outcome.snapshot().clone();
        let event = RunEvent {
            contract: snapshot.contract.clone(),
            event_id: EventId::new(format!("{}-handoff", snapshot.request.run_id)).map_err(
                |_| RunError::IllegalTransition {
                    from: RunState::HandedOff,
                    to: RunState::HandedOff,
                },
            )?,
            run_id: snapshot.request.run_id.clone(),
            correlation_id: snapshot.request.correlation_id.clone(),
            sequence: snapshot.event_count + 1,
            occurred_at: Utc::now(),
            source: self.source.clone(),
            kind: EventKind::state("handed_off"),
            state: Some(RunState::HandedOff),
            custody: snapshot.custody.as_ref().map(EventCustody::from),
            advisory_ref: snapshot
                .advisory
                .as_ref()
                .and_then(|evidence| evidence.reference.clone()),
            approval_ref: snapshot.blocked.as_ref().map(|reason| match reason {
                BlockedReason::Interlock { reference, .. }
                | BlockedReason::ApprovalPending { reference, .. }
                | BlockedReason::ApprovalDenied { reference, .. }
                | BlockedReason::CrossRepoPrecondition { reference, .. } => reference.clone(),
            }),
            approval_evidence_ref: snapshot
                .approval
                .as_ref()
                .map(|evidence| evidence.reference.clone()),
            validation_ref: snapshot.validation.as_ref().map(|e| e.reference.clone()),
            proof_ref: snapshot.proof.as_ref().map(|e| e.reference.clone()),
            failure: snapshot.failure.as_ref().map(RunFailure::code),
            payload: serde_json::Value::Null,
        };
        self.event_sink.publish(event)?;
        if let RunOutcome::HandedOff { snapshot, .. } = &mut outcome {
            snapshot.event_count += 1;
        }
        Ok(outcome)
    }

    fn failed_without_started_run(
        &mut self,
        request: RunRequest,
        failure: RunFailure,
    ) -> Result<RunOutcome, RunError> {
        let snapshot = RunSnapshot {
            contract: request.contract.clone(),
            request,
            state: RunState::Failed,
            custody: None,
            context: None,
            advisory: None,
            approval: None,
            validation: None,
            proof: None,
            blocked: None,
            original_failure: Some(failure.clone()),
            failure_history: vec![FailureRecord {
                work_class: WorkClass::ControlPlaneRead,
                attempt: 1,
                disposition: failure.disposition(),
                failure: failure.clone(),
                occurred_at: Utc::now(),
            }],
            failure: Some(failure),
            transitions: vec![StateTransition {
                from: RunState::Prepared,
                to: RunState::Failed,
            }],
            event_count: 0,
            proposal: None,
            retry_history: Vec::new(),
            cancellation: None,
            poison: None,
            attempt_count: 1,
            inquisition_capsule: None,
            cross_repo_preconditions: None,
            handoff_envelope: None,
            handoff_emission_receipt: None,
            rejected_hypotheses: Vec::new(),
            resource_meter: None,
        };
        Ok(RunOutcome::Failed(snapshot))
    }
}

struct EngineCtx<'a, C, P> {
    control_plane: &'a C,
    provider: &'a P,
    retry_policy: &'a RetryPolicy,
    poison_policy: &'a PoisonPolicy,
}

enum StepResult<T> {
    Ok(T),
    Done(Box<RunOutcome>),
}

struct RunSession<'a> {
    snapshot: RunSnapshot,
    sequence: u64,
    source: &'a str,
    sink: &'a mut dyn EventSink,
}

impl<'a> RunSession<'a> {
    fn new(request: RunRequest, source: &'a str, sink: &'a mut dyn EventSink) -> Self {
        Self {
            snapshot: RunSnapshot {
                contract: request.contract.clone(),
                request,
                state: RunState::Prepared,
                custody: None,
                context: None,
                advisory: None,
                approval: None,
                validation: None,
                proof: None,
                blocked: None,
                failure: None,
                transitions: Vec::new(),
                event_count: 0,
                proposal: None,
                original_failure: None,
                failure_history: Vec::new(),
                retry_history: Vec::new(),
                cancellation: None,
                poison: None,
                attempt_count: 0,
                inquisition_capsule: None,
                cross_repo_preconditions: None,
                handoff_envelope: None,
                handoff_emission_receipt: None,
                rejected_hypotheses: Vec::new(),
                resource_meter: None,
            },
            sequence: 0,
            source,
            sink,
        }
    }

    fn from_existing(snapshot: RunSnapshot, source: &'a str, sink: &'a mut dyn EventSink) -> Self {
        let sequence = snapshot.event_count;
        Self {
            snapshot,
            sequence,
            source,
            sink,
        }
    }

    fn transition(&mut self, next: RunState) -> Result<(), RunError> {
        if !self.snapshot.state.can_transition_to(next) {
            return Err(RunError::IllegalTransition {
                from: self.snapshot.state,
                to: next,
            });
        }
        self.snapshot.transitions.push(StateTransition {
            from: self.snapshot.state,
            to: next,
        });
        self.snapshot.state = next;
        Ok(())
    }

    fn emit_state(&mut self, state: RunState) -> Result<(), RunError> {
        self.emit(
            EventKind::state(&format!("{state:?}").to_lowercase()),
            Some(state),
            serde_json::Value::Null,
            None,
        )
    }

    fn emit_activity(
        &mut self,
        kind: EventKind,
        payload: serde_json::Value,
    ) -> Result<(), RunError> {
        self.emit(kind, Some(self.snapshot.state), payload, None)
    }

    fn emit(
        &mut self,
        kind: EventKind,
        state: Option<RunState>,
        payload: serde_json::Value,
        failure: Option<FailureCode>,
    ) -> Result<(), RunError> {
        self.sequence += 1;
        self.snapshot.event_count = self.sequence;
        self.sink.publish(RunEvent {
            contract: self.snapshot.contract.clone(),
            event_id: EventId::new(format!(
                "{}-{}",
                self.snapshot.request.run_id, self.sequence
            ))
            .map_err(|_| RunError::IllegalTransition {
                from: self.snapshot.state,
                to: self.snapshot.state,
            })?,
            run_id: self.snapshot.request.run_id.clone(),
            correlation_id: self.snapshot.request.correlation_id.clone(),
            sequence: self.sequence,
            occurred_at: Utc::now(),
            source: self.source.to_string(),
            kind,
            state,
            custody: self.snapshot.custody.as_ref().map(EventCustody::from),
            advisory_ref: self
                .snapshot
                .advisory
                .as_ref()
                .and_then(|evidence| evidence.reference.clone()),
            approval_ref: self.snapshot.blocked.as_ref().map(|reason| match reason {
                BlockedReason::Interlock { reference, .. }
                | BlockedReason::ApprovalPending { reference, .. }
                | BlockedReason::ApprovalDenied { reference, .. }
                | BlockedReason::CrossRepoPrecondition { reference, .. } => reference.clone(),
            }),
            approval_evidence_ref: self
                .snapshot
                .approval
                .as_ref()
                .map(|evidence| evidence.reference.clone()),
            validation_ref: self
                .snapshot
                .validation
                .as_ref()
                .map(|e| e.reference.clone()),
            proof_ref: self.snapshot.proof.as_ref().map(|e| e.reference.clone()),
            failure,
            payload,
        })?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_retryable_failure(
        &mut self,
        work_class: WorkClass,
        attempt: u32,
        budget: &WorkClassRetryBudget,
        disposition: ErrorDisposition,
        reason: String,
        failure: RunFailure,
        poison_policy: &PoisonPolicy,
    ) -> Result<Option<RunOutcome>, RunError> {
        if disposition == ErrorDisposition::Transient && attempt < budget.max_attempts {
            let backoff_ms = budget.backoff_ms_for_retry(attempt - 1);
            let record = RetryAttemptRecord {
                work_class,
                attempt,
                max_attempts: budget.max_attempts,
                disposition,
                reason: reason.clone(),
                backoff_ms,
                occurred_at: Utc::now(),
            };
            self.snapshot.retry_history.push(record.clone());
            self.record_failure(work_class, attempt, disposition, &failure);
            self.emit_activity(
                EventKind::activity("retry_scheduled"),
                serde_json::json!({
                    "work_class": work_class,
                    "attempt": attempt,
                    "max_attempts": budget.max_attempts,
                    "backoff_ms": backoff_ms,
                    "disposition": disposition,
                    "reason": reason,
                }),
            )?;
            return Ok(None);
        }

        if disposition == ErrorDisposition::Transient {
            let record = RetryAttemptRecord {
                work_class,
                attempt,
                max_attempts: budget.max_attempts,
                disposition,
                reason: reason.clone(),
                backoff_ms: 0,
                occurred_at: Utc::now(),
            };
            self.snapshot.retry_history.push(record);
            self.emit_activity(
                EventKind::activity("retry_exhausted"),
                serde_json::json!({
                    "work_class": work_class,
                    "attempts": attempt,
                    "max_attempts": budget.max_attempts,
                    "reason": reason,
                }),
            )?;
        }

        let outcome =
            self.finish_failure_in_place(work_class, disposition, failure, poison_policy)?;
        Ok(Some(outcome))
    }

    fn record_failure(
        &mut self,
        work_class: WorkClass,
        attempt: u32,
        disposition: ErrorDisposition,
        failure: &RunFailure,
    ) {
        if self.snapshot.original_failure.is_none() {
            self.snapshot.original_failure = Some(failure.clone());
        }
        self.snapshot.failure_history.push(FailureRecord {
            work_class,
            attempt,
            disposition,
            failure: failure.clone(),
            occurred_at: Utc::now(),
        });
    }

    fn maybe_quarantine_poison(
        &mut self,
        work_class: WorkClass,
        disposition: ErrorDisposition,
        failure: &RunFailure,
        poison_policy: &PoisonPolicy,
    ) -> Result<(), RunError> {
        if self.snapshot.poison.is_some() {
            return Ok(());
        }
        let total_failures = self.snapshot.failure_history.len() as u32;
        let consecutive_same_class = self
            .snapshot
            .failure_history
            .iter()
            .rev()
            .take_while(|rec| rec.work_class == work_class && rec.failure.code() == failure.code())
            .count() as u32;

        let should_quarantine = (disposition == ErrorDisposition::UncertainEffect
            && poison_policy.quarantine_on_uncertain_effect)
            || consecutive_same_class >= poison_policy.max_consecutive_failures
            || total_failures >= poison_policy.max_total_failures;

        if should_quarantine {
            let original = self
                .snapshot
                .original_failure
                .clone()
                .unwrap_or_else(|| failure.clone());
            let poison = PoisonRecord {
                reason: format!(
                    "quarantined after {consecutive_same_class} consecutive / {total_failures} total failures in {work_class:?}"
                ),
                failure_count: total_failures,
                work_class,
                last_failure_code: failure.code(),
                original_failure: Box::new(original),
                quarantined_at: Utc::now(),
                remediation: Remediation::new(
                    "inspect preserved original_failure and failure_history, fix root cause, and submit a fresh work unit",
                ),
            };
            self.snapshot.poison = Some(poison.clone());
            self.emit_activity(
                EventKind::activity("poisoned"),
                serde_json::json!({
                    "work_class": work_class,
                    "failure_count": total_failures,
                    "last_failure_code": failure.code(),
                    "reason": poison.reason,
                }),
            )?;
        }
        Ok(())
    }

    fn finish_failure(
        mut self,
        work_class: WorkClass,
        disposition: ErrorDisposition,
        failure: RunFailure,
        poison_policy: &PoisonPolicy,
    ) -> Result<RunOutcome, RunError> {
        self.finish_failure_in_place(work_class, disposition, failure, poison_policy)
    }

    fn finish_failure_in_place(
        &mut self,
        work_class: WorkClass,
        disposition: ErrorDisposition,
        failure: RunFailure,
        poison_policy: &PoisonPolicy,
    ) -> Result<RunOutcome, RunError> {
        let attempt = self.snapshot.attempt_count.max(1);
        self.record_failure(work_class, attempt, disposition, &failure);
        self.maybe_quarantine_poison(work_class, disposition, &failure, poison_policy)?;
        self.snapshot.failure = Some(failure.clone());
        self.transition(RunState::Failed)?;
        self.emit(
            EventKind::state("failed"),
            Some(RunState::Failed),
            serde_json::json!({
                "disposition": disposition,
                "work_class": work_class,
                "poisoned": self.snapshot.poison.is_some(),
                "remediation": failure.remediation(),
            }),
            Some(failure.code()),
        )?;
        Ok(RunOutcome::Failed(self.snapshot.clone()))
    }

    fn finish_cancelled(
        mut self,
        stage: CancellationStage,
        reason: String,
        race_outcome: CancellationRaceOutcome,
    ) -> Result<RunOutcome, RunError> {
        self.finish_cancelled_in_place(stage, reason, race_outcome)
    }

    fn finish_cancelled_in_place(
        &mut self,
        stage: CancellationStage,
        reason: String,
        race_outcome: CancellationRaceOutcome,
    ) -> Result<RunOutcome, RunError> {
        let record = CancellationRecord {
            stage,
            reason: reason.clone(),
            race_outcome,
            preserved_proposal: self.snapshot.proposal.as_ref().map(|p| p.reference.clone()),
            preserved_validation: self
                .snapshot
                .validation
                .as_ref()
                .map(|v| v.reference.clone()),
            preserved_proof: self.snapshot.proof.as_ref().map(|p| p.reference.clone()),
            observed_at: Utc::now(),
        };
        self.snapshot.cancellation = Some(record.clone());
        self.transition(RunState::Cancelled)?;
        self.emit(
            EventKind::state("cancelled"),
            Some(RunState::Cancelled),
            serde_json::json!({
                "stage": stage,
                "reason": reason,
                "race_outcome": race_outcome,
                "preserved_proposal": record.preserved_proposal,
                "preserved_validation": record.preserved_validation,
                "preserved_proof": record.preserved_proof,
            }),
            Some(FailureCode::Cancelled),
        )?;
        Ok(RunOutcome::Cancelled(self.snapshot.clone()))
    }

    fn finish_blocked(mut self, reason: BlockedReason) -> Result<RunOutcome, RunError> {
        self.snapshot.blocked = Some(reason.clone());
        self.transition(RunState::AwaitingApproval)?;
        self.emit_state(RunState::AwaitingApproval)?;
        self.transition(RunState::Blocked)?;
        self.emit_state(RunState::Blocked)?;
        Ok(RunOutcome::Blocked(self.snapshot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn reference<T: FromRef>(value: &str) -> T {
        T::from_ref(value)
    }

    trait FromRef: Sized {
        fn from_ref(value: &str) -> Self;
    }

    macro_rules! impl_from_ref {
        ($($type:ty),+ $(,)?) => {
            $(impl FromRef for $type {
                fn from_ref(value: &str) -> Self {
                    <$type>::new(value).expect("test reference")
                }
            })+
        };
    }

    impl_from_ref!(
        RunId,
        IntentId,
        SessionRef,
        TaskRef,
        WorkUnitRef,
        RepositoryRef,
        WorkspaceRef,
        CustodyReceiptRef,
        ContextEvidenceRef,
        ValidationEvidenceRef,
        ProofEvidenceRef,
        ProviderProposalRef,
        CorrelationId,
        IdempotencyKey,
    );

    fn request(custody: CustodyBinding) -> RunRequest {
        RunRequest::v1(
            reference("run-1"),
            reference("intent-1"),
            reference("corr-1"),
            reference("idem-1"),
            custody,
        )
    }

    fn complete_custody() -> CustodyBinding {
        CustodyBinding::complete(
            reference("session-1"),
            reference("task-1"),
            reference("work-unit-1"),
            reference("repo-1"),
            reference("workspace-1"),
        )
    }

    #[derive(Default)]
    struct FakeControlPlane {
        calls: RefCell<Vec<&'static str>>,
        interlocks: InterlockDecision,
        approval: ApprovalStatus,
        validation: ValidationEvidence,
        proof: ProofEvidence,
    }

    impl Default for InterlockDecision {
        fn default() -> Self {
            Self::Allow { advisory: None }
        }
    }

    impl Default for ValidationEvidence {
        fn default() -> Self {
            Self {
                reference: reference("validation-1"),
                passed: true,
            }
        }
    }

    impl Default for ProofEvidence {
        fn default() -> Self {
            Self {
                reference: reference("proof-1"),
                backed: true,
            }
        }
    }

    impl DecapodControlPlane for FakeControlPlane {
        fn validate_custody(
            &self,
            binding: &CustodyBinding,
        ) -> Result<CustodyEvidence, DecapodPortError> {
            self.calls.borrow_mut().push("custody");
            Ok(CustodyEvidence {
                session: binding.session.clone().unwrap(),
                task: binding.task.clone().unwrap(),
                work_unit: binding.work_unit.clone().unwrap(),
                repository: binding.repository.clone().unwrap(),
                workspace: binding.workspace.clone().unwrap(),
                receipt: reference("custody-1"),
                workspace_allowed: true,
            })
        }

        fn resolve_context(
            &self,
            _custody: &CustodyEvidence,
            _intent: &IntentId,
        ) -> Result<ContextEvidence, DecapodPortError> {
            self.calls.borrow_mut().push("context");
            Ok(ContextEvidence {
                reference: reference("context-1"),
                resolved: true,
            })
        }

        fn evaluate_interlocks(
            &self,
            _custody: &CustodyEvidence,
            _context: &ContextEvidence,
        ) -> Result<InterlockDecision, DecapodPortError> {
            self.calls.borrow_mut().push("interlocks");
            Ok(self.interlocks.clone())
        }

        fn approval_status(
            &self,
            _custody: &CustodyEvidence,
            _context: &ContextEvidence,
        ) -> Result<ApprovalStatus, DecapodPortError> {
            self.calls.borrow_mut().push("approval");
            Ok(self.approval.clone())
        }

        fn validate(
            &self,
            _custody: &CustodyEvidence,
            _context: &ContextEvidence,
            _proposal: &ProviderProposal,
        ) -> Result<ValidationEvidence, DecapodPortError> {
            self.calls.borrow_mut().push("validation");
            Ok(self.validation.clone())
        }

        fn obtain_proof(
            &self,
            _custody: &CustodyEvidence,
            _validation: &ValidationEvidence,
        ) -> Result<ProofEvidence, DecapodPortError> {
            self.calls.borrow_mut().push("proof");
            Ok(self.proof.clone())
        }
    }

    struct FakeProvider {
        calls: RefCell<Vec<&'static str>>,
    }

    impl ProviderTurn for FakeProvider {
        fn infer(
            &self,
            _request: GovernedInferenceRequest,
        ) -> Result<ProviderProposal, ProviderError> {
            self.calls.borrow_mut().push("provider");
            Ok(ProviderProposal {
                reference: reference("proposal-1"),
                output_digest: "digest".to_string(),
            })
        }
    }

    #[test]
    fn governed_happy_path_orders_custody_context_provider_validation_and_proof() {
        let control = FakeControlPlane::default();
        let provider = FakeProvider {
            calls: RefCell::new(Vec::new()),
        };
        let mut engine = GovernedRunEngine::new(control, provider, InMemoryEventSink::default());
        let outcome = engine.run(request(complete_custody())).unwrap();
        assert!(matches!(outcome, RunOutcome::Ready(_)));
        assert_eq!(outcome.snapshot().state, RunState::Ready);
        assert!(outcome.snapshot().validation.as_ref().unwrap().passed);
        assert!(outcome.snapshot().proof.as_ref().unwrap().backed);
    }
}
