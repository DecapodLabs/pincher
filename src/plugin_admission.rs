//! Shared Decapod Marketplace admission verification and authorized plugin store
//! for the Pincher plugin host (`DecapodLabs/pincher#75`).
//!
//! Consumes the public contracts from `DecapodLabs/decapod#2764` and
//! `DecapodLabs/decapod#2768`:
//! - Domain-separated dual-Ed25519 Marketplace verification:
//!   - `decapod.marketplace.listed-release.v1` (platform release signing key)
//!   - `decapod.marketplace.account-grant.v1` (platform account grant signing key)
//! - Fail-closed unprovisioned production roots (`PRODUCTION_PLATFORM_PINS = None`):
//!   neither an unsigned manifest nor a valid publisher signature alone confers
//!   marketplace admission authority, and keys are never accepted from untrusted
//!   deserialized payloads.
//! - `AuthorizedPluginStore` resolves installed artifacts strictly from Decapod's
//!   authorized plugin manager directory (outside the project repository and
//!   project `.decapod/` sidecar): no `PATH` command-name lookup, no arbitrary
//!   project-supplied executable paths, no script fallback, and no local source
//!   builds.
//! - Typed machine-readable restore, target-compatibility, carrier-support,
//!   denial, and unavailability outcomes preserve unrelated local work and carry
//!   safe recovery guidance without credential forwarding or privilege escalation.

use crate::host_contract::{deserialize_non_readiness_flag, redact_secrets};
use crate::tools::{
    DataGovernancePolicy, ExtensionCapability, ExtensionCarrier, ExtensionExecutionReceipt,
    ExtensionManifest,
};
use chrono::{DateTime, Utc};
use decapod_kernel::core::extension_sdk as decapod_ext_sdk;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Domain separator for the Decapod Marketplace listed-release signature payload (`#2764`).
pub const MARKETPLACE_LISTED_RELEASE_DOMAIN: &str = "decapod.marketplace.listed-release.v1";

/// Domain separator for the Decapod Marketplace account-grant signature payload (`#2764`).
pub const MARKETPLACE_ACCOUNT_GRANT_DOMAIN: &str = "decapod.marketplace.account-grant.v1";

/// Canonical schema version for authorized plugin manager installation records (`#2768`).
pub const AUTHORIZED_PLUGIN_INSTALL_SCHEMA_VERSION: &str = "decapod.authorized-plugin-install.v1";

/// Canonical schema version for machine-readable plugin admission outcomes (`#75`).
pub const PLUGIN_ADMISSION_DECISION_SCHEMA_VERSION: &str = "decapod.plugin-admission-decision.v1";

/// Canonical schema version for cryptographic plugin admission provenance attached to
/// execution receipts (`#75`).
pub const PLUGIN_ADMISSION_PROVENANCE_SCHEMA_VERSION: &str =
    "decapod.plugin-admission-provenance.v1";

/// Canonical target triple for bounded WASM Component (`wasm32-wasip2`) plugins.
pub const WASM_COMPONENT_TARGET_TRIPLE: &str = "wasm32-wasip2";

/// Default plugin host API version supported by Pincher.
pub const DEFAULT_PLUGIN_HOST_API: &str = "v1";

/// Hard upper bound on a single authorized plugin binary artifact read into memory (64 MiB).
pub const MAX_AUTHORIZED_PLUGIN_ARTIFACT_BYTES: usize = 64 * 1024 * 1024;

/// Execution origin marker attached to ordinary project commands so they can never
/// impersonate a verified Decapod Marketplace plugin identity.
pub const ORDINARY_COMMAND_EXECUTION_ORIGIN: &str = "ordinary_project_command";

/// Production platform trust roots are deliberately unprovisioned by default.
/// Never accept trust roots from untrusted manifests, configs, or RPC requests.
static PRODUCTION_PLATFORM_PINS: Option<MarketplacePlatformPins> = None;

/// Returns the canonical native host target triple for compiled `StdioJsonRpc` binaries.
pub const fn current_native_target_triple() -> &'static str {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "aarch64-apple-darwin"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "x86_64-apple-darwin"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "x86_64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-unknown-linux-gnu"
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "x86_64-pc-windows-msvc"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "aarch64-pc-windows-msvc"
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
    )))]
    {
        "unknown-unsupported-target"
    }
}

/// Encode bytes as lowercase hexadecimal.
pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode a strict even-length hexadecimal string.
pub fn decode_hex(raw: &str) -> Result<Vec<u8>, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.len().is_multiple_of(2) {
        return Err("HEX_INVALID_LENGTH");
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(chunk[0]).ok_or("HEX_INVALID_CHAR")?;
        let lo = hex_nibble(chunk[1]).ok_or("HEX_INVALID_CHAR")?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Compute lowercase 64-character hex SHA-256 of arbitrary bytes.
pub fn sha256_hex_lower(bytes: &[u8]) -> String {
    encode_hex_lower(&Sha256::digest(bytes))
}

/// Returns `true` iff `s` is a canonical 64-character lowercase hexadecimal SHA-256 digest.
pub fn is_valid_sha256_hex_lower(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Marketplace operation bound into the account-grant signature (`#2764`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketplaceOperation {
    Install,
    Run,
}

/// Host-provisioned dual Ed25519 platform trust roots.
///
/// Deliberately does NOT implement `Deserialize` so untrusted manifests,
/// project files, or RPC requests can never inject signing keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketplacePlatformPins {
    pub release_public_key: [u8; 32],
    pub grant_public_key: [u8; 32],
}

/// Host-owned admission request inputs (`DecapodLabs/decapod#2764`).
///
/// Deliberately does NOT implement `Deserialize`: the active catalog listing,
/// GitHub account session, device key digest, policy epoch, clock, and fresh
/// single-use challenge must come from the host, never from the plugin package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceAdmissionRequest {
    pub listing_revision: u64,
    pub publisher_id: String,
    pub host_api: String,
    pub dependencies_sha256: [u8; 32],
    pub active_listing: Option<String>,
    pub selected_manifest_sha256: String,
    pub target: String,
    pub policy_epoch: u64,
    pub policy_expires_at: u64,
    pub now: u64,
    pub github_user_id: u64,
    pub device_key_sha256: [u8; 32],
    pub challenge: [u8; 32],
    pub operation: MarketplaceOperation,
}

/// Dual platform Ed25519 signatures required for every admitted plugin release
/// (including free releases). Deliberately does NOT implement `Deserialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketplaceAdmissionProof {
    pub release_signature: [u8; 64],
    pub grant_signature: [u8; 64],
    pub issued_at: u64,
    pub expires_at: u64,
}

impl MarketplaceAdmissionRequest {
    /// Canonical domain-separated compact JSON tuple signed by the platform
    /// release key (`decapod.marketplace.listed-release.v1`).
    pub fn release_payload(&self, artifact_len: usize) -> Result<Vec<u8>, &'static str> {
        serde_json::to_vec(&(
            MARKETPLACE_LISTED_RELEASE_DOMAIN,
            self.active_listing.as_deref(),
            self.listing_revision,
            self.publisher_id.as_str(),
            self.selected_manifest_sha256.as_str(),
            artifact_len,
            self.target.as_str(),
            self.host_api.as_str(),
            self.dependencies_sha256,
        ))
        .map_err(|_| "MARKET_RELEASE_ENCODING")
    }

    /// Canonical domain-separated compact JSON tuple signed by the platform
    /// account-grant key (`decapod.marketplace.account-grant.v1`).
    pub fn grant_payload(
        &self,
        release_payload: &[u8],
        proof: &MarketplaceAdmissionProof,
    ) -> Result<Vec<u8>, &'static str> {
        serde_json::to_vec(&(
            MARKETPLACE_ACCOUNT_GRANT_DOMAIN,
            "decapod",
            <[u8; 32]>::from(Sha256::digest(release_payload)),
            self.github_user_id.to_string(),
            self.device_key_sha256,
            self.operation,
            self.challenge,
            self.policy_epoch,
            proof.issued_at,
            proof.expires_at,
        ))
        .map_err(|_| "MARKET_GRANT_ENCODING")
    }
}

/// Wire-compatible detached marketplace verifier over Decapod's own
/// `decapod_kernel::core::extension_sdk::ExtensionManifest` (`#2764`).
///
/// Fails closed with `MARKET_ROOTS_UNPROVISIONED` when production trust roots
/// are unprovisioned.
pub fn verify_decapod_sdk_manifest_admission(
    request: &MarketplaceAdmissionRequest,
    manifest: &decapod_ext_sdk::ExtensionManifest,
    artifact: &[u8],
    proof: &MarketplaceAdmissionProof,
) -> Result<(), &'static str> {
    let pins = PRODUCTION_PLATFORM_PINS
        .as_ref()
        .ok_or("MARKET_ROOTS_UNPROVISIONED")?;
    verify_decapod_sdk_manifest_admission_pinned(pins, request, manifest, artifact, proof)
}

/// Host-pinned variant of [`verify_decapod_sdk_manifest_admission`] matching
/// `DecapodLabs/decapod#2764` `extension_sdk::marketplace::verify_pinned`.
pub fn verify_decapod_sdk_manifest_admission_pinned(
    pins: &MarketplacePlatformPins,
    request: &MarketplaceAdmissionRequest,
    manifest: &decapod_ext_sdk::ExtensionManifest,
    artifact: &[u8],
    proof: &MarketplaceAdmissionProof,
) -> Result<(), &'static str> {
    if request
        .active_listing
        .as_deref()
        .is_none_or(|id| id.trim().is_empty())
        || request.listing_revision == 0
        || request.publisher_id.trim().is_empty()
        || request.host_api.trim().is_empty()
        || request.dependencies_sha256 == [0; 32]
        || request.target.trim().is_empty()
        || request.policy_epoch == 0
        || request.now >= request.policy_expires_at
    {
        return Err("MARKET_LISTING_UNAVAILABLE");
    }
    if request.github_user_id == 0
        || request.device_key_sha256 == [0; 32]
        || request.challenge == [0; 32]
        || proof.issued_at > request.now
        || request.now >= proof.expires_at
    {
        return Err("MARKET_GRANT_UNAVAILABLE");
    }
    if pins.release_public_key == pins.grant_public_key
        || pins.release_public_key == [0; 32]
        || pins.grant_public_key == [0; 32]
    {
        return Err("MARKET_INVALID_PINS");
    }
    let release = request.release_payload(artifact.len())?;
    UnparsedPublicKey::new(&ED25519, pins.release_public_key)
        .verify(&release, &proof.release_signature)
        .map_err(|_| "MARKET_RELEASE_SIGNATURE")?;
    let grant = request.grant_payload(&release, proof)?;
    UnparsedPublicKey::new(&ED25519, pins.grant_public_key)
        .verify(&grant, &proof.grant_signature)
        .map_err(|_| "MARKET_GRANT_SIGNATURE")?;

    if artifact.is_empty() {
        return Err("MARKET_EMPTY_ARTIFACT");
    }
    if manifest.grants_readiness {
        return Err("READINESS_ESCALATION_DENIED");
    }
    let report = decapod_ext_sdk::verify_extension_manifest(manifest, Some(artifact));
    if !report.passed
        || report.grants_readiness
        || report.manifest_digest_sha256 != request.selected_manifest_sha256
    {
        return Err("MARKET_PACKAGE_MISMATCH");
    }
    Ok(())
}

fn default_provenance_schema_version() -> String {
    PLUGIN_ADMISSION_PROVENANCE_SCHEMA_VERSION.to_string()
}

/// Cryptographic admission provenance attached to every admitted
/// [`ExtensionExecutionReceipt`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginAdmissionProvenance {
    #[serde(default = "default_provenance_schema_version")]
    pub schema_version: String,
    pub admitted_release_id: String,
    pub active_listing: String,
    pub listing_revision: u64,
    pub publisher_id: String,
    pub plugin_id: String,
    pub version: String,
    pub target: String,
    pub host_api: String,
    pub carrier: ExtensionCarrier,
    pub manifest_digest_sha256: String,
    pub artifact_sha256: String,
    pub artifact_len: usize,
    #[serde(default)]
    pub permitted_scopes: Vec<ExtensionCapability>,
    pub policy_epoch: u64,
    pub github_user_id: u64,
    pub grant_issued_at: u64,
    pub grant_expires_at: u64,
    /// Unconditional invariant: admitted plugins NEVER grant Decapod readiness.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
    pub admission_receipt_digest: String,
}

impl PluginAdmissionProvenance {
    pub fn compute_digest(&self) -> String {
        let mut scopes = self.permitted_scopes.clone();
        scopes.sort();
        scopes.dedup();
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "admitted_release_id": &self.admitted_release_id,
            "active_listing": &self.active_listing,
            "listing_revision": self.listing_revision,
            "publisher_id": &self.publisher_id,
            "plugin_id": &self.plugin_id,
            "version": &self.version,
            "target": &self.target,
            "host_api": &self.host_api,
            "carrier": self.carrier,
            "manifest_digest_sha256": &self.manifest_digest_sha256,
            "artifact_sha256": &self.artifact_sha256,
            "artifact_len": self.artifact_len,
            "permitted_scopes": scopes,
            "policy_epoch": self.policy_epoch,
            "github_user_id": self.github_user_id,
            "grant_issued_at": self.grant_issued_at,
            "grant_expires_at": self.grant_expires_at,
            "grants_readiness": false,
        });
        format!(
            "sha256:{}",
            sha256_hex_lower(canonical.to_string().as_bytes())
        )
    }

    pub fn verify_integrity(&self) -> Result<(), Box<PluginAdmissionOutcome>> {
        if self.schema_version != PLUGIN_ADMISSION_PROVENANCE_SCHEMA_VERSION
            || self.admitted_release_id.trim().is_empty()
            || self.listing_revision == 0
            || self.grants_readiness
            || !is_valid_sha256_hex_lower(&self.manifest_digest_sha256)
            || !is_valid_sha256_hex_lower(&self.artifact_sha256)
            || self.artifact_len == 0
            || self.admission_receipt_digest != self.compute_digest()
        {
            return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                "PLUGIN_PROVENANCE_INVALID",
                "plugin admission provenance failed integrity verification",
                "Re-verify the installed plugin through Decapod Marketplace admission before execution.",
            )));
        }
        Ok(())
    }
}

/// Typed machine-readable outcome for plugin resolution and Marketplace admission (`#75`).
///
/// Every non-admitted outcome explicitly preserves unrelated local work
/// (`preserves_unrelated_local_work == true`) and provides safe, actionable
/// recovery guidance without suggesting script fallback, local source builds,
/// credential forwarding, or privilege escalation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PluginAdmissionOutcome {
    Admitted {
        provenance: PluginAdmissionProvenance,
    },
    RestoreRequired {
        plugin_id: String,
        version: String,
        expected_target: String,
        carrier: ExtensionCarrier,
        code: String,
        reason: String,
        recovery_guidance: String,
        preserves_unrelated_local_work: bool,
    },
    IncompatibleTarget {
        plugin_id: String,
        version: String,
        host_target: String,
        artifact_target: String,
        host_api: String,
        code: String,
        reason: String,
        recovery_guidance: String,
        preserves_unrelated_local_work: bool,
    },
    UnsupportedCarrier {
        plugin_id: String,
        carrier: ExtensionCarrier,
        supported_carriers: Vec<ExtensionCarrier>,
        code: String,
        reason: String,
        recovery_guidance: String,
        preserves_unrelated_local_work: bool,
    },
    AdmissionDenied {
        code: String,
        reason: String,
        recovery_guidance: String,
        preserves_unrelated_local_work: bool,
    },
    AdmissionUnavailable {
        code: String,
        reason: String,
        recovery_guidance: String,
        preserves_unrelated_local_work: bool,
    },
}

impl PluginAdmissionOutcome {
    pub fn admission_denied(
        code: impl Into<String>,
        reason: impl Into<String>,
        recovery_guidance: impl Into<String>,
    ) -> Self {
        Self::AdmissionDenied {
            code: code.into(),
            reason: redact_secrets(&reason.into()),
            recovery_guidance: recovery_guidance.into(),
            preserves_unrelated_local_work: true,
        }
    }

    pub fn admission_unavailable(
        code: impl Into<String>,
        reason: impl Into<String>,
        recovery_guidance: impl Into<String>,
    ) -> Self {
        Self::AdmissionUnavailable {
            code: code.into(),
            reason: redact_secrets(&reason.into()),
            recovery_guidance: recovery_guidance.into(),
            preserves_unrelated_local_work: true,
        }
    }

    pub fn is_admitted(&self) -> bool {
        matches!(self, Self::Admitted { .. })
    }

    pub fn provenance(&self) -> Option<&PluginAdmissionProvenance> {
        match self {
            Self::Admitted { provenance } => Some(provenance),
            _ => None,
        }
    }

    pub fn code(&self) -> &str {
        match self {
            Self::Admitted { .. } => "PLUGIN_ADMITTED",
            Self::RestoreRequired { code, .. }
            | Self::IncompatibleTarget { code, .. }
            | Self::UnsupportedCarrier { code, .. }
            | Self::AdmissionDenied { code, .. }
            | Self::AdmissionUnavailable { code, .. } => code.as_str(),
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Self::Admitted { .. } => "plugin admitted by Decapod Marketplace verifier",
            Self::RestoreRequired { reason, .. }
            | Self::IncompatibleTarget { reason, .. }
            | Self::UnsupportedCarrier { reason, .. }
            | Self::AdmissionDenied { reason, .. }
            | Self::AdmissionUnavailable { reason, .. } => reason.as_str(),
        }
    }

    pub fn recovery_guidance(&self) -> &str {
        match self {
            Self::Admitted { .. } => "none",
            Self::RestoreRequired {
                recovery_guidance, ..
            }
            | Self::IncompatibleTarget {
                recovery_guidance, ..
            }
            | Self::UnsupportedCarrier {
                recovery_guidance, ..
            }
            | Self::AdmissionDenied {
                recovery_guidance, ..
            }
            | Self::AdmissionUnavailable {
                recovery_guidance, ..
            } => recovery_guidance.as_str(),
        }
    }

    pub fn preserves_unrelated_local_work(&self) -> bool {
        match self {
            Self::Admitted { .. } => true,
            Self::RestoreRequired {
                preserves_unrelated_local_work,
                ..
            }
            | Self::IncompatibleTarget {
                preserves_unrelated_local_work,
                ..
            }
            | Self::UnsupportedCarrier {
                preserves_unrelated_local_work,
                ..
            }
            | Self::AdmissionDenied {
                preserves_unrelated_local_work,
                ..
            }
            | Self::AdmissionUnavailable {
                preserves_unrelated_local_work,
                ..
            } => *preserves_unrelated_local_work,
        }
    }
}

/// Typed identifier for selecting an installed plugin from [`AuthorizedPluginStore`].
/// Never accepts raw filesystem paths, shell commands, or script names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSelection {
    pub plugin_id: String,
    pub version: String,
    pub target: String,
    pub carrier: ExtensionCarrier,
}

impl PluginSelection {
    pub fn new(
        plugin_id: impl Into<String>,
        version: impl Into<String>,
        target: impl Into<String>,
        carrier: ExtensionCarrier,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            version: version.into(),
            target: target.into(),
            carrier,
        }
    }

    pub fn validate(&self) -> Result<(), Box<PluginAdmissionOutcome>> {
        validate_store_segment("plugin_id", &self.plugin_id)?;
        validate_store_segment("version", &self.version)?;
        validate_store_segment("target", &self.target)?;
        Ok(())
    }

    /// Fail-closed denial whenever a caller or project tries to supply an
    /// arbitrary executable path instead of resolving from [`AuthorizedPluginStore`].
    pub fn reject_arbitrary_project_path(raw_path: &Path) -> PluginAdmissionOutcome {
        PluginAdmissionOutcome::admission_denied(
            "PLUGIN_ARBITRARY_EXECUTABLE_DENIED",
            format!(
                "arbitrary project or caller executable path `{}` is forbidden; plugins must resolve strictly from Decapod's authorized plugin manager",
                raw_path.display()
            ),
            "Install and restore the plugin through Decapod's authorized plugin manager (`decapod plugin restore`) instead of pointing to a project file or script.",
        )
    }

    /// Fail-closed denial whenever a caller attempts `PATH` command-name lookup.
    pub fn reject_path_command_lookup(command_name: &str) -> PluginAdmissionOutcome {
        PluginAdmissionOutcome::admission_denied(
            "PLUGIN_PATH_LOOKUP_DENIED",
            format!(
                "PATH command-name lookup for `{command_name}` is forbidden in the plugin host"
            ),
            "Select the plugin by verified `(plugin_id, version, target, carrier)` from Decapod's authorized plugin store.",
        )
    }

    /// Fail-closed denial for local source builds in the plugin host.
    pub fn reject_local_source_build(plugin_id: &str) -> PluginAdmissionOutcome {
        PluginAdmissionOutcome::admission_denied(
            "PLUGIN_LOCAL_SOURCE_BUILD_DENIED",
            format!(
                "local source builds for plugin `{plugin_id}` are forbidden; only precompiled, Marketplace-admitted artifacts may run"
            ),
            "Fetch the precompiled compatible artifact for this host via `decapod plugin restore`.",
        )
    }
}

fn validate_store_segment(field: &str, value: &str) -> Result<(), Box<PluginAdmissionOutcome>> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed != value
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains(':')
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(Box::new(PluginAdmissionOutcome::admission_denied(
            "PLUGIN_INVALID_SELECTION_IDENTIFIER",
            format!(
                "invalid `{field}` value `{value}`: path separators, traversal, whitespace, and command syntax are forbidden"
            ),
            "Supply a canonical `(plugin_id, version, target, carrier)` identifier managed by Decapod.",
        )));
    }
    Ok(())
}

/// Host admission policy controlling target compatibility, supported carriers,
/// host API, and permitted plugin scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceAdmissionPolicy {
    pub host_native_target: String,
    pub supported_host_api: String,
    pub supported_carriers: BTreeSet<ExtensionCarrier>,
    pub permitted_scopes: BTreeSet<ExtensionCapability>,
    pub require_compiled_binary_format: bool,
}

impl Default for MarketplaceAdmissionPolicy {
    fn default() -> Self {
        Self::default_read_only_observation()
    }
}

impl MarketplaceAdmissionPolicy {
    pub fn default_read_only_observation() -> Self {
        let mut supported_carriers = BTreeSet::new();
        supported_carriers.insert(ExtensionCarrier::StdioJsonRpc);
        supported_carriers.insert(ExtensionCarrier::WasmComponent);

        let mut permitted_scopes = BTreeSet::new();
        permitted_scopes.insert(ExtensionCapability::ObserveRepoMetadata);
        permitted_scopes.insert(ExtensionCapability::ObserveInfraGraph);
        permitted_scopes.insert(ExtensionCapability::ObserveSdlcSignals);
        permitted_scopes.insert(ExtensionCapability::SecretRefMetadataOnly);
        permitted_scopes.insert(ExtensionCapability::WasmFuelBounded);

        Self {
            host_native_target: current_native_target_triple().to_string(),
            supported_host_api: DEFAULT_PLUGIN_HOST_API.to_string(),
            supported_carriers,
            permitted_scopes,
            require_compiled_binary_format: true,
        }
    }

    pub fn with_host_native_target(mut self, target: impl Into<String>) -> Self {
        self.host_native_target = target.into();
        self
    }

    pub fn with_supported_host_api(mut self, host_api: impl Into<String>) -> Self {
        self.supported_host_api = host_api.into();
        self
    }

    pub fn with_supported_carriers(
        mut self,
        carriers: impl IntoIterator<Item = ExtensionCarrier>,
    ) -> Self {
        self.supported_carriers = carriers.into_iter().collect();
        self
    }

    pub fn with_permitted_scopes(
        mut self,
        scopes: impl IntoIterator<Item = ExtensionCapability>,
    ) -> Self {
        self.permitted_scopes = scopes.into_iter().collect();
        self
    }

    pub fn expected_target_for_carrier(&self, carrier: ExtensionCarrier) -> &str {
        match carrier {
            ExtensionCarrier::WasmComponent => WASM_COMPONENT_TARGET_TRIPLE,
            ExtensionCarrier::StdioJsonRpc => self.host_native_target.as_str(),
        }
    }
}

/// Mutable host lifecycle state governing active account session, revocations,
/// policy epoch rollback protection, listing rollback protection, and
/// single-use challenge consumption.
#[derive(Debug, Default)]
struct MarketplaceLifecycleState {
    active_github_user_id: Option<u64>,
    active_device_key_sha256: Option<[u8; 32]>,
    min_policy_epoch: u64,
    min_listing_revisions: BTreeMap<String, u64>,
    revoked_listings: BTreeSet<String>,
    revoked_releases: BTreeSet<(String, u64)>,
    revoked_artifacts: BTreeSet<String>,
    revoked_accounts: BTreeSet<u64>,
    consumed_challenges: BTreeSet<[u8; 32]>,
    unavailable_reason: Option<String>,
}

/// Shared Decapod Marketplace admission authority used by Pincher across BOTH
/// executable carriers (`StdioJsonRpc` and `WasmComponent`), delivery adapters,
/// and runtime host execution.
#[derive(Debug, Clone)]
pub struct MarketplaceAdmissionAuthority {
    pins: Option<MarketplacePlatformPins>,
    policy: MarketplaceAdmissionPolicy,
    lifecycle: Arc<Mutex<MarketplaceLifecycleState>>,
}

impl MarketplaceAdmissionAuthority {
    /// Production default with unprovisioned platform trust roots (`None`).
    /// Always fails closed with `MARKET_ROOTS_UNPROVISIONED` until verified
    /// host trust roots are provisioned.
    pub fn production_default(policy: MarketplaceAdmissionPolicy) -> Self {
        Self {
            pins: PRODUCTION_PLATFORM_PINS,
            policy,
            lifecycle: Arc::new(Mutex::new(MarketplaceLifecycleState::default())),
        }
    }

    /// Construct an authority pinned to host-verified dual Ed25519 platform
    /// trust roots (used by hosts with provisioned roots and shared conformance tests).
    pub fn with_host_roots(
        pins: MarketplacePlatformPins,
        policy: MarketplaceAdmissionPolicy,
    ) -> Self {
        Self {
            pins: Some(pins),
            policy,
            lifecycle: Arc::new(Mutex::new(MarketplaceLifecycleState::default())),
        }
    }

    pub fn policy(&self) -> &MarketplaceAdmissionPolicy {
        &self.policy
    }

    pub fn set_active_session(&self, github_user_id: u64, device_key_sha256: [u8; 32]) {
        if let Ok(mut guard) = self.lifecycle.lock() {
            guard.active_github_user_id = Some(github_user_id);
            guard.active_device_key_sha256 = Some(device_key_sha256);
        }
    }

    pub fn clear_active_session(&self) {
        if let Ok(mut guard) = self.lifecycle.lock() {
            guard.active_github_user_id = None;
            guard.active_device_key_sha256 = None;
        }
    }

    pub fn revoke_listing(&self, listing_id: impl Into<String>) {
        if let Ok(mut guard) = self.lifecycle.lock() {
            guard.revoked_listings.insert(listing_id.into());
        }
    }

    pub fn revoke_release(&self, listing_id: impl Into<String>, listing_revision: u64) {
        if let Ok(mut guard) = self.lifecycle.lock() {
            guard
                .revoked_releases
                .insert((listing_id.into(), listing_revision));
        }
    }

    pub fn reauthorize_listing(&self, listing_id: impl Into<String>, new_min_revision: u64) {
        if let Ok(mut guard) = self.lifecycle.lock() {
            let id = listing_id.into();
            guard.revoked_listings.remove(&id);
            let entry = guard.min_listing_revisions.entry(id).or_insert(0);
            if new_min_revision > *entry {
                *entry = new_min_revision;
            }
        }
    }

    pub fn revoke_artifact(&self, artifact_sha256: impl Into<String>) {
        if let Ok(mut guard) = self.lifecycle.lock() {
            guard
                .revoked_artifacts
                .insert(artifact_sha256.into().to_ascii_lowercase());
        }
    }

    pub fn bump_policy_epoch(&self, new_min_epoch: u64) {
        if let Ok(mut guard) = self.lifecycle.lock()
            && new_min_epoch > guard.min_policy_epoch
        {
            guard.min_policy_epoch = new_min_epoch;
        }
    }

    pub fn revoke_account(&self, github_user_id: u64) {
        if let Ok(mut guard) = self.lifecycle.lock() {
            guard.revoked_accounts.insert(github_user_id);
        }
    }

    pub fn set_unavailable(&self, reason: Option<String>) {
        if let Ok(mut guard) = self.lifecycle.lock() {
            guard.unavailable_reason = reason;
        }
    }

    /// Evaluate the shared Decapod Marketplace admission decision before
    /// installing or starting any plugin binary across EITHER carrier.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_admission(
        &self,
        manifest: &ExtensionManifest,
        artifact_bytes: &[u8],
        request: &MarketplaceAdmissionRequest,
        proof: &MarketplaceAdmissionProof,
        expected_operation: MarketplaceOperation,
        expected_carrier: ExtensionCarrier,
        repo_policy: &DataGovernancePolicy,
    ) -> PluginAdmissionOutcome {
        // 1. Check host admission service availability (never blocks unrelated local work).
        {
            let Ok(guard) = self.lifecycle.lock() else {
                return PluginAdmissionOutcome::admission_unavailable(
                    "MARKET_ADMISSION_STATE_LOCKED",
                    "marketplace admission lifecycle state lock poisoned",
                    "Retry after restoring the host admission state; unrelated local work remains unaffected.",
                );
            };
            if let Some(ref reason) = guard.unavailable_reason {
                return PluginAdmissionOutcome::admission_unavailable(
                    "MARKET_ADMISSION_UNAVAILABLE",
                    format!("Decapod Marketplace admission decision is unavailable: {reason}"),
                    "Sync authorization when connectivity returns (`decapod plugin status`); unrelated local work remains unaffected.",
                );
            }
        }

        // 2. Enforce carrier support (no silent fallback to another carrier!).
        let supported_carriers: Vec<ExtensionCarrier> =
            self.policy.supported_carriers.iter().copied().collect();
        if !self.policy.supported_carriers.contains(&expected_carrier)
            || manifest.carrier != expected_carrier
        {
            return PluginAdmissionOutcome::UnsupportedCarrier {
                plugin_id: manifest.extension_id.clone(),
                carrier: manifest.carrier,
                supported_carriers,
                code: "PLUGIN_CARRIER_UNSUPPORTED".to_string(),
                reason: format!(
                    "carrier `{:?}` is unsupported for plugin `{}` on this host (requested `{:?}`)",
                    manifest.carrier, manifest.extension_id, expected_carrier
                ),
                recovery_guidance:
                    "Use a release published for a supported carrier (`decapod plugin inspect`); Pincher will not fall back to another carrier or script."
                        .to_string(),
                preserves_unrelated_local_work: true,
            };
        }

        // 3. Enforce target & host API compatibility before trusting any signature or bytes.
        let expected_target = self.policy.expected_target_for_carrier(expected_carrier);
        if manifest.target != expected_target
            || request.target != expected_target
            || manifest.host_api != self.policy.supported_host_api
            || request.host_api != self.policy.supported_host_api
        {
            let observed_target = if manifest.target != expected_target {
                manifest.target.clone()
            } else {
                request.target.clone()
            };
            return PluginAdmissionOutcome::IncompatibleTarget {
                plugin_id: manifest.extension_id.clone(),
                version: manifest.version.clone(),
                host_target: expected_target.to_string(),
                artifact_target: observed_target,
                host_api: self.policy.supported_host_api.clone(),
                code: "PLUGIN_TARGET_OR_API_INCOMPATIBLE".to_string(),
                reason: format!(
                    "plugin `{}@{}` target/host_api (`{}` / `{}`) is incompatible with host (`{expected_target}` / `{}`)",
                    manifest.extension_id,
                    manifest.version,
                    manifest.target,
                    manifest.host_api,
                    self.policy.supported_host_api
                ),
                recovery_guidance: format!(
                    "Restore a compatible build for `{expected_target}` via `decapod plugin restore {} --version {}`.",
                    manifest.extension_id, manifest.version
                ),
                preserves_unrelated_local_work: true,
            };
        }

        // 4. Require provisioned platform trust roots (fail closed when None).
        let Some(pins) = self.pins else {
            return PluginAdmissionOutcome::admission_unavailable(
                "MARKET_ROOTS_UNPROVISIONED",
                "Decapod Marketplace platform trust roots are not provisioned in this host",
                "Use an official host build with provisioned Decapod Marketplace platform trust roots; unrelated local work remains unaffected.",
            );
        };
        if pins.release_public_key == pins.grant_public_key
            || pins.release_public_key == [0; 32]
            || pins.grant_public_key == [0; 32]
        {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_INVALID_PINS",
                "provisioned Marketplace release and grant public keys must be distinct and non-zero",
                "Re-provision distinct Decapod Marketplace platform trust roots.",
            );
        }

        // 5. Enforce operation binding (Install vs Run).
        if request.operation != expected_operation {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_OPERATION_MISMATCH",
                format!(
                    "admission request operation `{:?}` does not match required operation `{:?}`",
                    request.operation, expected_operation
                ),
                "Request a fresh Decapod Marketplace authorization scoped to this exact operation.",
            );
        }

        // 6. Enforce listing & policy freshness inputs (exact Decapod #2764 checks).
        let Some(active_listing) = request
            .active_listing
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return PluginAdmissionOutcome::admission_unavailable(
                "MARKET_LISTING_UNAVAILABLE",
                "active Marketplace catalog listing is missing or unavailable",
                "Refresh catalog status via `decapod plugin status` before retrying.",
            );
        };
        if request.listing_revision == 0
            || request.publisher_id.trim().is_empty()
            || request.host_api.trim().is_empty()
            || request.dependencies_sha256 == [0; 32]
            || request.target.trim().is_empty()
            || request.policy_epoch == 0
            || request.now >= request.policy_expires_at
        {
            return PluginAdmissionOutcome::admission_unavailable(
                "MARKET_LISTING_UNAVAILABLE",
                "Marketplace listing metadata or policy epoch is unavailable or expired",
                "Sync active Marketplace catalog metadata (`decapod plugin status`) and retry.",
            );
        }

        // 7. Enforce grant inputs and validity window.
        if request.github_user_id == 0
            || request.device_key_sha256 == [0; 32]
            || request.challenge == [0; 32]
        {
            return PluginAdmissionOutcome::admission_unavailable(
                "MARKET_GRANT_UNAVAILABLE",
                "active GitHub account session, device identity, or fresh challenge is missing",
                "Sign in and refresh authorization via `decapod plugin status` before running this plugin.",
            );
        }
        if proof.issued_at > request.now {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_GRANT_NOT_YET_VALID",
                "Marketplace account grant issued_at is in the future",
                "Check host clock synchronization and request a fresh account grant.",
            );
        }
        if request.now >= proof.expires_at {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_GRANT_EXPIRED",
                "Marketplace account grant has expired",
                "Re-authorize the current signed-in account and device to obtain a fresh grant.",
            );
        }

        // 8. Check host lifecycle state (account switch, device mismatch, revocation, rollback, replay).
        {
            let Ok(guard) = self.lifecycle.lock() else {
                return PluginAdmissionOutcome::admission_unavailable(
                    "MARKET_ADMISSION_STATE_LOCKED",
                    "marketplace admission lifecycle state lock poisoned",
                    "Retry after restoring the host admission state.",
                );
            };
            if let Some(active_uid) = guard.active_github_user_id
                && request.github_user_id != active_uid
            {
                return PluginAdmissionOutcome::admission_denied(
                    "MARKET_ACCOUNT_MISMATCH",
                    format!(
                        "grant account `{}` does not match active signed-in account `{active_uid}`",
                        request.github_user_id
                    ),
                    "Re-authorize or restore this plugin under the currently signed-in account; another user's authorization is never reused.",
                );
            }
            if let Some(active_dev) = guard.active_device_key_sha256
                && request.device_key_sha256 != active_dev
            {
                return PluginAdmissionOutcome::admission_denied(
                    "MARKET_DEVICE_MISMATCH",
                    "grant device identity does not match the active host device key",
                    "Request a fresh grant bound to this device via `decapod plugin restore`.",
                );
            }
            if guard.revoked_accounts.contains(&request.github_user_id) {
                return PluginAdmissionOutcome::admission_denied(
                    "MARKET_ACCOUNT_REVOKED",
                    "account authorization has been revoked",
                    "Sign in with an authorized account and obtain a new grant.",
                );
            }
            if request.policy_epoch < guard.min_policy_epoch {
                return PluginAdmissionOutcome::admission_denied(
                    "MARKET_POLICY_EPOCH_REVOKED",
                    format!(
                        "grant policy epoch {} is older than required active epoch {}",
                        request.policy_epoch, guard.min_policy_epoch
                    ),
                    "Refresh Marketplace authorization under the current policy epoch.",
                );
            }
            if guard.revoked_listings.contains(active_listing) {
                return PluginAdmissionOutcome::admission_denied(
                    "MARKET_LISTING_REVOKED",
                    format!("Marketplace listing `{active_listing}` has been revoked"),
                    "Remove or update the revoked plugin via `decapod plugin status`; unrelated local work remains unaffected.",
                );
            }
            if guard
                .revoked_releases
                .contains(&(active_listing.to_string(), request.listing_revision))
            {
                return PluginAdmissionOutcome::admission_denied(
                    "MARKET_RELEASE_REVOKED",
                    format!(
                        "Marketplace release `{active_listing}` revision {} has been revoked",
                        request.listing_revision
                    ),
                    "Update to a newly admitted release revision via `decapod plugin update`.",
                );
            }
            if let Some(&min_rev) = guard.min_listing_revisions.get(active_listing)
                && request.listing_revision < min_rev
            {
                return PluginAdmissionOutcome::admission_denied(
                    "MARKET_LISTING_ROLLBACK_DENIED",
                    format!(
                        "listing revision {} is older than observed high-water revision {min_rev}",
                        request.listing_revision
                    ),
                    "Rolled-back releases are not automatically admissible; use an authorized current revision.",
                );
            }
            if guard.consumed_challenges.contains(&request.challenge) {
                return PluginAdmissionOutcome::admission_denied(
                    "MARKET_CHALLENGE_REPLAYED",
                    "Marketplace admission challenge was already consumed",
                    "Generate a fresh single-use host challenge and obtain a new grant.",
                );
            }
        }

        // 9. Verify non-empty artifact bytes, compiled binary format, and artifact hash.
        if artifact_bytes.is_empty() {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_EMPTY_ARTIFACT",
                "plugin artifact is empty",
                "Restore a verified non-empty binary via `decapod plugin restore`.",
            );
        }
        if artifact_bytes.len() > MAX_AUTHORIZED_PLUGIN_ARTIFACT_BYTES {
            return PluginAdmissionOutcome::admission_denied(
                "PLUGIN_ARTIFACT_TOO_LARGE",
                format!(
                    "plugin artifact size {} exceeds hard host limit {MAX_AUTHORIZED_PLUGIN_ARTIFACT_BYTES}",
                    artifact_bytes.len()
                ),
                "Install a bounded compatible plugin release.",
            );
        }
        if self.policy.require_compiled_binary_format
            && let Err(outcome) = verify_compiled_artifact_format(
                manifest,
                expected_carrier,
                expected_target,
                artifact_bytes,
                &self.policy.supported_host_api,
            )
        {
            return *outcome;
        }
        let actual_artifact_sha256 = sha256_hex_lower(artifact_bytes);
        {
            if let Ok(guard) = self.lifecycle.lock()
                && guard.revoked_artifacts.contains(&actual_artifact_sha256)
            {
                return PluginAdmissionOutcome::admission_denied(
                    "MARKET_ARTIFACT_REVOKED",
                    format!("plugin artifact `{actual_artifact_sha256}` has been revoked"),
                    "Install an updated non-revoked release via `decapod plugin update`.",
                );
            }
        }

        // 10. Dual-Ed25519 domain-separated signature verification (Decapod #2764 wire format).
        let release_payload = match request.release_payload(artifact_bytes.len()) {
            Ok(bytes) => bytes,
            Err(code) => {
                return PluginAdmissionOutcome::admission_denied(
                    code,
                    "failed to encode decapod.marketplace.listed-release.v1 payload",
                    "Verify Marketplace request metadata and retry.",
                );
            }
        };
        if UnparsedPublicKey::new(&ED25519, pins.release_public_key)
            .verify(&release_payload, &proof.release_signature)
            .is_err()
        {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_RELEASE_SIGNATURE",
                "platform Ed25519 signature verification failed for decapod.marketplace.listed-release.v1",
                "Ensure the plugin release carries a valid Decapod Marketplace platform release signature; publisher signatures alone cannot authorize execution.",
            );
        }
        let grant_payload = match request.grant_payload(&release_payload, proof) {
            Ok(bytes) => bytes,
            Err(code) => {
                return PluginAdmissionOutcome::admission_denied(
                    code,
                    "failed to encode decapod.marketplace.account-grant.v1 payload",
                    "Verify Marketplace account-grant metadata and retry.",
                );
            }
        };
        if UnparsedPublicKey::new(&ED25519, pins.grant_public_key)
            .verify(&grant_payload, &proof.grant_signature)
            .is_err()
        {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_GRANT_SIGNATURE",
                "platform Ed25519 signature verification failed for decapod.marketplace.account-grant.v1",
                "Obtain a valid Decapod Marketplace account grant for the signed-in account, device, operation, and challenge.",
            );
        }

        // 11. Enforce unconditional grants_readiness == false, manifest conformance,
        //     canonical digest match, and exact artifact SHA-256 binding.
        if manifest.grants_readiness {
            return PluginAdmissionOutcome::admission_denied(
                "READINESS_ESCALATION_DENIED",
                "extension manifest cannot set grants_readiness=true",
                "Reject manifests attempting to claim validation or publication readiness.",
            );
        }
        if let Err(err) = manifest.validate(repo_policy) {
            return PluginAdmissionOutcome::admission_denied(
                err.code().to_string(),
                err.to_string(),
                "Resolve the manifest or repository data-governance policy violation before running this plugin.",
            );
        }
        if manifest.artifact_sha256 != actual_artifact_sha256 {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_PACKAGE_MISMATCH",
                format!(
                    "actual artifact SHA-256 `{actual_artifact_sha256}` does not match manifest artifact_sha256 `{}`",
                    manifest.artifact_sha256
                ),
                "The installed binary bytes differ from the admitted release; restore a clean verified copy via `decapod plugin restore`.",
            );
        }
        let manifest_digest_sha256 = match manifest.manifest_digest_sha256() {
            Ok(d) => d,
            Err(err) => {
                return PluginAdmissionOutcome::admission_denied(
                    err.code().to_string(),
                    err.to_string(),
                    "Re-verify the canonical extension manifest.",
                );
            }
        };
        if manifest_digest_sha256 != request.selected_manifest_sha256 {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_PACKAGE_MISMATCH",
                format!(
                    "manifest canonical digest `{manifest_digest_sha256}` does not match admitted selected_manifest_sha256 `{}`",
                    request.selected_manifest_sha256
                ),
                "Restore the exact admitted release manifest and artifact via `decapod plugin restore`.",
            );
        }
        if let Err(err) = manifest.verify_decapod_sdk_conformance(artifact_bytes) {
            return PluginAdmissionOutcome::admission_denied(
                err.code().to_string(),
                err.to_string(),
                "Fix the extension SDK conformance failure before attempting execution.",
            );
        }

        // 12. Enforce permitted scopes / permissions compatibility.
        let mut unpermitted = Vec::new();
        for cap in &manifest.capabilities {
            if !self.policy.permitted_scopes.contains(cap) {
                unpermitted.push(format!("{cap:?}"));
            }
        }
        if !unpermitted.is_empty() {
            return PluginAdmissionOutcome::admission_denied(
                "MARKET_INCOMPATIBLE_PERMISSIONS",
                format!(
                    "plugin `{}` requests unpermitted scopes: {}",
                    manifest.extension_id,
                    unpermitted.join(", ")
                ),
                "Review and explicitly approve required plugin scopes in host policy before running this plugin; Pincher never escalates privileges automatically.",
            );
        }

        // 13. Consume single-use challenge and advance listing high-water mark ONLY on full pass.
        {
            let Ok(mut guard) = self.lifecycle.lock() else {
                return PluginAdmissionOutcome::admission_unavailable(
                    "MARKET_ADMISSION_STATE_LOCKED",
                    "marketplace admission lifecycle state lock poisoned",
                    "Retry after restoring host admission state.",
                );
            };
            guard.consumed_challenges.insert(request.challenge);
            let entry = guard
                .min_listing_revisions
                .entry(active_listing.to_string())
                .or_insert(0);
            if request.listing_revision > *entry {
                *entry = request.listing_revision;
            }
        }

        // 14. Build deterministic tamper-evident provenance record.
        let mut permitted_scopes = manifest.capabilities.clone();
        permitted_scopes.sort();
        permitted_scopes.dedup();
        let mut provenance = PluginAdmissionProvenance {
            schema_version: PLUGIN_ADMISSION_PROVENANCE_SCHEMA_VERSION.to_string(),
            admitted_release_id: format!(
                "{active_listing}@{}#rev{}",
                manifest.version, request.listing_revision
            ),
            active_listing: active_listing.to_string(),
            listing_revision: request.listing_revision,
            publisher_id: request.publisher_id.clone(),
            plugin_id: manifest.extension_id.clone(),
            version: manifest.version.clone(),
            target: manifest.target.clone(),
            host_api: manifest.host_api.clone(),
            carrier: manifest.carrier,
            manifest_digest_sha256,
            artifact_sha256: actual_artifact_sha256,
            artifact_len: artifact_bytes.len(),
            permitted_scopes,
            policy_epoch: request.policy_epoch,
            github_user_id: request.github_user_id,
            grant_issued_at: proof.issued_at,
            grant_expires_at: proof.expires_at,
            grants_readiness: false,
            admission_receipt_digest: String::new(),
        };
        provenance.admission_receipt_digest = provenance.compute_digest();

        PluginAdmissionOutcome::Admitted { provenance }
    }
}

/// Validate that the artifact bytes match a compiled binary format for the
/// declared carrier and target triple — explicitly rejecting `#!` scripts!
pub fn verify_compiled_artifact_format(
    manifest: &ExtensionManifest,
    carrier: ExtensionCarrier,
    target: &str,
    artifact_bytes: &[u8],
    host_api: &str,
) -> Result<(), Box<PluginAdmissionOutcome>> {
    if artifact_bytes.starts_with(b"#!") {
        return Err(Box::new(PluginAdmissionOutcome::admission_denied(
            "PLUGIN_SCRIPT_FALLBACK_DENIED",
            format!(
                "plugin `{}` artifact starts with `#!` shebang; script fallbacks are forbidden in the Pincher plugin host",
                manifest.extension_id
            ),
            "Install a precompiled compatible binary from Decapod's authorized plugin manager (`decapod plugin restore`).",
        )));
    }
    match carrier {
        ExtensionCarrier::WasmComponent => {
            if target != WASM_COMPONENT_TARGET_TRIPLE
                || artifact_bytes.len() < 8
                || &artifact_bytes[..4] != b"\0asm"
            {
                return Err(Box::new(PluginAdmissionOutcome::IncompatibleTarget {
                    plugin_id: manifest.extension_id.clone(),
                    version: manifest.version.clone(),
                    host_target: WASM_COMPONENT_TARGET_TRIPLE.to_string(),
                    artifact_target: target.to_string(),
                    host_api: host_api.to_string(),
                    code: "PLUGIN_WASM_FORMAT_INVALID".to_string(),
                    reason:
                        "WASM Component artifact must target `wasm32-wasip2` and carry canonical `\\0asm` header"
                            .to_string(),
                    recovery_guidance: format!(
                        "Restore a verified `wasm32-wasip2` component via `decapod plugin restore {} --version {}`.",
                        manifest.extension_id, manifest.version
                    ),
                    preserves_unrelated_local_work: true,
                }));
            }
        }
        ExtensionCarrier::StdioJsonRpc => {
            let valid_magic = if target.contains("apple-darwin") {
                is_macho_binary(artifact_bytes)
            } else if target.contains("linux")
                || target.contains("freebsd")
                || target.contains("openbsd")
                || target.contains("netbsd")
            {
                is_elf_binary(artifact_bytes)
            } else if target.contains("windows") {
                is_pe_binary(artifact_bytes)
            } else {
                false
            };
            if !valid_magic {
                return Err(Box::new(PluginAdmissionOutcome::IncompatibleTarget {
                    plugin_id: manifest.extension_id.clone(),
                    version: manifest.version.clone(),
                    host_target: target.to_string(),
                    artifact_target: detect_binary_format_label(artifact_bytes).to_string(),
                    host_api: host_api.to_string(),
                    code: "PLUGIN_INCOMPATIBLE_BINARY_FORMAT".to_string(),
                    reason: format!(
                        "installed StdioJsonRpc binary format (`{}`) does not match target `{target}`",
                        detect_binary_format_label(artifact_bytes)
                    ),
                    recovery_guidance: format!(
                        "Restore a compatible compiled binary for `{target}` via `decapod plugin restore {} --version {}`.",
                        manifest.extension_id, manifest.version
                    ),
                    preserves_unrelated_local_work: true,
                }));
            }
        }
    }
    Ok(())
}

fn is_macho_binary(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    matches!(
        [bytes[0], bytes[1], bytes[2], bytes[3]],
        [0xFE, 0xED, 0xFA, 0xCE]
            | [0xFE, 0xED, 0xFA, 0xCF]
            | [0xCE, 0xFA, 0xED, 0xFE]
            | [0xCF, 0xFA, 0xED, 0xFE]
            | [0xCA, 0xFE, 0xBA, 0xBE]
            | [0xBE, 0xBA, 0xFE, 0xCA]
            | [0xCA, 0xFE, 0xBA, 0xBF]
            | [0xBF, 0xBA, 0xFE, 0xCA]
    )
}

fn is_elf_binary(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && &bytes[..4] == b"\x7fELF"
}

fn is_pe_binary(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && &bytes[..2] == b"MZ"
}

fn detect_binary_format_label(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"#!") {
        "shebang-script"
    } else if bytes.len() >= 4 && &bytes[..4] == b"\0asm" {
        "wasm32-wasip2"
    } else if is_macho_binary(bytes) {
        "mach-o"
    } else if is_elf_binary(bytes) {
        "elf"
    } else if is_pe_binary(bytes) {
        "pe"
    } else {
        "unknown-uncompiled"
    }
}

fn carrier_dir_name(carrier: ExtensionCarrier) -> &'static str {
    match carrier {
        ExtensionCarrier::StdioJsonRpc => "stdio_jsonrpc",
        ExtensionCarrier::WasmComponent => "wasm_component",
    }
}

fn artifact_filename_for_carrier(carrier: ExtensionCarrier) -> &'static str {
    match carrier {
        ExtensionCarrier::StdioJsonRpc => "artifact.bin",
        ExtensionCarrier::WasmComponent => "component.wasm",
    }
}

fn default_install_schema_version() -> String {
    AUTHORIZED_PLUGIN_INSTALL_SCHEMA_VERSION.to_string()
}

/// Authorized plugin manager installation metadata persisted alongside the
/// verified binary inside [`AuthorizedPluginStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledPluginRecord {
    #[serde(default = "default_install_schema_version")]
    pub schema_version: String,
    pub plugin_id: String,
    pub version: String,
    pub target: String,
    pub host_api: String,
    pub carrier: ExtensionCarrier,
    pub active_listing: String,
    pub listing_revision: u64,
    pub publisher_id: String,
    pub manifest_digest_sha256: String,
    pub artifact_sha256: String,
    pub artifact_len: usize,
    pub artifact_filename: String,
    pub installed_for_github_user_id: u64,
    pub installed_at: DateTime<Utc>,
    pub install_provenance_digest: String,
}

/// Exact verified-location artifact resolved from [`AuthorizedPluginStore`]
/// prior to Marketplace `Run` admission and execution.
#[derive(Debug, Clone)]
pub struct ResolvedInstalledArtifact {
    pub record: InstalledPluginRecord,
    pub manifest: ExtensionManifest,
    pub artifact_bytes: Vec<u8>,
    pub artifact_sha256: String,
    pub canonical_artifact_path: PathBuf,
}

/// Resolver and staging store for Decapod's authorized plugin manager directory
/// (`DecapodLabs/decapod#2768`, `DecapodLabs/pincher#75`).
///
/// Strictly enforces:
/// - Store root MUST be an absolute path OUTSIDE every excluded project
///   repository and `.decapod/` sidecar directory.
/// - No symlinks anywhere in the store hierarchy.
/// - No `PATH` command-name lookup, arbitrary project executable path, script
///   fallback, or local source build.
/// - Atomic promotion from `.staging/` ONLY after passing Marketplace `Install`
///   admission, leaving any previous admissible version intact on failure.
#[derive(Debug, Clone)]
pub struct AuthorizedPluginStore {
    store_root: PathBuf,
    excluded_roots: Vec<PathBuf>,
}

impl AuthorizedPluginStore {
    /// Construct an [`AuthorizedPluginStore`] anchored at `store_root` and
    /// strictly isolated from every directory in `excluded_roots` (project repo
    /// root, project `.decapod` sidecar, etc.).
    pub fn new(
        store_root: PathBuf,
        excluded_roots: Vec<PathBuf>,
    ) -> Result<Self, Box<PluginAdmissionOutcome>> {
        if !store_root.is_absolute()
            || store_root
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                "STORE_ROOT_INVALID",
                format!(
                    "authorized plugin store root `{}` must be an absolute path without `..`",
                    store_root.display()
                ),
                "Configure Decapod's authorized plugin manager store at an absolute path outside the project repository.",
            )));
        }

        if store_root.exists() {
            let meta = fs::symlink_metadata(&store_root).map_err(|e| {
                Box::new(PluginAdmissionOutcome::admission_unavailable(
                    "STORE_ROOT_UNREADABLE",
                    format!("failed inspecting authorized plugin store: {e}"),
                    "Check directory permissions for Decapod's authorized plugin store.",
                ))
            })?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                    "PLUGIN_SYMLINK_FORBIDDEN",
                    "authorized plugin store root must be a real directory, never a symlink",
                    "Use a real local directory outside the project repository for Decapod's plugin store.",
                )));
            }
        }

        let norm_store = normalize_for_boundary_check(&store_root);
        let mut normalized_excluded = Vec::with_capacity(excluded_roots.len());
        for excluded in excluded_roots {
            let norm_ex = normalize_for_boundary_check(&excluded);
            if norm_store == norm_ex || norm_store.starts_with(&norm_ex) {
                return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                    "STORE_INSIDE_PROJECT_BOUNDARY",
                    format!(
                        "authorized plugin store `{}` must reside strictly outside project/sidecar directory `{}`",
                        store_root.display(),
                        excluded.display()
                    ),
                    "Store authorized plugins under Decapod's user-scoped plugin manager directory outside the project repository and `.decapod/` sidecar.",
                )));
            }
            normalized_excluded.push(norm_ex);
        }

        Ok(Self {
            store_root,
            excluded_roots: normalized_excluded,
        })
    }

    /// Build the default user-scoped Decapod authorized plugin store path
    /// (`<data_local_dir>/decapod/plugins`), excluding `repo_root` and its
    /// `.decapod` sidecar directory.
    pub fn default_for_repo(repo_root: &Path) -> Result<Self, Box<PluginAdmissionOutcome>> {
        let base = dirs::data_local_dir().ok_or_else(|| {
            Box::new(PluginAdmissionOutcome::admission_unavailable(
                "STORE_DEFAULT_DIR_UNAVAILABLE",
                "unable to resolve local user data directory for Decapod plugin store",
                "Configure an explicit authorized plugin store directory outside the project repository.",
            ))
        })?;
        let store_root = base.join("decapod").join("plugins");
        let sidecar_root = repo_root.join(".decapod");
        Self::new(store_root, vec![repo_root.to_path_buf(), sidecar_root])
    }

    pub fn store_root(&self) -> &Path {
        &self.store_root
    }

    fn plugin_version_dir(&self, plugin_id: &str, version: &str) -> PathBuf {
        self.store_root
            .join("installed")
            .join(plugin_id)
            .join(version)
    }

    fn slot_dir(&self, selection: &PluginSelection) -> PathBuf {
        self.plugin_version_dir(&selection.plugin_id, &selection.version)
            .join(&selection.target)
            .join(carrier_dir_name(selection.carrier))
    }

    /// Stage, cryptographically admit (`MarketplaceOperation::Install`), and
    /// atomically promote a verified plugin release into [`AuthorizedPluginStore`].
    ///
    /// On ANY denial, staging is cleaned up and any previously installed
    /// admissible version remains intact.
    #[allow(clippy::too_many_arguments)]
    pub fn install_verified(
        &self,
        authority: &MarketplaceAdmissionAuthority,
        manifest: &ExtensionManifest,
        artifact_bytes: &[u8],
        request: &MarketplaceAdmissionRequest,
        proof: &MarketplaceAdmissionProof,
        repo_policy: &DataGovernancePolicy,
    ) -> Result<InstalledPluginRecord, Box<PluginAdmissionOutcome>> {
        let selection = PluginSelection::new(
            manifest.extension_id.clone(),
            manifest.version.clone(),
            manifest.target.clone(),
            manifest.carrier,
        );
        selection.validate()?;

        let outcome = authority.evaluate_admission(
            manifest,
            artifact_bytes,
            request,
            proof,
            MarketplaceOperation::Install,
            manifest.carrier,
            repo_policy,
        );
        let provenance = match outcome {
            PluginAdmissionOutcome::Admitted { provenance } => provenance,
            denied => return Err(Box::new(denied)),
        };

        let staging_parent = self.store_root.join(".staging");
        fs::create_dir_all(&staging_parent).map_err(|e| {
            Box::new(PluginAdmissionOutcome::admission_unavailable(
                "STORE_STAGING_CREATE_FAILED",
                format!("failed creating plugin staging directory: {e}"),
                "Check filesystem permissions for Decapod's authorized plugin store.",
            ))
        })?;
        let stage_dir = staging_parent.join(format!(
            "stg_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        ));
        fs::create_dir_all(&stage_dir).map_err(|e| {
            Box::new(PluginAdmissionOutcome::admission_unavailable(
                "STORE_STAGING_CREATE_FAILED",
                format!("failed creating staging slot: {e}"),
                "Check filesystem permissions for Decapod's authorized plugin store.",
            ))
        })?;

        let artifact_filename = artifact_filename_for_carrier(manifest.carrier);
        let stage_artifact_path = stage_dir.join(artifact_filename);
        let stage_manifest_path = stage_dir.join("manifest.json");
        let stage_record_path = stage_dir.join("install_record.json");

        let record = InstalledPluginRecord {
            schema_version: AUTHORIZED_PLUGIN_INSTALL_SCHEMA_VERSION.to_string(),
            plugin_id: manifest.extension_id.clone(),
            version: manifest.version.clone(),
            target: manifest.target.clone(),
            host_api: manifest.host_api.clone(),
            carrier: manifest.carrier,
            active_listing: provenance.active_listing.clone(),
            listing_revision: provenance.listing_revision,
            publisher_id: provenance.publisher_id.clone(),
            manifest_digest_sha256: provenance.manifest_digest_sha256.clone(),
            artifact_sha256: provenance.artifact_sha256.clone(),
            artifact_len: provenance.artifact_len,
            artifact_filename: artifact_filename.to_string(),
            installed_for_github_user_id: provenance.github_user_id,
            installed_at: Utc::now(),
            install_provenance_digest: provenance.admission_receipt_digest.clone(),
        };

        let write_result: Result<(), String> = (|| {
            fs::write(&stage_artifact_path, artifact_bytes).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            if manifest.carrier == ExtensionCarrier::StdioJsonRpc {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(&stage_artifact_path)
                    .map_err(|e| e.to_string())?
                    .permissions();
                perms.set_mode(0o500);
                fs::set_permissions(&stage_artifact_path, perms).map_err(|e| e.to_string())?;
            }
            let manifest_json = serde_json::to_vec_pretty(manifest).map_err(|e| e.to_string())?;
            fs::write(&stage_manifest_path, manifest_json).map_err(|e| e.to_string())?;
            let record_json = serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?;
            fs::write(&stage_record_path, record_json).map_err(|e| e.to_string())?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(Box::new(PluginAdmissionOutcome::admission_unavailable(
                "STORE_STAGE_WRITE_FAILED",
                format!("failed writing staged plugin files: {err}"),
                "Check disk space and permissions for Decapod's authorized plugin store.",
            )));
        }

        let target_slot = self.slot_dir(&selection);
        let Some(target_parent) = target_slot.parent() else {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(Box::new(PluginAdmissionOutcome::admission_unavailable(
                "STORE_SLOT_INVALID",
                "unable to compute parent directory for authorized plugin slot",
                "Verify Decapod plugin store configuration.",
            )));
        };
        if let Err(err) = fs::create_dir_all(target_parent) {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(Box::new(PluginAdmissionOutcome::admission_unavailable(
                "STORE_PROMOTE_FAILED",
                format!("failed creating installed plugin parent directory: {err}"),
                "Check permissions for Decapod's authorized plugin store.",
            )));
        }

        // Preserve any previous installed slot via backup swap if promotion fails.
        let backup_slot = staging_parent.join(format!(
            "bak_{}",
            ulid::Ulid::new().to_string().to_lowercase()
        ));
        let had_previous = target_slot.exists();
        if had_previous && let Err(err) = fs::rename(&target_slot, &backup_slot) {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(Box::new(PluginAdmissionOutcome::admission_unavailable(
                "STORE_PROMOTE_FAILED",
                format!("failed preserving previous installed plugin slot: {err}"),
                "Retry installation after checking plugin store permissions.",
            )));
        }

        if let Err(err) = fs::rename(&stage_dir, &target_slot) {
            if had_previous {
                let _ = fs::rename(&backup_slot, &target_slot);
            }
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(Box::new(PluginAdmissionOutcome::admission_unavailable(
                "STORE_PROMOTE_FAILED",
                format!("failed atomically promoting staged plugin: {err}"),
                "Previous installed version was preserved; retry installation.",
            )));
        }
        if had_previous {
            let _ = fs::remove_dir_all(&backup_slot);
        }

        Ok(record)
    }

    /// Remove an installed plugin slot (e.g., to exercise uninstall + `RestoreRequired`).
    pub fn remove_installed(
        &self,
        selection: &PluginSelection,
    ) -> Result<(), Box<PluginAdmissionOutcome>> {
        selection.validate()?;
        let slot = self.slot_dir(selection);
        if slot.exists() {
            fs::remove_dir_all(&slot).map_err(|e| {
                Box::new(PluginAdmissionOutcome::admission_unavailable(
                    "STORE_REMOVE_FAILED",
                    format!("failed removing installed plugin slot: {e}"),
                    "Check permissions on Decapod's authorized plugin store.",
                ))
            })?;
        }
        Ok(())
    }

    /// Return the canonical path to the installed artifact slot (for testing
    /// post-install tampering detection without exposing arbitrary execution).
    pub fn installed_artifact_path(
        &self,
        selection: &PluginSelection,
    ) -> Result<PathBuf, Box<PluginAdmissionOutcome>> {
        selection.validate()?;
        Ok(self
            .slot_dir(selection)
            .join(artifact_filename_for_carrier(selection.carrier)))
    }

    /// Resolve the exact installed plugin binary from Decapod's authorized
    /// plugin store prior to Marketplace `Run` admission.
    ///
    /// Strictly guarantees:
    /// - Unsupported carriers return `UnsupportedCarrier` (no carrier fallback).
    /// - Wrong host targets or incompatible installed targets return `IncompatibleTarget`.
    /// - Absent/uninstalled plugins return `RestoreRequired` with safe restore guidance.
    /// - Symlinks, store escapes, non-regular files, and `#!` scripts fail closed.
    /// - Artifact bytes are read ONCE from the verified regular file and hashed
    ///   in memory to eliminate TOCTOU races.
    pub fn resolve_for_execution(
        &self,
        selection: &PluginSelection,
        policy: &MarketplaceAdmissionPolicy,
    ) -> Result<ResolvedInstalledArtifact, Box<PluginAdmissionOutcome>> {
        selection.validate()?;

        // 1. Check carrier support first (no carrier fallback).
        if !policy.supported_carriers.contains(&selection.carrier) {
            return Err(Box::new(PluginAdmissionOutcome::UnsupportedCarrier {
                plugin_id: selection.plugin_id.clone(),
                carrier: selection.carrier,
                supported_carriers: policy.supported_carriers.iter().copied().collect(),
                code: "PLUGIN_CARRIER_UNSUPPORTED".to_string(),
                reason: format!(
                    "carrier `{:?}` is not supported by this Pincher plugin host",
                    selection.carrier
                ),
                recovery_guidance:
                    "Configure or install a plugin release matching a supported carrier; Pincher will not fall back to another carrier or script."
                        .to_string(),
                preserves_unrelated_local_work: true,
            }));
        }

        // 2. Check requested target compatibility against this host.
        let expected_target = policy.expected_target_for_carrier(selection.carrier);
        if selection.target != expected_target {
            return Err(Box::new(PluginAdmissionOutcome::IncompatibleTarget {
                plugin_id: selection.plugin_id.clone(),
                version: selection.version.clone(),
                host_target: expected_target.to_string(),
                artifact_target: selection.target.clone(),
                host_api: policy.supported_host_api.clone(),
                code: "PLUGIN_TARGET_INCOMPATIBLE".to_string(),
                reason: format!(
                    "requested target `{}` for `{}@{}` is incompatible with host target `{expected_target}`",
                    selection.target, selection.plugin_id, selection.version
                ),
                recovery_guidance: format!(
                    "Restore the compatible build for `{expected_target}` via `decapod plugin restore {} --version {}`.",
                    selection.plugin_id, selection.version
                ),
                preserves_unrelated_local_work: true,
            }));
        }

        // 3. Verify store hierarchy has no symlinks and check presence.
        let installed_root = self.store_root.join("installed");
        let plugin_dir = installed_root.join(&selection.plugin_id);
        let version_dir = plugin_dir.join(&selection.version);
        let target_dir = version_dir.join(&selection.target);
        let slot_dir = target_dir.join(carrier_dir_name(selection.carrier));

        for ancestor in [
            self.store_root.as_path(),
            installed_root.as_path(),
            plugin_dir.as_path(),
            version_dir.as_path(),
            target_dir.as_path(),
            slot_dir.as_path(),
        ] {
            if let Ok(meta) = fs::symlink_metadata(ancestor)
                && meta.file_type().is_symlink()
            {
                return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                    "PLUGIN_SYMLINK_FORBIDDEN",
                    format!(
                        "symlink detected in authorized plugin store path `{}`",
                        ancestor.display()
                    ),
                    "Repair Decapod's authorized plugin store and restore the plugin via `decapod plugin restore`.",
                )));
            }
        }

        if !slot_dir.is_dir() {
            // Distinguish IncompatibleTarget (plugin installed only for another target)
            // vs UnsupportedCarrier (plugin installed only for another carrier) vs RestoreRequired.
            if version_dir.is_dir()
                && let Ok(entries) = fs::read_dir(&version_dir)
            {
                let mut other_targets = Vec::new();
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name != selection.target && entry.path().is_dir() {
                        other_targets.push(name);
                    }
                }
                other_targets.sort();
                if let Some(installed_target) = other_targets.first() {
                    return Err(Box::new(PluginAdmissionOutcome::IncompatibleTarget {
                        plugin_id: selection.plugin_id.clone(),
                        version: selection.version.clone(),
                        host_target: expected_target.to_string(),
                        artifact_target: installed_target.clone(),
                        host_api: policy.supported_host_api.clone(),
                        code: "PLUGIN_INSTALLED_FOR_DIFFERENT_TARGET".to_string(),
                        reason: format!(
                            "plugin `{}@{}` is only installed for target `{installed_target}`, not host target `{expected_target}`",
                            selection.plugin_id, selection.version
                        ),
                        recovery_guidance: format!(
                            "Restore the compatible build for `{expected_target}` via `decapod plugin restore {} --version {}`.",
                            selection.plugin_id, selection.version
                        ),
                        preserves_unrelated_local_work: true,
                    }));
                }
            }

            return Err(Box::new(PluginAdmissionOutcome::RestoreRequired {
                plugin_id: selection.plugin_id.clone(),
                version: selection.version.clone(),
                expected_target: expected_target.to_string(),
                carrier: selection.carrier,
                code: "PLUGIN_RESTORE_REQUIRED".to_string(),
                reason: format!(
                    "plugin `{}@{}` for target `{expected_target}` (`{:?}`) is not installed in Decapod's authorized plugin store",
                    selection.plugin_id, selection.version, selection.carrier
                ),
                recovery_guidance: format!(
                    "Run `decapod plugin restore {} --version {}` to fetch and verify the compatible precompiled artifact; unrelated local work remains unaffected.",
                    selection.plugin_id, selection.version
                ),
                preserves_unrelated_local_work: true,
            }));
        }

        // 4. Verify canonical paths stay strictly inside store_root and outside excluded project roots.
        let canonical_store = fs::canonicalize(&self.store_root).map_err(|e| {
            Box::new(PluginAdmissionOutcome::admission_unavailable(
                "STORE_CANONICALIZE_FAILED",
                format!("failed canonicalizing authorized plugin store: {e}"),
                "Check Decapod plugin store directory permissions.",
            ))
        })?;
        let manifest_path = slot_dir.join("manifest.json");
        let record_path = slot_dir.join("install_record.json");
        let artifact_path = slot_dir.join(artifact_filename_for_carrier(selection.carrier));

        for file_path in [&manifest_path, &record_path, &artifact_path] {
            let meta = fs::symlink_metadata(file_path).map_err(|_| {
                Box::new(PluginAdmissionOutcome::RestoreRequired {
                    plugin_id: selection.plugin_id.clone(),
                    version: selection.version.clone(),
                    expected_target: expected_target.to_string(),
                    carrier: selection.carrier,
                    code: "PLUGIN_INSTALL_INCOMPLETE".to_string(),
                    reason: format!(
                        "installed plugin slot for `{}@{}` is missing required verified artifact or metadata",
                        selection.plugin_id, selection.version
                    ),
                    recovery_guidance: format!(
                        "Restore a complete verified installation via `decapod plugin restore {} --version {}`.",
                        selection.plugin_id, selection.version
                    ),
                    preserves_unrelated_local_work: true,
                })
            })?;
            if meta.file_type().is_symlink() {
                return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                    "PLUGIN_SYMLINK_FORBIDDEN",
                    format!(
                        "symlink detected at `{}`; symlinks are forbidden inside Decapod's authorized plugin store",
                        file_path.display()
                    ),
                    "Restore a clean verified plugin via `decapod plugin restore`.",
                )));
            }
            if !meta.file_type().is_file() {
                return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                    "PLUGIN_NON_REGULAR_FILE_DENIED",
                    format!(
                        "authorized plugin store entry `{}` is not a regular file",
                        file_path.display()
                    ),
                    "Restore a clean verified plugin via `decapod plugin restore`.",
                )));
            }
            let canonical_file = fs::canonicalize(file_path).map_err(|e| {
                Box::new(PluginAdmissionOutcome::admission_denied(
                    "PLUGIN_CANONICALIZE_FAILED",
                    format!("failed canonicalizing `{}`: {e}", file_path.display()),
                    "Restore a clean verified plugin via `decapod plugin restore`.",
                ))
            })?;
            if !canonical_file.starts_with(&canonical_store) {
                return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                    "PLUGIN_STORE_ESCAPE_DENIED",
                    "resolved plugin file escaped Decapod's authorized plugin store root",
                    "Remove tampered store entries and restore via `decapod plugin restore`.",
                )));
            }
            for excluded in &self.excluded_roots {
                if canonical_file.starts_with(excluded) {
                    return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                        "STORE_INSIDE_PROJECT_BOUNDARY",
                        "resolved plugin file resides inside an excluded project or sidecar directory",
                        "Never execute plugins from the project repository or `.decapod/` sidecar.",
                    )));
                }
            }
        }

        // 5. Parse install_record.json & manifest.json.
        let record_raw = fs::read(&record_path).map_err(|e| {
            Box::new(PluginAdmissionOutcome::admission_unavailable(
                "PLUGIN_RECORD_READ_FAILED",
                format!("failed reading install_record.json: {e}"),
                "Restore the plugin via `decapod plugin restore`.",
            ))
        })?;
        let record: InstalledPluginRecord = serde_json::from_slice(&record_raw).map_err(|e| {
            Box::new(PluginAdmissionOutcome::admission_denied(
                "PLUGIN_RECORD_CORRUPT",
                format!("corrupt install_record.json: {e}"),
                "Restore a clean verified plugin via `decapod plugin restore`.",
            ))
        })?;
        if record.schema_version != AUTHORIZED_PLUGIN_INSTALL_SCHEMA_VERSION
            || record.plugin_id != selection.plugin_id
            || record.version != selection.version
            || record.target != selection.target
            || record.carrier != selection.carrier
        {
            return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                "PLUGIN_RECORD_MISMATCH",
                "installed plugin metadata does not match the selected `(plugin_id, version, target, carrier)`",
                "Restore the exact plugin via `decapod plugin restore`.",
            )));
        }

        let manifest_raw = fs::read(&manifest_path).map_err(|e| {
            Box::new(PluginAdmissionOutcome::admission_unavailable(
                "PLUGIN_MANIFEST_READ_FAILED",
                format!("failed reading manifest.json: {e}"),
                "Restore the plugin via `decapod plugin restore`.",
            ))
        })?;
        let manifest: ExtensionManifest = serde_json::from_slice(&manifest_raw).map_err(|e| {
            Box::new(PluginAdmissionOutcome::admission_denied(
                "PLUGIN_MANIFEST_CORRUPT",
                format!("corrupt or invalid manifest.json: {e}"),
                "Restore a clean verified plugin via `decapod plugin restore`.",
            ))
        })?;
        if manifest.extension_id != selection.plugin_id
            || manifest.version != selection.version
            || manifest.target != selection.target
            || manifest.carrier != selection.carrier
        {
            return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                "PLUGIN_MANIFEST_SELECTION_MISMATCH",
                "installed manifest identity, target, or carrier does not match requested plugin selection",
                "Restore the exact plugin via `decapod plugin restore`.",
            )));
        }

        // 6. Read artifact bytes ONCE from the verified regular file handle (bounded size).
        let canonical_artifact_path = fs::canonicalize(&artifact_path).map_err(|e| {
            Box::new(PluginAdmissionOutcome::admission_denied(
                "PLUGIN_CANONICALIZE_FAILED",
                format!("failed canonicalizing plugin artifact: {e}"),
                "Restore a clean verified plugin via `decapod plugin restore`.",
            ))
        })?;
        let file = fs::File::open(&canonical_artifact_path).map_err(|e| {
            Box::new(PluginAdmissionOutcome::admission_unavailable(
                "PLUGIN_ARTIFACT_READ_FAILED",
                format!("failed opening installed plugin artifact: {e}"),
                "Restore the plugin via `decapod plugin restore`.",
            ))
        })?;
        let mut artifact_bytes = Vec::new();
        let limit = (MAX_AUTHORIZED_PLUGIN_ARTIFACT_BYTES as u64).saturating_add(1);
        file.take(limit)
            .read_to_end(&mut artifact_bytes)
            .map_err(|e| {
                Box::new(PluginAdmissionOutcome::admission_unavailable(
                    "PLUGIN_ARTIFACT_READ_FAILED",
                    format!("failed reading installed plugin artifact: {e}"),
                    "Restore the plugin via `decapod plugin restore`.",
                ))
            })?;
        if artifact_bytes.len() > MAX_AUTHORIZED_PLUGIN_ARTIFACT_BYTES {
            return Err(Box::new(PluginAdmissionOutcome::admission_denied(
                "PLUGIN_ARTIFACT_TOO_LARGE",
                "installed plugin artifact exceeds hard host byte ceiling",
                "Restore a bounded compatible release via `decapod plugin restore`.",
            )));
        }
        if policy.require_compiled_binary_format {
            verify_compiled_artifact_format(
                &manifest,
                selection.carrier,
                &selection.target,
                &artifact_bytes,
                &policy.supported_host_api,
            )?;
        }

        let artifact_sha256 = sha256_hex_lower(&artifact_bytes);
        Ok(ResolvedInstalledArtifact {
            record,
            manifest,
            artifact_bytes,
            artifact_sha256,
            canonical_artifact_path,
        })
    }
}

fn normalize_for_boundary_check(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    // Canonicalize the deepest existing ancestor so symlinks like `/var` -> `/private/var`
    // on macOS align consistently even before `store_root` is created on disk.
    let mut suffix = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        } else {
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent;
    }
    let mut base = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
    for part in suffix.into_iter().rev() {
        base.push(part);
    }
    base
}

/// Verify that an [`ExtensionExecutionReceipt`] carries intact, non-readiness
/// Marketplace admission provenance. Ordinary project commands can never produce
/// a receipt passing this check.
pub fn verify_verified_plugin_receipt(
    receipt: &ExtensionExecutionReceipt,
) -> Result<&PluginAdmissionProvenance, Box<PluginAdmissionOutcome>> {
    if receipt.grants_readiness {
        return Err(Box::new(PluginAdmissionOutcome::admission_denied(
            "READINESS_ESCALATION_DENIED",
            "extension execution receipt cannot grant readiness",
            "Reject receipts claiming readiness authority.",
        )));
    }
    if receipt.receipt_digest != receipt.compute_digest() {
        return Err(Box::new(PluginAdmissionOutcome::admission_denied(
            "PLUGIN_RECEIPT_DIGEST_MISMATCH",
            "extension execution receipt digest does not match canonical contents",
            "Reject altered or forged plugin receipts.",
        )));
    }
    let Some(ref provenance) = receipt.admission_provenance else {
        return Err(Box::new(PluginAdmissionOutcome::admission_denied(
            "PLUGIN_PROVENANCE_MISSING",
            "execution receipt lacks Decapod Marketplace admission provenance",
            "Execute the plugin through Decapod Marketplace admission before trusting its identity.",
        )));
    };
    provenance.verify_integrity()?;
    if provenance.plugin_id != receipt.extension_id || provenance.carrier != receipt.carrier {
        return Err(Box::new(PluginAdmissionOutcome::admission_denied(
            "PLUGIN_PROVENANCE_IDENTITY_MISMATCH",
            "admission provenance plugin_id or carrier does not match execution receipt",
            "Reject mismatched plugin provenance receipts.",
        )));
    }
    Ok(provenance)
}

/// Assert that an ordinary project command output payload cannot claim a
/// verified Decapod Marketplace plugin identity (even if the command's stdout
/// prints forged JSON mimicking an extension receipt).
pub fn verify_ordinary_command_non_plugin_identity(
    command_payload: &serde_json::Value,
) -> Result<(), Box<PluginAdmissionOutcome>> {
    let verified_flag = command_payload
        .get("verified_plugin_identity")
        .and_then(serde_json::Value::as_bool);
    let origin = command_payload
        .get("execution_origin")
        .and_then(serde_json::Value::as_str);
    let has_provenance = command_payload
        .get("admitted_plugin_provenance")
        .is_some_and(|v| !v.is_null());

    if verified_flag != Some(false)
        || origin != Some(ORDINARY_COMMAND_EXECUTION_ORIGIN)
        || has_provenance
    {
        return Err(Box::new(PluginAdmissionOutcome::admission_denied(
            "ORDINARY_COMMAND_PLUGIN_IMPERSONATION_DENIED",
            "ordinary project commands cannot claim a verified Decapod Marketplace plugin identity",
            "Execute verified plugins strictly through LocalExtensionSidecarRunner and AuthorizedPluginStore.",
        )));
    }
    Ok(())
}
