//! Governed tool definitions and confined execution helpers for Pincher's
//! autonomous multi-turn agent loop.

use crate::governed_run::CancellationToken;
use crate::host_contract::{
    RequestMode, ToolWorkScope, deserialize_non_readiness_flag, normalize_tool_scope_path,
    redact_secrets, tool_scope_paths_overlap,
};
use crate::kernel_adapter::{
    ALLOWED_SUBPROCESS_ENV_VARS, SCRUBBED_SECRET_ENV_VARS, collect_bounded_files,
};
use crate::plugin_admission::{
    AuthorizedPluginStore, DEFAULT_PLUGIN_HOST_API, MarketplaceAdmissionAuthority,
    MarketplaceAdmissionProof, MarketplaceAdmissionRequest, MarketplaceOperation,
    ORDINARY_COMMAND_EXECUTION_ORIGIN, PluginAdmissionOutcome, PluginAdmissionProvenance,
    PluginSelection, ResolvedInstalledArtifact, WASM_COMPONENT_TARGET_TRIPLE,
    current_native_target_triple, decode_hex, is_valid_sha256_hex_lower, sha256_hex_lower,
};
use crate::provider::{ModelToolCall, ToolDefinition};
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use decapod_kernel::core::{
    confinement_assurance::RequiredSandboxLevel, crypto_agility::CryptoAgilityDescriptor,
    extension_sdk as decapod_ext_sdk,
};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

pub const MAX_READ_BYTES: usize = 64 * 1024;
pub const MAX_COMMAND_OUTPUT_BYTES: usize = 32 * 1024;
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 60;
pub const TOOL_GUARD_AUDIT_SCHEMA_VERSION: &str = "decapod.tool-guard-audit.v1";

/// Maximum bounded concurrent tool invocations dispatched within one disjoint wave (#48).
pub const MAX_CONCURRENT_TOOL_CALLS: usize = 8;

/// Governance tools that MUST remain discoverable under bounded context budgets (#48).
pub const REQUIRED_GOVERNANCE_TOOLS: &[&str] = &[
    "validate_and_commit",
    "review_spec",
    "request_human_decision",
];

// ---------------------------------------------------------------------------
// Repo-declared egress & PII/secret tool execution guards (#42)
// ---------------------------------------------------------------------------

/// Repository-declared network egress policy mode (`[data_governance]`, #42).
/// Defaults fail-closed to [`EgressPolicyMode::DenyByDefault`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EgressPolicyMode {
    #[default]
    DenyByDefault,
    AllowlistOnly,
    UnrestrictedOptIn,
}

/// Action taken when sensitive PII/PCI/PHI/secret data is detected at a tool boundary (#42).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PiiPolicyMode {
    Block,
    Redact,
    AuditOnly,
}

/// Sensitivity classification for deterministic tool-boundary data guards (#42).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitivityClass {
    Pii,
    Phi,
    Pci,
    Secret,
}

impl SensitivityClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pii => "pii",
            Self::Phi => "phi",
            Self::Pci => "pci",
            Self::Secret => "secret",
        }
    }

    pub fn redaction_label(self) -> &'static str {
        match self {
            Self::Pii => "[REDACTED:PII]",
            Self::Phi => "[REDACTED:PHI]",
            Self::Pci => "[REDACTED:PCI]",
            Self::Secret => "[REDACTED:SECRET]",
        }
    }

    fn parse(raw: &str) -> std::result::Result<Self, DataGovernancePolicyError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pii" => Ok(Self::Pii),
            "phi" => Ok(Self::Phi),
            "pci" => Ok(Self::Pci),
            "secret" | "secrets" | "credential" | "credentials" => Ok(Self::Secret),
            other => Err(DataGovernancePolicyError::InvalidMode {
                field: "blocked_sensitivity_classes".to_string(),
                value: other.to_string(),
            }),
        }
    }
}

/// Typed fail-closed error when loading or validating repo-declared `[data_governance]` policy (#42).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DataGovernancePolicyError {
    #[error("DATA_GOVERNANCE_MALFORMED_CONFIG: {path}: {reason}")]
    MalformedConfig { path: String, reason: String },
    #[error("DATA_GOVERNANCE_INVALID_CIDR: `{raw}` ({reason})")]
    InvalidCidr { raw: String, reason: String },
    #[error("DATA_GOVERNANCE_INVALID_SCHEME: `{raw}` ({reason})")]
    InvalidScheme { raw: String, reason: String },
    #[error("DATA_GOVERNANCE_INVALID_HOST: `{raw}` ({reason})")]
    InvalidHost { raw: String, reason: String },
    #[error("DATA_GOVERNANCE_INVALID_MODE: unsupported `{field}` value `{value}`")]
    InvalidMode { field: String, value: String },
}

/// Exact IPv4 / IPv6 CIDR range parsed fail-closed without floating-point or unsafe code (#42).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CidrRange {
    pub raw: String,
    pub network: IpAddr,
    pub prefix_len: u8,
}

impl CidrRange {
    pub fn parse(raw: &str) -> std::result::Result<Self, DataGovernancePolicyError> {
        let trimmed = raw.trim();
        let Some((addr_str, prefix_str)) = trimmed.split_once('/') else {
            return Err(DataGovernancePolicyError::InvalidCidr {
                raw: trimmed.to_string(),
                reason: "expected `<ip>/<prefix_len>`".to_string(),
            });
        };
        if prefix_str.contains('/') {
            return Err(DataGovernancePolicyError::InvalidCidr {
                raw: trimmed.to_string(),
                reason: "multiple `/` separators in CIDR".to_string(),
            });
        }
        let addr: IpAddr =
            addr_str
                .parse()
                .map_err(|_| DataGovernancePolicyError::InvalidCidr {
                    raw: trimmed.to_string(),
                    reason: "invalid IPv4/IPv6 address".to_string(),
                })?;
        let prefix_len: u8 =
            prefix_str
                .parse()
                .map_err(|_| DataGovernancePolicyError::InvalidCidr {
                    raw: trimmed.to_string(),
                    reason: "invalid prefix length integer".to_string(),
                })?;
        let network = match addr {
            IpAddr::V4(v4) => {
                if prefix_len > 32 {
                    return Err(DataGovernancePolicyError::InvalidCidr {
                        raw: trimmed.to_string(),
                        reason: "IPv4 prefix_len must be <= 32".to_string(),
                    });
                }
                let mask = ipv4_prefix_mask(prefix_len);
                IpAddr::V4(Ipv4Addr::from(u32::from(v4) & mask))
            }
            IpAddr::V6(v6) => {
                if prefix_len > 128 {
                    return Err(DataGovernancePolicyError::InvalidCidr {
                        raw: trimmed.to_string(),
                        reason: "IPv6 prefix_len must be <= 128".to_string(),
                    });
                }
                let mask = ipv6_prefix_mask(prefix_len);
                IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask))
            }
        };
        Ok(Self {
            raw: format!("{network}/{prefix_len}"),
            network,
            prefix_len,
        })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip) {
            (IpAddr::V4(net), IpAddr::V4(candidate)) => {
                let mask = ipv4_prefix_mask(self.prefix_len);
                (u32::from(candidate) & mask) == u32::from(net)
            }
            (IpAddr::V6(net), IpAddr::V6(candidate)) => {
                let mask = ipv6_prefix_mask(self.prefix_len);
                (u128::from(candidate) & mask) == u128::from(net)
            }
            _ => false,
        }
    }
}

fn ipv4_prefix_mask(prefix_len: u8) -> u32 {
    if prefix_len == 0 {
        0
    } else if prefix_len >= 32 {
        u32::MAX
    } else {
        u32::MAX << (32 - u32::from(prefix_len))
    }
}

fn ipv6_prefix_mask(prefix_len: u8) -> u128 {
    if prefix_len == 0 {
        0
    } else if prefix_len >= 128 {
        u128::MAX
    } else {
        u128::MAX << (128 - u32::from(prefix_len))
    }
}

fn default_allowed_schemes() -> Vec<String> {
    vec!["https".to_string()]
}

fn default_pii_input_mode() -> PiiPolicyMode {
    PiiPolicyMode::Block
}

fn default_pii_output_mode() -> PiiPolicyMode {
    PiiPolicyMode::Redact
}

fn default_true_flag() -> bool {
    true
}

fn default_sensitivity_classes() -> Vec<SensitivityClass> {
    vec![
        SensitivityClass::Pii,
        SensitivityClass::Phi,
        SensitivityClass::Pci,
        SensitivityClass::Secret,
    ]
}

/// Declarative repository data-governance & tool-egress policy loaded from
/// `.decapod/config.toml` (`[data_governance]`) and optional `.decapod/data-catalog.toml` (#42).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataGovernancePolicy {
    #[serde(default)]
    pub egress_mode: EgressPolicyMode,
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
    #[serde(default)]
    pub allowed_cidrs: Vec<CidrRange>,
    #[serde(default = "default_allowed_schemes")]
    pub allowed_schemes: Vec<String>,
    #[serde(default = "default_pii_input_mode")]
    pub pii_input_mode: PiiPolicyMode,
    #[serde(default = "default_pii_output_mode")]
    pub pii_output_mode: PiiPolicyMode,
    #[serde(default = "default_true_flag")]
    pub detect_pii: bool,
    #[serde(default = "default_true_flag")]
    pub detect_secrets: bool,
    #[serde(default = "default_sensitivity_classes")]
    pub blocked_sensitivity_classes: Vec<SensitivityClass>,
    #[serde(default)]
    pub declared_in_repo: bool,
}

impl Default for DataGovernancePolicy {
    fn default() -> Self {
        Self {
            egress_mode: EgressPolicyMode::DenyByDefault,
            allowed_hosts: Vec::new(),
            allowed_cidrs: Vec::new(),
            allowed_schemes: default_allowed_schemes(),
            pii_input_mode: default_pii_input_mode(),
            pii_output_mode: default_pii_output_mode(),
            detect_pii: true,
            detect_secrets: true,
            blocked_sensitivity_classes: default_sensitivity_classes(),
            declared_in_repo: false,
        }
    }
}

impl DataGovernancePolicy {
    /// Load and validate repository-declared `[data_governance]` policy from
    /// `<repo_root>/.decapod/config.toml` and optional `<repo_root>/.decapod/data-catalog.toml`.
    /// Fails closed on malformed TOML, invalid CIDRs, invalid schemes, invalid hosts, or unknown modes.
    pub fn load_from_repo(
        repo_root: &Path,
    ) -> std::result::Result<Self, DataGovernancePolicyError> {
        let cfg_path = repo_root.join(".decapod").join("config.toml");
        let catalog_path = repo_root.join(".decapod").join("data-catalog.toml");

        let cfg_raw = if cfg_path.is_file() {
            Some(fs::read_to_string(&cfg_path).map_err(|e| {
                DataGovernancePolicyError::MalformedConfig {
                    path: cfg_path.display().to_string(),
                    reason: e.to_string(),
                }
            })?)
        } else {
            None
        };

        let catalog_raw = if catalog_path.is_file() {
            Some(fs::read_to_string(&catalog_path).map_err(|e| {
                DataGovernancePolicyError::MalformedConfig {
                    path: catalog_path.display().to_string(),
                    reason: e.to_string(),
                }
            })?)
        } else {
            None
        };

        Self::from_toml_sources(
            cfg_raw.as_deref(),
            &cfg_path.display().to_string(),
            catalog_raw.as_deref(),
            &catalog_path.display().to_string(),
        )
    }

    /// Parse `[data_governance]` from raw TOML strings for unit testing and offline evaluation.
    pub fn from_toml_str(
        config_toml: &str,
        data_catalog_toml: Option<&str>,
    ) -> std::result::Result<Self, DataGovernancePolicyError> {
        Self::from_toml_sources(
            Some(config_toml),
            ".decapod/config.toml",
            data_catalog_toml,
            ".decapod/data-catalog.toml",
        )
    }

    fn from_toml_sources(
        config_toml: Option<&str>,
        config_path: &str,
        catalog_toml: Option<&str>,
        catalog_path: &str,
    ) -> std::result::Result<Self, DataGovernancePolicyError> {
        let mut policy = Self::default();

        if let Some(raw_cfg) = config_toml {
            let parsed: toml::Value = raw_cfg.parse().map_err(|e: toml::de::Error| {
                DataGovernancePolicyError::MalformedConfig {
                    path: config_path.to_string(),
                    reason: e.to_string(),
                }
            })?;
            if let Some(dg_val) = parsed.get("data_governance") {
                let table = dg_val.as_table().ok_or_else(|| {
                    DataGovernancePolicyError::MalformedConfig {
                        path: config_path.to_string(),
                        reason: "[data_governance] must be a TOML table".to_string(),
                    }
                })?;
                policy.declared_in_repo = true;
                apply_data_governance_table(&mut policy, table, config_path)?;
            }
        }

        if let Some(raw_cat) = catalog_toml {
            let parsed: toml::Value = raw_cat.parse().map_err(|e: toml::de::Error| {
                DataGovernancePolicyError::MalformedConfig {
                    path: catalog_path.to_string(),
                    reason: e.to_string(),
                }
            })?;
            let table = parsed
                .get("data_governance")
                .and_then(|v| v.as_table())
                .or_else(|| parsed.as_table())
                .ok_or_else(|| DataGovernancePolicyError::MalformedConfig {
                    path: catalog_path.to_string(),
                    reason: "data-catalog.toml root must be a TOML table".to_string(),
                })?;
            policy.declared_in_repo = true;
            apply_data_governance_table(&mut policy, table, catalog_path)?;
        }

        policy.normalize_and_validate()?;
        Ok(policy)
    }

    /// Validate all declared hosts, CIDRs, and schemes fail-closed and sort deterministically.
    pub fn normalize_and_validate(&mut self) -> std::result::Result<(), DataGovernancePolicyError> {
        let mut normalized_schemes = Vec::with_capacity(self.allowed_schemes.len());
        for raw_scheme in &self.allowed_schemes {
            let s = raw_scheme.trim().to_ascii_lowercase();
            if s.is_empty()
                || !s.as_bytes()[0].is_ascii_alphabetic()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
            {
                return Err(DataGovernancePolicyError::InvalidScheme {
                    raw: raw_scheme.clone(),
                    reason: "scheme must match RFC 3986 syntax (e.g. `https`)".to_string(),
                });
            }
            normalized_schemes.push(s);
        }
        normalized_schemes.sort();
        normalized_schemes.dedup();
        self.allowed_schemes = normalized_schemes;

        let mut normalized_hosts = Vec::with_capacity(self.allowed_hosts.len());
        for raw_host in &self.allowed_hosts {
            let h = raw_host.trim().trim_end_matches('.').to_ascii_lowercase();
            if h.is_empty()
                || h == "*"
                || h == "*."
                || h.contains("://")
                || h.contains('/')
                || h.contains('@')
                || h.chars().any(char::is_whitespace)
            {
                return Err(DataGovernancePolicyError::InvalidHost {
                    raw: raw_host.clone(),
                    reason: "host must be a hostname, IP literal, or `*.domain.tld` wildcard"
                        .to_string(),
                });
            }
            if let Some(suffix) = h.strip_prefix("*.") {
                if suffix.is_empty() || suffix.contains('*') || !suffix.contains('.') {
                    return Err(DataGovernancePolicyError::InvalidHost {
                        raw: raw_host.clone(),
                        reason: "wildcard host must specify a concrete domain (`*.example.com`)"
                            .to_string(),
                    });
                }
            } else if h.contains('*') {
                return Err(DataGovernancePolicyError::InvalidHost {
                    raw: raw_host.clone(),
                    reason: "wildcards are only permitted as a leading `*.` subdomain prefix"
                        .to_string(),
                });
            }
            normalized_hosts.push(h);
        }
        normalized_hosts.sort();
        normalized_hosts.dedup();
        self.allowed_hosts = normalized_hosts;

        self.allowed_cidrs.sort_by(|a, b| a.raw.cmp(&b.raw));
        self.allowed_cidrs.dedup();

        self.blocked_sensitivity_classes.sort();
        self.blocked_sensitivity_classes.dedup();
        Ok(())
    }

    /// Deterministic SHA-256 digest of the effective policy bound into every [`ToolGuardAuditReceipt`].
    pub fn policy_digest(&self) -> String {
        let canonical = serde_json::json!({
            "egress_mode": self.egress_mode,
            "allowed_hosts": &self.allowed_hosts,
            "allowed_cidrs": self.allowed_cidrs.iter().map(|c| &c.raw).collect::<Vec<_>>(),
            "allowed_schemes": &self.allowed_schemes,
            "pii_input_mode": self.pii_input_mode,
            "pii_output_mode": self.pii_output_mode,
            "detect_pii": self.detect_pii,
            "detect_secrets": self.detect_secrets,
            "blocked_sensitivity_classes": &self.blocked_sensitivity_classes,
            "declared_in_repo": self.declared_in_repo,
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }

    pub fn class_enabled(&self, class: SensitivityClass) -> bool {
        match class {
            SensitivityClass::Secret => self.detect_secrets,
            SensitivityClass::Pii | SensitivityClass::Phi | SensitivityClass::Pci => {
                self.detect_pii
            }
        }
    }
}

fn parse_egress_mode(
    raw: &str,
) -> std::result::Result<EgressPolicyMode, DataGovernancePolicyError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "deny_by_default" | "deny-by-default" | "deny" => Ok(EgressPolicyMode::DenyByDefault),
        "allowlist_only" | "allowlist-only" | "allowlist" => Ok(EgressPolicyMode::AllowlistOnly),
        "unrestricted_opt_in" | "unrestricted-opt-in" => Ok(EgressPolicyMode::UnrestrictedOptIn),
        other => Err(DataGovernancePolicyError::InvalidMode {
            field: "egress_mode".to_string(),
            value: other.to_string(),
        }),
    }
}

fn parse_pii_mode(
    field: &str,
    raw: &str,
) -> std::result::Result<PiiPolicyMode, DataGovernancePolicyError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "block" | "deny" => Ok(PiiPolicyMode::Block),
        "redact" => Ok(PiiPolicyMode::Redact),
        "audit_only" | "audit-only" | "audit" => Ok(PiiPolicyMode::AuditOnly),
        other => Err(DataGovernancePolicyError::InvalidMode {
            field: field.to_string(),
            value: other.to_string(),
        }),
    }
}

fn read_toml_string_list(
    table: &toml::map::Map<String, toml::Value>,
    key: &str,
    path: &str,
) -> std::result::Result<Option<Vec<String>>, DataGovernancePolicyError> {
    let Some(val) = table.get(key) else {
        return Ok(None);
    };
    let arr = val
        .as_array()
        .ok_or_else(|| DataGovernancePolicyError::MalformedConfig {
            path: path.to_string(),
            reason: format!("`{key}` must be an array of strings"),
        })?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| DataGovernancePolicyError::MalformedConfig {
                path: path.to_string(),
                reason: format!("every element of `{key}` must be a string"),
            })?;
        out.push(s.to_string());
    }
    Ok(Some(out))
}

fn apply_data_governance_table(
    policy: &mut DataGovernancePolicy,
    table: &toml::map::Map<String, toml::Value>,
    path: &str,
) -> std::result::Result<(), DataGovernancePolicyError> {
    if let Some(val) = table.get("egress_mode") {
        let s = val
            .as_str()
            .ok_or_else(|| DataGovernancePolicyError::MalformedConfig {
                path: path.to_string(),
                reason: "`egress_mode` must be a string".to_string(),
            })?;
        policy.egress_mode = parse_egress_mode(s)?;
    }

    if let Some(hosts) = read_toml_string_list(table, "allowed_hosts", path)? {
        policy.allowed_hosts.extend(hosts);
    }
    if let Some(hosts) = read_toml_string_list(table, "egress_allowlist", path)? {
        policy.allowed_hosts.extend(hosts);
    }

    for cidr_key in ["allowed_cidrs", "egress_cidrs"] {
        if let Some(raw_cidrs) = read_toml_string_list(table, cidr_key, path)? {
            for raw in raw_cidrs {
                policy.allowed_cidrs.push(CidrRange::parse(&raw)?);
            }
        }
    }

    for scheme_key in ["allowed_schemes", "egress_schemes"] {
        if let Some(schemes) = read_toml_string_list(table, scheme_key, path)? {
            policy.allowed_schemes = schemes;
        }
    }

    if let Some(val) = table.get("pii_mode") {
        let s = val
            .as_str()
            .ok_or_else(|| DataGovernancePolicyError::MalformedConfig {
                path: path.to_string(),
                reason: "`pii_mode` must be a string".to_string(),
            })?;
        let mode = parse_pii_mode("pii_mode", s)?;
        policy.pii_input_mode = mode;
        policy.pii_output_mode = mode;
    }

    if let Some(val) = table.get("pii_input_mode") {
        let s = val
            .as_str()
            .ok_or_else(|| DataGovernancePolicyError::MalformedConfig {
                path: path.to_string(),
                reason: "`pii_input_mode` must be a string".to_string(),
            })?;
        policy.pii_input_mode = parse_pii_mode("pii_input_mode", s)?;
    }

    if let Some(val) = table.get("pii_output_mode") {
        let s = val
            .as_str()
            .ok_or_else(|| DataGovernancePolicyError::MalformedConfig {
                path: path.to_string(),
                reason: "`pii_output_mode` must be a string".to_string(),
            })?;
        policy.pii_output_mode = parse_pii_mode("pii_output_mode", s)?;
    }

    if let Some(val) = table.get("detect_pii") {
        policy.detect_pii =
            val.as_bool()
                .ok_or_else(|| DataGovernancePolicyError::MalformedConfig {
                    path: path.to_string(),
                    reason: "`detect_pii` must be a boolean".to_string(),
                })?;
    }

    if let Some(val) = table.get("detect_secrets") {
        policy.detect_secrets =
            val.as_bool()
                .ok_or_else(|| DataGovernancePolicyError::MalformedConfig {
                    path: path.to_string(),
                    reason: "`detect_secrets` must be a boolean".to_string(),
                })?;
    }

    if let Some(classes) = read_toml_string_list(table, "blocked_sensitivity_classes", path)? {
        let mut parsed_classes = Vec::with_capacity(classes.len());
        for raw in classes {
            parsed_classes.push(SensitivityClass::parse(&raw)?);
        }
        policy.blocked_sensitivity_classes = parsed_classes;
    }

    Ok(())
}

/// Non-secret finding record emitted inside [`ToolGuardAuditReceipt`] (#42).
/// NEVER stores raw matched secrets or PII bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataGuardFinding {
    pub class: SensitivityClass,
    pub kind: String,
    pub redaction_label: String,
    pub match_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGuardKind {
    Egress,
    PiiSecretInput,
    PiiSecretOutput,
    PolicyLoad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGuardDecision {
    Allow,
    Deny,
    Redact,
}

fn default_tool_guard_audit_schema_version() -> String {
    TOOL_GUARD_AUDIT_SCHEMA_VERSION.to_string()
}

/// Deterministic audit receipt emitted for EVERY allow, deny, or redact decision
/// made by repo-declared egress and PII/secret tool execution guards (#42).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolGuardAuditReceipt {
    #[serde(default = "default_tool_guard_audit_schema_version")]
    pub schema_version: String,
    pub audit_id: String,
    pub tool: String,
    pub tool_call_id: String,
    pub guard_kind: ToolGuardKind,
    pub decision: ToolGuardDecision,
    pub code: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<DataGuardFinding>,
    pub policy_digest: String,
    pub receipt_digest: String,
    pub evaluated_at: DateTime<Utc>,
}

impl ToolGuardAuditReceipt {
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "audit_id": &self.audit_id,
            "tool": &self.tool,
            "tool_call_id": &self.tool_call_id,
            "guard_kind": self.guard_kind,
            "decision": self.decision,
            "code": &self.code,
            "reason": &self.reason,
            "target": &self.target,
            "findings": &self.findings,
            "policy_digest": &self.policy_digest,
            "evaluated_at": self.evaluated_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tool: impl Into<String>,
        tool_call_id: impl Into<String>,
        guard_kind: ToolGuardKind,
        decision: ToolGuardDecision,
        code: impl Into<String>,
        reason: impl Into<String>,
        target: Option<String>,
        findings: Vec<DataGuardFinding>,
        policy_digest: impl Into<String>,
    ) -> Self {
        let mut receipt = Self {
            schema_version: TOOL_GUARD_AUDIT_SCHEMA_VERSION.to_string(),
            audit_id: format!("tga_{}", ulid::Ulid::new().to_string().to_lowercase()),
            tool: tool.into(),
            tool_call_id: tool_call_id.into(),
            guard_kind,
            decision,
            code: code.into(),
            reason: redact_secrets(&reason.into()),
            target: target.map(|t| redact_secrets(&t)),
            findings,
            policy_digest: policy_digest.into(),
            receipt_digest: String::new(),
            evaluated_at: Utc::now(),
        };
        receipt.receipt_digest = receipt.compute_digest();
        receipt
    }
}

/// Result of deterministic PII/PCI/PHI/secret scanning and redaction (#42).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensitiveScanResult {
    pub findings: Vec<DataGuardFinding>,
    pub redacted_text: String,
}

#[derive(Debug, Clone)]
struct DetectedSpan {
    start: usize,
    end: usize,
    class: SensitivityClass,
    kind: &'static str,
    redaction_label: &'static str,
}

/// Exact Luhn checksum verification for 13..=19 digit PCI PAN detection (#42).
pub fn passes_luhn_check(digits: &str) -> bool {
    let bytes = digits.as_bytes();
    if bytes.len() < 13 || bytes.len() > 19 || !bytes.iter().all(u8::is_ascii_digit) {
        return false;
    }
    if bytes.iter().all(|&b| b == bytes[0]) {
        return false;
    }
    let mut sum: u32 = 0;
    let mut double = false;
    for &b in bytes.iter().rev() {
        let mut d = u32::from(b - b'0');
        if double {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn is_word_boundary_after(bytes: &[u8], end: usize) -> bool {
    if end >= bytes.len() {
        return true;
    }
    let next = bytes[end];
    !(next.is_ascii_alphanumeric() || next == b'_')
}

fn is_secret_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

fn detect_pem_private_keys(input: &str, out: &mut Vec<DetectedSpan>) {
    let mut search_from = 0usize;
    while let Some(rel) = input[search_from..].find("-----BEGIN ") {
        let start = search_from + rel;
        let rest = &input[start..];
        let Some(header_end_rel) = rest.find("-----") else {
            break;
        };
        let after_begin = &rest[header_end_rel + 5..];
        let Some(second_dashes_rel) = after_begin.find("-----") else {
            break;
        };
        let header_inner = &after_begin[..second_dashes_rel];
        let header_total_end = start + header_end_rel + 5 + second_dashes_rel + 5;
        if header_inner.contains("PRIVATE KEY") {
            let end = if let Some(end_marker) = input[header_total_end..].find("-----END ") {
                let marker_pos = header_total_end + end_marker;
                if let Some(tail_dashes) = input[marker_pos + 9..].find("-----") {
                    marker_pos + 9 + tail_dashes + 5
                } else {
                    input.len()
                }
            } else {
                input[header_total_end..]
                    .find('\n')
                    .map(|n| header_total_end + n)
                    .unwrap_or(input.len())
            };
            out.push(DetectedSpan {
                start,
                end,
                class: SensitivityClass::Secret,
                kind: "secret_private_key",
                redaction_label: SensitivityClass::Secret.redaction_label(),
            });
            search_from = end;
        } else {
            search_from = header_total_end;
        }
    }
}

fn detect_bearer_tokens(input: &str, out: &mut Vec<DetectedSpan>) {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i + 7 < bytes.len() {
        if is_word_boundary_before(bytes, i) && bytes[i..i + 7].eq_ignore_ascii_case(b"bearer ") {
            let tok_start = i + 7;
            let mut tok_end = tok_start;
            while tok_end < bytes.len() && is_secret_token_char(bytes[tok_end]) {
                tok_end += 1;
            }
            let tok = &input[tok_start..tok_end];
            if tok.len() >= 12 && !tok.starts_with("[REDACTED") {
                out.push(DetectedSpan {
                    start: tok_start,
                    end: tok_end,
                    class: SensitivityClass::Secret,
                    kind: "secret_bearer_token",
                    redaction_label: SensitivityClass::Secret.redaction_label(),
                });
                i = tok_end;
                continue;
            }
        }
        i += 1;
    }
}

#[test]
fn tool_scan_preserves_multilingual_text_around_ascii_spans() {
    let policy = DataGovernancePolicy::default();
    let text = "Café — 東京 🦀";
    let clean = scan_and_redact_sensitive_data(text, &policy);
    assert_eq!(clean.redacted_text, text);
    assert!(clean.findings.is_empty());

    let sample = ["sk", "proj", "ExampleOnly"].join("-");
    let mixed = scan_and_redact_sensitive_data(&format!("{text} {sample} ✓"), &policy);
    assert_eq!(mixed.redacted_text, format!("{text} [REDACTED:SECRET] ✓"));
    assert_eq!(mixed.findings.len(), 1);
}

fn detect_prefixed_secrets(input: &str, out: &mut Vec<DetectedSpan>) {
    let prefixes: &[(&str, usize, &'static str)] = &[
        ("sk-proj-", 8, "secret_api_key"),
        ("sk-ant-", 8, "secret_api_key"),
        ("sk-or-v1-", 8, "secret_api_key"),
        ("nvapi-", 8, "secret_api_key"),
        ("github_pat_", 8, "secret_github_token"),
        ("ghp_", 8, "secret_github_token"),
        ("gho_", 8, "secret_github_token"),
        ("ghu_", 8, "secret_github_token"),
        ("ghs_", 8, "secret_github_token"),
        ("ghr_", 8, "secret_github_token"),
        ("xoxb-", 8, "secret_slack_token"),
        ("xoxp-", 8, "secret_slack_token"),
        ("xoxa-", 8, "secret_slack_token"),
        ("xoxr-", 8, "secret_slack_token"),
        ("decapod_sess_", 8, "secret_session_token"),
        ("sk-", 16, "secret_api_key"),
    ];
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_word_boundary_before(bytes, i) {
            i += 1;
            continue;
        }
        let mut matched = false;
        for &(prefix, min_suffix, kind) in prefixes {
            if bytes[i..].starts_with(prefix.as_bytes()) {
                let mut end = i + prefix.len();
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-'))
                {
                    end += 1;
                }
                if end - (i + prefix.len()) >= min_suffix {
                    out.push(DetectedSpan {
                        start: i,
                        end,
                        class: SensitivityClass::Secret,
                        kind,
                        redaction_label: SensitivityClass::Secret.redaction_label(),
                    });
                    i = end;
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            // AWS Access Key ID: `AKIA` + 16 uppercase alphanumeric chars on word boundaries.
            if bytes[i..].starts_with(b"AKIA") && i + 20 <= bytes.len() {
                let tail = &bytes[i + 4..i + 20];
                if tail
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                    && is_word_boundary_after(bytes, i + 20)
                {
                    out.push(DetectedSpan {
                        start: i,
                        end: i + 20,
                        class: SensitivityClass::Secret,
                        kind: "secret_aws_access_key",
                        redaction_label: SensitivityClass::Secret.redaction_label(),
                    });
                    i += 20;
                    continue;
                }
            }
            i += 1;
        }
    }
}

fn detect_pci_pans(input: &str, out: &mut Vec<DetectedSpan>) {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() || !is_word_boundary_before(bytes, i) {
            i += 1;
            continue;
        }
        let mut j = i;
        let mut digits = String::with_capacity(20);
        let mut last_was_sep = false;
        while j < bytes.len() && digits.len() <= 20 {
            let b = bytes[j];
            if b.is_ascii_digit() {
                digits.push(b as char);
                last_was_sep = false;
                j += 1;
            } else if (b == b'-' || b == b' ')
                && !last_was_sep
                && j + 1 < bytes.len()
                && bytes[j + 1].is_ascii_digit()
            {
                last_was_sep = true;
                j += 1;
            } else {
                break;
            }
        }
        if digits.len() >= 13
            && digits.len() <= 19
            && is_word_boundary_after(bytes, j)
            && passes_luhn_check(&digits)
        {
            out.push(DetectedSpan {
                start: i,
                end: j,
                class: SensitivityClass::Pci,
                kind: "pci_pan",
                redaction_label: SensitivityClass::Pci.redaction_label(),
            });
            i = j;
        } else {
            i = j.max(i + 1);
        }
    }
}

fn detect_us_ssns(input: &str, out: &mut Vec<DetectedSpan>) {
    let bytes = input.as_bytes();
    if bytes.len() < 11 {
        return;
    }
    let mut i = 0usize;
    while i + 11 <= bytes.len() {
        let s = &bytes[i..i + 11];
        if is_word_boundary_before(bytes, i)
            && is_word_boundary_after(bytes, i + 11)
            && s[0].is_ascii_digit()
            && s[1].is_ascii_digit()
            && s[2].is_ascii_digit()
            && s[3] == b'-'
            && s[4].is_ascii_digit()
            && s[5].is_ascii_digit()
            && s[6] == b'-'
            && s[7].is_ascii_digit()
            && s[8].is_ascii_digit()
            && s[9].is_ascii_digit()
            && s[10].is_ascii_digit()
        {
            let area: u16 = input[i..i + 3].parse().unwrap_or(0);
            let group: u16 = input[i + 4..i + 6].parse().unwrap_or(0);
            let serial: u16 = input[i + 7..i + 11].parse().unwrap_or(0);
            let valid_ssa = area != 0 && area != 666 && area < 900 && group != 0 && serial != 0;
            if valid_ssa {
                out.push(DetectedSpan {
                    start: i,
                    end: i + 11,
                    class: SensitivityClass::Pii,
                    kind: "pii_ssn",
                    redaction_label: SensitivityClass::Pii.redaction_label(),
                });
                i += 11;
                continue;
            }
        }
        i += 1;
    }
}

fn is_email_local_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_email_domain_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')
}

fn detect_emails(input: &str, out: &mut Vec<DetectedSpan>) {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'@' && i > 0 && i + 4 < bytes.len() {
            let mut start = i;
            while start > 0 && is_email_local_byte(bytes[start - 1]) {
                start -= 1;
            }
            let mut end = i + 1;
            while end < bytes.len() && is_email_domain_byte(bytes[end]) {
                end += 1;
            }
            // Trim trailing punctuation dots.
            while end > i + 1 && bytes[end - 1] == b'.' {
                end -= 1;
            }
            let preceded_by_scheme = start >= 2 && &bytes[start - 2..start] == b"//";
            let local = &input[start..i];
            let domain = &input[i + 1..end];
            let valid_local = !local.is_empty()
                && local.len() <= 64
                && !local.starts_with('.')
                && !local.ends_with('.')
                && !local.contains("..");
            let valid_domain = !domain.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.starts_with('-')
                && !domain.contains("..")
                && domain.rsplit('.').next().is_some_and(|tld| {
                    tld.len() >= 2
                        && tld.len() <= 24
                        && tld.bytes().all(|b| b.is_ascii_alphabetic())
                });
            if !preceded_by_scheme && valid_local && valid_domain {
                out.push(DetectedSpan {
                    start,
                    end,
                    class: SensitivityClass::Pii,
                    kind: "pii_email",
                    redaction_label: SensitivityClass::Pii.redaction_label(),
                });
                i = end;
                continue;
            }
        }
        i += 1;
    }
}

fn detect_formatted_phones(input: &str, out: &mut Vec<DetectedSpan>) {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i + 12 <= bytes.len() {
        // Pattern 1: `(NNN) NNN-NNNN`
        if bytes[i] == b'('
            && i + 14 <= bytes.len()
            && is_word_boundary_before(bytes, i)
            && is_word_boundary_after(bytes, i + 14)
            && bytes[i + 1..i + 4].iter().all(u8::is_ascii_digit)
            && bytes[i + 4] == b')'
            && bytes[i + 5] == b' '
            && bytes[i + 6..i + 9].iter().all(u8::is_ascii_digit)
            && bytes[i + 9] == b'-'
            && bytes[i + 10..i + 14].iter().all(u8::is_ascii_digit)
        {
            out.push(DetectedSpan {
                start: i,
                end: i + 14,
                class: SensitivityClass::Pii,
                kind: "pii_phone",
                redaction_label: SensitivityClass::Pii.redaction_label(),
            });
            i += 14;
            continue;
        }
        // Pattern 2: `+1-NNN-NNN-NNNN`
        if bytes[i] == b'+'
            && i + 15 <= bytes.len()
            && is_word_boundary_before(bytes, i)
            && is_word_boundary_after(bytes, i + 15)
            && bytes[i + 1] == b'1'
            && matches!(bytes[i + 2], b'-' | b' ')
            && bytes[i + 3..i + 6].iter().all(u8::is_ascii_digit)
            && matches!(bytes[i + 6], b'-' | b' ')
            && bytes[i + 7..i + 10].iter().all(u8::is_ascii_digit)
            && matches!(bytes[i + 10], b'-' | b' ')
            && bytes[i + 11..i + 15].iter().all(u8::is_ascii_digit)
        {
            out.push(DetectedSpan {
                start: i,
                end: i + 15,
                class: SensitivityClass::Pii,
                kind: "pii_phone",
                redaction_label: SensitivityClass::Pii.redaction_label(),
            });
            i += 15;
            continue;
        }
        i += 1;
    }
}

fn detect_phi_markers(input: &str, out: &mut Vec<DetectedSpan>) {
    let bytes = input.as_bytes();
    let prefixes: &[(&[u8], &'static str)] =
        &[(b"mrn", "phi_mrn"), (b"patient_id", "phi_patient_id")];
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_word_boundary_before(bytes, i) {
            i += 1;
            continue;
        }
        let mut matched = false;
        for &(prefix, kind) in prefixes {
            let plen = prefix.len();
            if i + plen + 2 <= bytes.len() && bytes[i..i + plen].eq_ignore_ascii_case(prefix) {
                let mut sep = i + plen;
                if !matches!(bytes[sep], b':' | b'=' | b'#' | b' ') {
                    continue;
                }
                while sep < bytes.len() && matches!(bytes[sep], b':' | b'=' | b'#' | b' ') {
                    sep += 1;
                }
                let val_start = sep;
                let mut val_end = val_start;
                while val_end < bytes.len()
                    && (bytes[val_end].is_ascii_alphanumeric() || bytes[val_end] == b'-')
                {
                    val_end += 1;
                }
                let val_len = val_end.saturating_sub(val_start);
                let has_digit = bytes[val_start..val_end].iter().any(u8::is_ascii_digit);
                if (6..=20).contains(&val_len)
                    && has_digit
                    && is_word_boundary_after(bytes, val_end)
                {
                    out.push(DetectedSpan {
                        start: i,
                        end: val_end,
                        class: SensitivityClass::Phi,
                        kind,
                        redaction_label: SensitivityClass::Phi.redaction_label(),
                    });
                    i = val_end;
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            i += 1;
        }
    }
}

/// Deterministically scan text for secrets, PCI PANs (Luhn-verified), PII (SSN/email/phone),
/// and PHI markers in linear time without regex dependencies (#42).
pub fn scan_and_redact_sensitive_data(
    input: &str,
    policy: &DataGovernancePolicy,
) -> SensitiveScanResult {
    let mut candidates = Vec::new();
    if policy.detect_secrets {
        detect_pem_private_keys(input, &mut candidates);
        detect_bearer_tokens(input, &mut candidates);
        detect_prefixed_secrets(input, &mut candidates);
    }
    if policy.detect_pii {
        detect_pci_pans(input, &mut candidates);
        detect_us_ssns(input, &mut candidates);
        detect_emails(input, &mut candidates);
        detect_formatted_phones(input, &mut candidates);
        detect_phi_markers(input, &mut candidates);
    }

    // Filter to enabled classes and resolve overlaps deterministically
    // (earliest start, then longest span wins).
    candidates.retain(|c| policy.class_enabled(c.class));
    candidates.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| b.end.cmp(&a.end)));

    let mut accepted: Vec<DetectedSpan> = Vec::new();
    let mut last_end = 0usize;
    for span in candidates {
        if span.start >= last_end && span.end > span.start && span.end <= input.len() {
            last_end = span.end;
            accepted.push(span);
        }
    }

    if accepted.is_empty() {
        return SensitiveScanResult {
            findings: Vec::new(),
            redacted_text: input.to_string(),
        };
    }

    let mut counts: BTreeMap<(SensitivityClass, &'static str, &'static str), usize> =
        BTreeMap::new();
    let mut redacted = String::with_capacity(input.len());
    let mut cursor = 0usize;
    for span in &accepted {
        redacted.push_str(&input[cursor..span.start]);
        redacted.push_str(span.redaction_label);
        cursor = span.end;
        *counts
            .entry((span.class, span.kind, span.redaction_label))
            .or_insert(0) += 1;
    }
    redacted.push_str(&input[cursor..]);

    let findings = counts
        .into_iter()
        .map(|((class, kind, label), match_count)| DataGuardFinding {
            class,
            kind: kind.to_string(),
            redaction_label: label.to_string(),
            match_count,
        })
        .collect();

    SensitiveScanResult {
        findings,
        redacted_text: redacted,
    }
}

/// Match a normalized hostname against repo-declared allowlist patterns (#42).
/// Supports exact matches and leading `*.domain.tld` subdomain wildcards
/// WITHOUT matching `evil-domain.tld` or bare `domain.tld`.
pub fn host_matches_allowlist(host: &str, allowed_hosts: &[String]) -> bool {
    let norm_host = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if norm_host.is_empty() {
        return false;
    }
    for pattern in allowed_hosts {
        let p = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
        if p.is_empty() || p == "*" {
            continue;
        }
        if let Some(suffix) = p.strip_prefix("*.") {
            // Must be a strict subdomain (`sub.domain.tld`), NEVER `evil-domain.tld`.
            if norm_host.len() > suffix.len() + 1
                && norm_host.ends_with(suffix)
                && norm_host.as_bytes()[norm_host.len() - suffix.len() - 1] == b'.'
            {
                return true;
            }
        } else if norm_host == p {
            return true;
        }
    }
    false
}

/// Parsed network egress target sanitized for audit receipts (NO query params or credentials).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressTarget {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
    pub has_userinfo: bool,
    pub sanitized_target: String,
}

fn parse_egress_url(raw: &str) -> Option<EgressTarget> {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '(' | ')' | '[' | ']' | ',' | ';'));
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = scheme_raw.trim().to_ascii_lowercase();
    if scheme.is_empty()
        || !scheme.as_bytes()[0].is_ascii_alphabetic()
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let has_userinfo = authority.contains('@');
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(after_open) = host_port.strip_prefix('[') {
        let close_idx = after_open.find(']')?;
        let ipv6_host = after_open[..close_idx].to_ascii_lowercase();
        let port = after_open[close_idx + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok());
        (ipv6_host, port)
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        if let Ok(port_num) = p.parse::<u16>() {
            (h.to_ascii_lowercase(), Some(port_num))
        } else {
            (host_port.to_ascii_lowercase(), None)
        }
    } else {
        (host_port.to_ascii_lowercase(), None)
    };
    if host.is_empty() {
        return None;
    }
    let sanitized_target = match port {
        Some(p) if host.contains(':') => format!("{scheme}://[{host}]:{p}"),
        Some(p) => format!("{scheme}://{host}:{p}"),
        None if host.contains(':') => format!("{scheme}://[{host}]"),
        None => format!("{scheme}://{host}"),
    };
    Some(EgressTarget {
        scheme,
        host,
        port,
        has_userinfo,
        sanitized_target,
    })
}

fn is_network_command_name(cmd: &str) -> bool {
    let base = Path::new(cmd.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd.trim())
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "curl"
            | "curl.exe"
            | "wget"
            | "nc"
            | "ncat"
            | "netcat"
            | "telnet"
            | "ftp"
            | "sftp"
            | "ssh"
            | "scp"
            | "rsync"
            | "http"
            | "https"
            | "xh"
            | "socat"
            | "dig"
            | "nslookup"
            | "ping"
    )
}

fn default_scheme_for_network_command(cmd: &str) -> &'static str {
    let base = Path::new(cmd.trim())
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd.trim())
        .to_ascii_lowercase();
    match base.as_str() {
        "ssh" | "scp" | "sftp" | "rsync" => "ssh",
        "ftp" => "ftp",
        "nc" | "ncat" | "netcat" | "telnet" | "socat" => "tcp",
        "dig" | "nslookup" => "dns",
        "ping" => "icmp",
        _ => "http",
    }
}

fn tokenize_command_surface(command: &str, args: &[String]) -> Vec<String> {
    let mut tokens = Vec::new();
    tokens.push(command.trim().to_string());
    for arg in args {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains(char::is_whitespace) || trimmed.contains([';', '|', '&']) {
            for part in trimmed
                .split(|c: char| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '"' | '\''))
            {
                let cleaned = part.trim();
                if !cleaned.is_empty() {
                    tokens.push(cleaned.to_string());
                }
            }
        } else {
            tokens.push(trimmed.to_string());
        }
    }
    tokens
}

#[derive(Debug)]
struct ExtractedEgressSurface {
    targets: Vec<EgressTarget>,
    opaque_network_command: Option<String>,
}

fn extract_egress_from_command(command: &str, args: &[String]) -> ExtractedEgressSurface {
    let tokens = tokenize_command_surface(command, args);
    let mut targets = Vec::new();
    let mut network_tool_seen: Option<String> = None;

    for tok in &tokens {
        if network_tool_seen.is_none() && is_network_command_name(tok) {
            network_tool_seen = Some(tok.clone());
        }
        // Scan for embedded scheme:// URLs inside tokens (including `--url=https://...`).
        let candidate = tok
            .split_once('=')
            .map(|(_, rhs)| rhs)
            .unwrap_or(tok.as_str());
        if let Some(pos) = candidate.find("://") {
            let prefix_start = candidate[..pos]
                .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
                .map(|idx| idx + 1)
                .unwrap_or(0);
            if let Some(parsed) = parse_egress_url(&candidate[prefix_start..]) {
                targets.push(parsed);
            }
        }
    }

    let mut opaque_network_command = None;
    if let Some(net_cmd) = network_tool_seen
        && targets.is_empty()
    {
        let default_scheme = default_scheme_for_network_command(&net_cmd);
        let mut found_positional = false;
        let mut after_net_cmd = false;
        for tok in &tokens {
            if !after_net_cmd {
                if tok == &net_cmd {
                    after_net_cmd = true;
                }
                continue;
            }
            if tok.starts_with('-') {
                continue;
            }
            if tok.contains('$') || tok.contains('`') {
                continue;
            }
            // Bare host, host:port, user@host, or user@host:path.
            let without_path = tok.split('/').next().unwrap_or(tok);
            let host_part = without_path
                .rsplit('@')
                .next()
                .unwrap_or(without_path)
                .split(':')
                .next()
                .unwrap_or(without_path);
            let looks_like_host = host_part == "localhost"
                || host_part.parse::<IpAddr>().is_ok()
                || (host_part.contains('.')
                    && host_part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')));
            if looks_like_host {
                found_positional = true;
                let synthetic = format!("{default_scheme}://{host_part}");
                if let Some(parsed) = parse_egress_url(&synthetic) {
                    targets.push(parsed);
                }
                break;
            }
        }
        if !found_positional {
            opaque_network_command = Some(net_cmd);
        }
    }

    ExtractedEgressSurface {
        targets,
        opaque_network_command,
    }
}

fn extract_egress_urls_from_json(val: &serde_json::Value, out: &mut Vec<EgressTarget>) {
    match val {
        serde_json::Value::String(s) => {
            for tok in s.split_whitespace() {
                if let Some(pos) = tok.find("://") {
                    let prefix_start = tok[..pos]
                        .rfind(|c: char| {
                            !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                        })
                        .map(|idx| idx + 1)
                        .unwrap_or(0);
                    if let Some(parsed) = parse_egress_url(&tok[prefix_start..]) {
                        out.push(parsed);
                    }
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                extract_egress_urls_from_json(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values() {
                extract_egress_urls_from_json(v, out);
            }
        }
        _ => {}
    }
}

fn scan_and_redact_json_value(
    val: &serde_json::Value,
    policy: &DataGovernancePolicy,
    counts: &mut BTreeMap<(SensitivityClass, String, String), usize>,
) -> serde_json::Value {
    match val {
        serde_json::Value::String(s) => {
            let res = scan_and_redact_sensitive_data(s, policy);
            for f in res.findings {
                *counts
                    .entry((f.class, f.kind, f.redaction_label))
                    .or_insert(0) += f.match_count;
            }
            serde_json::Value::String(res.redacted_text)
        }
        serde_json::Value::Array(arr) => serde_json::Value::Array(
            arr.iter()
                .map(|v| scan_and_redact_json_value(v, policy, counts))
                .collect(),
        ),
        serde_json::Value::Object(map) => {
            let mut next = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                next.insert(k.clone(), scan_and_redact_json_value(v, policy, counts));
            }
            serde_json::Value::Object(next)
        }
        other => other.clone(),
    }
}

/// Pre-execution tool-input guard decision with complete audit receipts (#42).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolInputGuardOutcome {
    Allow {
        redacted_arguments_json: Option<String>,
        receipts: Vec<ToolGuardAuditReceipt>,
    },
    Deny {
        code: String,
        reason: String,
        target: Option<String>,
        receipts: Vec<ToolGuardAuditReceipt>,
    },
}

/// Post-execution tool-output guard decision with complete audit receipts (#42).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolOutputGuardOutcome {
    Allow {
        payload: serde_json::Value,
        receipts: Vec<ToolGuardAuditReceipt>,
    },
    Redacted {
        payload: serde_json::Value,
        receipts: Vec<ToolGuardAuditReceipt>,
    },
    Blocked {
        code: String,
        reason: String,
        receipts: Vec<ToolGuardAuditReceipt>,
    },
}

/// Fail-closed tool execution guard enforcing repo-declared `[data_governance]`
/// network egress allowlists and deterministic PII/PCI/PHI/secret input/output
/// controls while emitting a [`ToolGuardAuditReceipt`] for EVERY decision (#42).
#[derive(Debug, Clone)]
pub struct ToolExecutionGuard {
    policy: DataGovernancePolicy,
    policy_digest: String,
}

impl ToolExecutionGuard {
    pub fn new(
        mut policy: DataGovernancePolicy,
    ) -> std::result::Result<Self, DataGovernancePolicyError> {
        policy.normalize_and_validate()?;
        let policy_digest = policy.policy_digest();
        Ok(Self {
            policy,
            policy_digest,
        })
    }

    pub fn from_repo(repo_root: &Path) -> std::result::Result<Self, DataGovernancePolicyError> {
        let policy = DataGovernancePolicy::load_from_repo(repo_root)?;
        let policy_digest = policy.policy_digest();
        Ok(Self {
            policy,
            policy_digest,
        })
    }

    pub fn policy(&self) -> &DataGovernancePolicy {
        &self.policy
    }

    pub fn policy_digest(&self) -> &str {
        &self.policy_digest
    }

    /// Evaluate a single explicit egress URL against repo-declared policy,
    /// returning `(allowed, ToolGuardAuditReceipt)`.
    pub fn evaluate_egress_url(
        &self,
        tool: &str,
        tool_call_id: &str,
        raw_url: &str,
    ) -> (bool, ToolGuardAuditReceipt) {
        let Some(target) = parse_egress_url(raw_url) else {
            let receipt = ToolGuardAuditReceipt::new(
                tool,
                tool_call_id,
                ToolGuardKind::Egress,
                ToolGuardDecision::Deny,
                "EGRESS_INVALID_URL",
                "EGRESS_INVALID_URL: malformed or unparseable egress URL denied fail-closed",
                None,
                Vec::new(),
                &self.policy_digest,
            );
            return (false, receipt);
        };
        self.evaluate_egress_target(tool, tool_call_id, &target)
    }

    fn evaluate_egress_target(
        &self,
        tool: &str,
        tool_call_id: &str,
        target: &EgressTarget,
    ) -> (bool, ToolGuardAuditReceipt) {
        if target.has_userinfo {
            let receipt = ToolGuardAuditReceipt::new(
                tool,
                tool_call_id,
                ToolGuardKind::Egress,
                ToolGuardDecision::Deny,
                "EGRESS_USERINFO_SPOOFING_DENIED",
                format!(
                    "EGRESS_USERINFO_SPOOFING_DENIED: URL userinfo (`@`) is forbidden for `{}`",
                    target.sanitized_target
                ),
                Some(target.sanitized_target.clone()),
                Vec::new(),
                &self.policy_digest,
            );
            return (false, receipt);
        }

        if self.policy.egress_mode == EgressPolicyMode::UnrestrictedOptIn {
            let receipt = ToolGuardAuditReceipt::new(
                tool,
                tool_call_id,
                ToolGuardKind::Egress,
                ToolGuardDecision::Allow,
                "EGRESS_UNRESTRICTED_OPT_IN",
                format!(
                    "Egress target `{}` allowed by explicit repo unrestricted_opt_in policy",
                    target.sanitized_target
                ),
                Some(target.sanitized_target.clone()),
                Vec::new(),
                &self.policy_digest,
            );
            return (true, receipt);
        }

        if !self
            .policy
            .allowed_schemes
            .iter()
            .any(|s| s.eq_ignore_ascii_case(&target.scheme))
        {
            let receipt = ToolGuardAuditReceipt::new(
                tool,
                tool_call_id,
                ToolGuardKind::Egress,
                ToolGuardDecision::Deny,
                "EGRESS_SCHEME_DENIED",
                format!(
                    "EGRESS_SCHEME_DENIED: scheme `{}` for `{}` is not in allowed_schemes [{}]",
                    target.scheme,
                    target.sanitized_target,
                    self.policy.allowed_schemes.join(", ")
                ),
                Some(target.sanitized_target.clone()),
                Vec::new(),
                &self.policy_digest,
            );
            return (false, receipt);
        }

        let allowed = if let Ok(ip) = target.host.parse::<IpAddr>() {
            self.policy.allowed_cidrs.iter().any(|c| c.contains(ip))
                || host_matches_allowlist(&target.host, &self.policy.allowed_hosts)
        } else {
            host_matches_allowlist(&target.host, &self.policy.allowed_hosts)
        };

        if allowed {
            let receipt = ToolGuardAuditReceipt::new(
                tool,
                tool_call_id,
                ToolGuardKind::Egress,
                ToolGuardDecision::Allow,
                "EGRESS_ALLOWLIST_MATCHED",
                format!(
                    "Egress target `{}` matched repo-declared [data_governance] allowlist",
                    target.sanitized_target
                ),
                Some(target.sanitized_target.clone()),
                Vec::new(),
                &self.policy_digest,
            );
            (true, receipt)
        } else {
            let receipt = ToolGuardAuditReceipt::new(
                tool,
                tool_call_id,
                ToolGuardKind::Egress,
                ToolGuardDecision::Deny,
                "EGRESS_TARGET_DENIED",
                format!(
                    "EGRESS_TARGET_DENIED: target `{}` is not permitted by repo-declared [data_governance] egress policy (mode={:?})",
                    target.sanitized_target, self.policy.egress_mode
                ),
                Some(target.sanitized_target.clone()),
                Vec::new(),
                &self.policy_digest,
            );
            (false, receipt)
        }
    }

    /// Fail-closed pre-execution check for egress targets and PII/PCI/PHI/secret tool inputs (#42).
    /// Emits explicit [`ToolGuardAuditReceipt`]s for every allow, deny, or redact decision.
    pub fn evaluate_tool_input(
        &self,
        tool: &str,
        tool_call_id: &str,
        arguments_json: &str,
    ) -> ToolInputGuardOutcome {
        let mut receipts = Vec::new();
        let parsed_json = serde_json::from_str::<serde_json::Value>(arguments_json).ok();

        // 1. Egress check on `run_command` and any non-local custom network tools.
        let is_local_only_tool = matches!(
            tool,
            "read_file"
                | "list_files"
                | "search_files"
                | "write_file"
                | "edit_file"
                | "review_spec"
                | "validate_and_commit"
                | "request_human_decision"
        );
        if tool == "run_command" {
            if let Ok(args) = serde_json::from_str::<RunCommandArgs>(arguments_json) {
                let surface = extract_egress_from_command(&args.command, &args.args);
                if let Some(opaque_cmd) = surface.opaque_network_command
                    && self.policy.egress_mode != EgressPolicyMode::UnrestrictedOptIn
                {
                    let code = "EGRESS_OPAQUE_TARGET_DENIED".to_string();
                    let reason = format!(
                        "EGRESS_OPAQUE_TARGET_DENIED: network command `{opaque_cmd}` has an unverified or dynamic target under deny-by-default egress policy"
                    );
                    receipts.push(ToolGuardAuditReceipt::new(
                        tool,
                        tool_call_id,
                        ToolGuardKind::Egress,
                        ToolGuardDecision::Deny,
                        &code,
                        &reason,
                        Some(opaque_cmd.clone()),
                        Vec::new(),
                        &self.policy_digest,
                    ));
                    return ToolInputGuardOutcome::Deny {
                        code,
                        reason,
                        target: Some(opaque_cmd),
                        receipts,
                    };
                }
                if surface.targets.is_empty() {
                    receipts.push(ToolGuardAuditReceipt::new(
                        tool,
                        tool_call_id,
                        ToolGuardKind::Egress,
                        ToolGuardDecision::Allow,
                        "EGRESS_NO_NETWORK_TARGET",
                        "No network egress target detected in command invocation",
                        None,
                        Vec::new(),
                        &self.policy_digest,
                    ));
                } else {
                    for target in &surface.targets {
                        let (allowed, receipt) =
                            self.evaluate_egress_target(tool, tool_call_id, target);
                        let code = receipt.code.clone();
                        let reason = receipt.reason.clone();
                        let sanitized = receipt.target.clone();
                        receipts.push(receipt);
                        if !allowed {
                            return ToolInputGuardOutcome::Deny {
                                code,
                                reason,
                                target: sanitized,
                                receipts,
                            };
                        }
                    }
                }
            }
        } else if !is_local_only_tool && let Some(ref val) = parsed_json {
            let mut urls = Vec::new();
            extract_egress_urls_from_json(val, &mut urls);
            if urls.is_empty() {
                receipts.push(ToolGuardAuditReceipt::new(
                    tool,
                    tool_call_id,
                    ToolGuardKind::Egress,
                    ToolGuardDecision::Allow,
                    "EGRESS_NO_NETWORK_TARGET",
                    "No network egress target detected in tool arguments",
                    None,
                    Vec::new(),
                    &self.policy_digest,
                ));
            } else {
                for target in &urls {
                    let (allowed, receipt) =
                        self.evaluate_egress_target(tool, tool_call_id, target);
                    let code = receipt.code.clone();
                    let reason = receipt.reason.clone();
                    let sanitized = receipt.target.clone();
                    receipts.push(receipt);
                    if !allowed {
                        return ToolInputGuardOutcome::Deny {
                            code,
                            reason,
                            target: sanitized,
                            receipts,
                        };
                    }
                }
            }
        }

        // 2. Deterministic PII/PCI/PHI/secret scan on tool input strings.
        let (findings, maybe_redacted_json) = if let Some(ref val) = parsed_json {
            let mut counts: BTreeMap<(SensitivityClass, String, String), usize> = BTreeMap::new();
            let redacted_val = scan_and_redact_json_value(val, &self.policy, &mut counts);
            let findings: Vec<DataGuardFinding> = counts
                .into_iter()
                .map(
                    |((class, kind, redaction_label), match_count)| DataGuardFinding {
                        class,
                        kind,
                        redaction_label,
                        match_count,
                    },
                )
                .collect();
            let redacted_str = serde_json::to_string(&redacted_val).ok();
            (findings, redacted_str)
        } else {
            let res = scan_and_redact_sensitive_data(arguments_json, &self.policy);
            (res.findings, Some(res.redacted_text))
        };

        let actionable_findings: Vec<DataGuardFinding> = findings
            .into_iter()
            .filter(|f| self.policy.blocked_sensitivity_classes.contains(&f.class))
            .collect();

        if actionable_findings.is_empty() {
            receipts.push(ToolGuardAuditReceipt::new(
                tool,
                tool_call_id,
                ToolGuardKind::PiiSecretInput,
                ToolGuardDecision::Allow,
                "INPUT_DATA_GUARD_CLEAN",
                "No disallowed PII/PCI/PHI/secret patterns detected in tool input",
                None,
                Vec::new(),
                &self.policy_digest,
            ));
            return ToolInputGuardOutcome::Allow {
                redacted_arguments_json: None,
                receipts,
            };
        }

        let summary_kinds: Vec<String> = actionable_findings
            .iter()
            .map(|f| format!("{}:{}({})", f.class.as_str(), f.kind, f.match_count))
            .collect();

        match self.policy.pii_input_mode {
            PiiPolicyMode::Block => {
                let code = "DATA_GOVERNANCE_SENSITIVE_INPUT_DENIED".to_string();
                let reason = format!(
                    "DATA_GOVERNANCE_SENSITIVE_INPUT_DENIED: blocked sensitive tool input on `{tool}` ({})",
                    summary_kinds.join(", ")
                );
                receipts.push(ToolGuardAuditReceipt::new(
                    tool,
                    tool_call_id,
                    ToolGuardKind::PiiSecretInput,
                    ToolGuardDecision::Deny,
                    &code,
                    &reason,
                    None,
                    actionable_findings,
                    &self.policy_digest,
                ));
                ToolInputGuardOutcome::Deny {
                    code,
                    reason,
                    target: None,
                    receipts,
                }
            }
            PiiPolicyMode::Redact => {
                receipts.push(ToolGuardAuditReceipt::new(
                    tool,
                    tool_call_id,
                    ToolGuardKind::PiiSecretInput,
                    ToolGuardDecision::Redact,
                    "INPUT_DATA_GUARD_REDACTED",
                    format!(
                        "Redacted sensitive data from tool input on `{tool}` ({})",
                        summary_kinds.join(", ")
                    ),
                    None,
                    actionable_findings,
                    &self.policy_digest,
                ));
                ToolInputGuardOutcome::Allow {
                    redacted_arguments_json: maybe_redacted_json,
                    receipts,
                }
            }
            PiiPolicyMode::AuditOnly => {
                receipts.push(ToolGuardAuditReceipt::new(
                    tool,
                    tool_call_id,
                    ToolGuardKind::PiiSecretInput,
                    ToolGuardDecision::Allow,
                    "INPUT_DATA_GUARD_AUDIT_ONLY",
                    format!(
                        "Audited sensitive data in tool input on `{tool}` under audit_only mode ({})",
                        summary_kinds.join(", ")
                    ),
                    None,
                    actionable_findings,
                    &self.policy_digest,
                ));
                ToolInputGuardOutcome::Allow {
                    redacted_arguments_json: None,
                    receipts,
                }
            }
        }
    }

    /// Fail-closed post-execution PII/PCI/PHI/secret check on tool output JSON (#42).
    /// Emits an explicit [`ToolGuardAuditReceipt`] for every allow, redact, or block decision.
    pub fn evaluate_tool_output(
        &self,
        tool: &str,
        tool_call_id: &str,
        output: serde_json::Value,
    ) -> ToolOutputGuardOutcome {
        let mut counts: BTreeMap<(SensitivityClass, String, String), usize> = BTreeMap::new();
        let redacted_val = scan_and_redact_json_value(&output, &self.policy, &mut counts);
        let findings: Vec<DataGuardFinding> = counts
            .into_iter()
            .map(
                |((class, kind, redaction_label), match_count)| DataGuardFinding {
                    class,
                    kind,
                    redaction_label,
                    match_count,
                },
            )
            .filter(|f| self.policy.blocked_sensitivity_classes.contains(&f.class))
            .collect();

        if findings.is_empty() {
            let receipt = ToolGuardAuditReceipt::new(
                tool,
                tool_call_id,
                ToolGuardKind::PiiSecretOutput,
                ToolGuardDecision::Allow,
                "OUTPUT_DATA_GUARD_CLEAN",
                "No disallowed PII/PCI/PHI/secret patterns detected in tool output",
                None,
                Vec::new(),
                &self.policy_digest,
            );
            return ToolOutputGuardOutcome::Allow {
                payload: output,
                receipts: vec![receipt],
            };
        }

        let summary_kinds: Vec<String> = findings
            .iter()
            .map(|f| format!("{}:{}({})", f.class.as_str(), f.kind, f.match_count))
            .collect();

        match self.policy.pii_output_mode {
            PiiPolicyMode::Block => {
                let code = "DATA_GOVERNANCE_SENSITIVE_OUTPUT_BLOCKED".to_string();
                let reason = format!(
                    "DATA_GOVERNANCE_SENSITIVE_OUTPUT_BLOCKED: suppressed tool output on `{tool}` containing sensitive data ({})",
                    summary_kinds.join(", ")
                );
                let receipt = ToolGuardAuditReceipt::new(
                    tool,
                    tool_call_id,
                    ToolGuardKind::PiiSecretOutput,
                    ToolGuardDecision::Deny,
                    &code,
                    &reason,
                    None,
                    findings,
                    &self.policy_digest,
                );
                ToolOutputGuardOutcome::Blocked {
                    code,
                    reason,
                    receipts: vec![receipt],
                }
            }
            PiiPolicyMode::Redact => {
                let receipt = ToolGuardAuditReceipt::new(
                    tool,
                    tool_call_id,
                    ToolGuardKind::PiiSecretOutput,
                    ToolGuardDecision::Redact,
                    "OUTPUT_DATA_GUARD_REDACTED",
                    format!(
                        "Redacted sensitive data from tool output on `{tool}` ({})",
                        summary_kinds.join(", ")
                    ),
                    None,
                    findings,
                    &self.policy_digest,
                );
                ToolOutputGuardOutcome::Redacted {
                    payload: redacted_val,
                    receipts: vec![receipt],
                }
            }
            PiiPolicyMode::AuditOnly => {
                let receipt = ToolGuardAuditReceipt::new(
                    tool,
                    tool_call_id,
                    ToolGuardKind::PiiSecretOutput,
                    ToolGuardDecision::Allow,
                    "OUTPUT_DATA_GUARD_AUDIT_ONLY",
                    format!(
                        "Audited sensitive data in tool output on `{tool}` under audit_only mode ({})",
                        summary_kinds.join(", ")
                    ),
                    None,
                    findings,
                    &self.policy_digest,
                );
                ToolOutputGuardOutcome::Allow {
                    payload: output,
                    receipts: vec![receipt],
                }
            }
        }
    }
}

/// Tool schemas exposed to the model provider during a governed run.
pub fn runtime_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "read_file".to_string(),
            description: "Read a UTF-8 file inside the isolated worktree (bounded).".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path inside the isolated worktree" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "end_line": { "type": "integer", "minimum": 1 }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "list_files".to_string(),
            description: "List files inside the isolated worktree (skips .git, target, node_modules).".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Optional subdirectory path" },
                    "max_depth": { "type": "integer", "minimum": 1, "maximum": 8 }
                }
            }),
        },
        ToolDefinition {
            name: "search_files".to_string(),
            description: "Search for a literal text query across files inside the isolated worktree.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Substring to search for" },
                    "path": { "type": "string", "description": "Optional subdirectory to scope search" }
                },
                "required": ["query"]
            }),
        },
        ToolDefinition {
            name: "write_file".to_string(),
            description: "Create or overwrite a file inside the isolated worktree (subject to Decapod confinement).".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            }),
        },
        ToolDefinition {
            name: "edit_file".to_string(),
            description: "Replace an exact substring inside an existing file in the isolated worktree.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_text": { "type": "string" },
                    "new_text": { "type": "string" }
                },
                "required": ["path", "old_text", "new_text"]
            }),
        },
        ToolDefinition {
            name: "run_command".to_string(),
            description: "Run a bounded command inside the isolated worktree (subject to Decapod command admission and scrubbed environment).".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "reason": { "type": "string" }
                },
                "required": ["command", "args", "reason"]
            }),
        },
        ToolDefinition {
            name: "request_human_decision".to_string(),
            description: "Pause the run in awaiting_approval state and ask the human for a typed decision receipt.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "rationale": { "type": "string" },
                    "options": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "label": { "type": "string" },
                                "description": { "type": "string" }
                            },
                            "required": ["id", "label"]
                        }
                    }
                },
                "required": ["title", "rationale", "options"]
            }),
        },
        ToolDefinition {
            name: "review_spec".to_string(),
            description: "Record a content-bound Decapod living-spec review (`.decapod/managed/specs/{ARCHITECTURE,INTERFACES,OPERATIONS,SECURITY}.md`) with disposition `updated`, `unchanged-with-reason`, or `requires-decision` and a substantive reason.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "disposition": {
                        "type": "string",
                        "enum": ["updated", "unchanged-with-reason", "requires-decision"]
                    },
                    "reason": { "type": "string" }
                },
                "required": ["path", "disposition", "reason"]
            }),
        },
        ToolDefinition {
            name: "validate_and_commit".to_string(),
            description: "Stage changes, record a Decapod checkpoint, commit the candidate in the isolated worktree, and run Decapod + project validation checks.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "commit_message": { "type": "string" },
                    "summary": { "type": "string" }
                },
                "required": ["commit_message", "summary"]
            }),
        },
    ]
}

#[derive(Debug, Deserialize)]
pub struct ReadFileArgs {
    pub path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct ListFilesArgs {
    pub path: Option<String>,
    pub max_depth: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct SearchFilesArgs {
    pub query: String,
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WriteFileArgs {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct EditFileArgs {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

#[derive(Debug, Deserialize)]
pub struct RunCommandArgs {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub reason: String,
}

#[derive(Debug, Deserialize)]
pub struct RequestDecisionOptionArg {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RequestHumanDecisionArgs {
    pub title: String,
    pub rationale: String,
    #[serde(default)]
    pub options: Vec<RequestDecisionOptionArg>,
}

#[derive(Debug, Deserialize)]
pub struct ReviewSpecArgs {
    pub path: String,
    pub disposition: String,
    pub reason: String,
}

#[derive(Debug, Deserialize)]
pub struct ValidateAndCommitArgs {
    pub commit_message: String,
    #[serde(default)]
    pub summary: String,
}

pub fn execute_read_file(
    canonical_target: &Path,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<serde_json::Value> {
    let raw = fs::read_to_string(canonical_target)
        .with_context(|| format!("failed to read {}", canonical_target.display()))?;
    let lines: Vec<&str> = raw.lines().collect();
    let total_lines = lines.len();
    let start = start_line.unwrap_or(1).max(1);
    let end = end_line.unwrap_or(total_lines).min(total_lines);

    let slice = if start <= end && start <= total_lines {
        lines[start - 1..end].join("\n")
    } else {
        String::new()
    };

    let truncated = slice.len() > MAX_READ_BYTES;
    let bounded: String = redact_secrets(&slice)
        .chars()
        .take(MAX_READ_BYTES)
        .collect();
    Ok(serde_json::json!({
        "ok": true,
        "total_lines": total_lines,
        "start_line": start,
        "end_line": end,
        "truncated": truncated,
        "content": bounded,
    }))
}

pub fn execute_list_files(
    worktree_root: &Path,
    canonical_target: &Path,
    max_depth: Option<usize>,
) -> Result<serde_json::Value> {
    let depth = max_depth.unwrap_or(4).clamp(1, 8);
    let mut files = Vec::new();
    collect_bounded_files(worktree_root, canonical_target, 0, depth, 250, &mut files);
    Ok(serde_json::json!({
        "ok": true,
        "count": files.len(),
        "files": files,
    }))
}

pub fn execute_search_files(
    worktree_root: &Path,
    canonical_target: &Path,
    query: &str,
) -> Result<serde_json::Value> {
    if query.is_empty() {
        return Err(anyhow!("search query must not be empty"));
    }
    let mut files = Vec::new();
    collect_bounded_files(worktree_root, canonical_target, 0, 6, 400, &mut files);

    let mut matches = Vec::new();
    for rel in files {
        if matches.len() >= 100 {
            break;
        }
        let full = worktree_root.join(&rel);
        let Ok(content) = fs::read_to_string(&full) else {
            continue;
        };
        for (idx, line) in content.lines().enumerate() {
            if line.contains(query) {
                matches.push(serde_json::json!({
                    "file": rel,
                    "line": idx + 1,
                    "text": redact_secrets(line).chars().take(300).collect::<String>(),
                }));
                if matches.len() >= 100 {
                    break;
                }
            }
        }
    }

    Ok(serde_json::json!({
        "ok": true,
        "query": query,
        "match_count": matches.len(),
        "matches": matches,
    }))
}

pub fn execute_write_file(canonical_target: &Path, content: &str) -> Result<serde_json::Value> {
    if let Some(parent) = canonical_target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent dir {}", parent.display()))?;
    }
    fs::write(canonical_target, content)
        .with_context(|| format!("failed to write {}", canonical_target.display()))?;
    Ok(serde_json::json!({
        "ok": true,
        "bytes_written": content.len(),
    }))
}

pub fn execute_edit_file(
    canonical_target: &Path,
    old_text: &str,
    new_text: &str,
) -> Result<serde_json::Value> {
    let existing = fs::read_to_string(canonical_target)
        .with_context(|| format!("failed to read {}", canonical_target.display()))?;
    if !existing.contains(old_text) {
        return Err(anyhow!(
            "old_text was not found in {}",
            canonical_target.display()
        ));
    }
    let replaced = existing.replacen(old_text, new_text, 1);
    fs::write(canonical_target, &replaced)
        .with_context(|| format!("failed to write edited {}", canonical_target.display()))?;
    Ok(serde_json::json!({
        "ok": true,
        "bytes_written": replaced.len(),
    }))
}

#[derive(Debug, Clone)]
pub struct CommandExecOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub wall_clock_ms: u64,
    /// Exact confined sandbox CPU time in milliseconds when supplied by an isolated runner;
    /// `None` for ordinary host subprocesses so metering records `Unobserved` rather than `0` (#42).
    pub sandbox_cpu_ms: Option<u64>,
}

pub async fn execute_run_command(
    worktree_root: &Path,
    command: &str,
    args: &[String],
    timeout_secs: u64,
) -> Result<CommandExecOutput> {
    let started = Instant::now();
    let mut cmd = Command::new(command);
    cmd.current_dir(worktree_root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear();
    // Per-scope child-process env allowlisting (#16): copy ONLY explicitly
    // allowlisted workspace/toolchain variables so ambient provider API keys
    // and session secrets NEVER leak into tool subprocesses.
    for var in ALLOWED_SUBPROCESS_ENV_VARS {
        if let Ok(val) = std::env::var(var) {
            cmd.env(var, val);
        }
    }
    cmd.env("DISABLE_TELEMETRY", "1");
    cmd.env("DO_NOT_TRACK", "1");

    let child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn command `{command}`"))?;

    match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let wall_clock_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let stdout: String = redact_secrets(&String::from_utf8_lossy(&output.stdout))
                .chars()
                .take(MAX_COMMAND_OUTPUT_BYTES)
                .collect();
            let stderr: String = redact_secrets(&String::from_utf8_lossy(&output.stderr))
                .chars()
                .take(MAX_COMMAND_OUTPUT_BYTES)
                .collect();
            Ok(CommandExecOutput {
                success: output.status.success(),
                exit_code: output.status.code(),
                stdout,
                stderr,
                timed_out: false,
                wall_clock_ms,
                sandbox_cpu_ms: None,
            })
        }
        Ok(Err(err)) => Err(anyhow!("command `{command}` failed: {err}")),
        Err(_) => {
            let wall_clock_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            Ok(CommandExecOutput {
                success: false,
                exit_code: None,
                stdout: String::new(),
                stderr: format!("command `{command}` timed out after {timeout_secs}s"),
                timed_out: true,
                wall_clock_ms,
                sandbox_cpu_ms: None,
            })
        }
    }
}

/// Guarded `read_file` wrapper applying post-execution PII/secret output scanning
/// and returning complete [`ToolGuardAuditReceipt`]s (#42).
pub fn execute_guarded_read_file(
    guard: &ToolExecutionGuard,
    tool_call_id: &str,
    canonical_target: &Path,
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<(serde_json::Value, Vec<ToolGuardAuditReceipt>)> {
    let raw_out = execute_read_file(canonical_target, start_line, end_line)?;
    match guard.evaluate_tool_output("read_file", tool_call_id, raw_out) {
        ToolOutputGuardOutcome::Allow { payload, receipts }
        | ToolOutputGuardOutcome::Redacted { payload, receipts } => Ok((payload, receipts)),
        ToolOutputGuardOutcome::Blocked {
            code,
            reason,
            receipts,
        } => Ok((
            serde_json::json!({
                "ok": false,
                "denied": true,
                "code": code,
                "reason": reason,
            }),
            receipts,
        )),
    }
}

/// Guarded `run_command` wrapper enforcing pre-execution egress + PII/secret input guards
/// and post-execution PII/secret output guards with complete audit receipts (#42).
pub async fn execute_guarded_run_command(
    guard: &ToolExecutionGuard,
    tool_call_id: &str,
    worktree_root: &Path,
    command: &str,
    args: &[String],
    timeout_secs: u64,
) -> Result<(serde_json::Value, Vec<ToolGuardAuditReceipt>)> {
    let args_json = serde_json::json!({
        "command": command,
        "args": args,
        "reason": "guarded_run_command",
    })
    .to_string();
    let mut all_receipts = Vec::new();
    match guard.evaluate_tool_input("run_command", tool_call_id, &args_json) {
        ToolInputGuardOutcome::Deny {
            code,
            reason,
            target,
            receipts,
        } => {
            all_receipts.extend(receipts);
            return Ok((
                serde_json::json!({
                    "ok": false,
                    "denied": true,
                    "code": code,
                    "reason": reason,
                    "target": target,
                }),
                all_receipts,
            ));
        }
        ToolInputGuardOutcome::Allow { receipts, .. } => {
            all_receipts.extend(receipts);
        }
    }

    let out = execute_run_command(worktree_root, command, args, timeout_secs).await?;
    let raw_payload = serde_json::json!({
        "ok": out.success,
        "exit_code": out.exit_code,
        "timed_out": out.timed_out,
        "wall_clock_ms": out.wall_clock_ms,
        "sandbox_cpu_ms": out.sandbox_cpu_ms,
        "stdout": out.stdout,
        "stderr": out.stderr,
        "verified_plugin_identity": false,
        "execution_origin": ORDINARY_COMMAND_EXECUTION_ORIGIN,
        "admitted_plugin_provenance": serde_json::Value::Null,
    });
    match guard.evaluate_tool_output("run_command", tool_call_id, raw_payload) {
        ToolOutputGuardOutcome::Allow { payload, receipts }
        | ToolOutputGuardOutcome::Redacted { payload, receipts } => {
            all_receipts.extend(receipts);
            Ok((payload, all_receipts))
        }
        ToolOutputGuardOutcome::Blocked {
            code,
            reason,
            receipts,
        } => {
            all_receipts.extend(receipts);
            Ok((
                serde_json::json!({
                    "ok": false,
                    "denied": true,
                    "code": code,
                    "reason": reason,
                    "verified_plugin_identity": false,
                    "execution_origin": ORDINARY_COMMAND_EXECUTION_ORIGIN,
                    "admitted_plugin_provenance": serde_json::Value::Null,
                }),
                all_receipts,
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Sandboxed Local Extension Sidecar Runner (#41)
// ---------------------------------------------------------------------------

/// Canonical schema version for signed local extension manifests (#41).
pub const EXTENSION_MANIFEST_SCHEMA_VERSION: &str = "decapod.extension-manifest.v1";

/// Canonical JSON-RPC 2.0 wire protocol for local extension sidecars (#41).
pub const PLUGIN_RPC_SCHEMA_VERSION: &str = "decapod.plugin.rpc.v1";

/// Canonical schema version for zero-plaintext secret reference locators (#41).
pub const SECRET_REF_SCHEMA_VERSION: &str = "decapod.secret.ref.v1";

/// Canonical schema version for extension sidecar execution receipts (#41).
pub const EXTENSION_EXECUTION_RECEIPT_SCHEMA_VERSION: &str =
    "decapod.extension-execution-receipt.v1";

/// Hard upper bound on extension wall-clock timeout (60 seconds).
pub const MAX_EXTENSION_WALL_CLOCK_MS: u64 = 60_000;

/// Hard upper bound on declared extension memory ceiling (256 MiB, aligned with Decapod SDK).
pub const MAX_EXTENSION_MEMORY_BYTES: u64 = 256 * 1024 * 1024;

/// Hard upper bound on extension stdout/RPC response bytes (256 KiB).
pub const MAX_EXTENSION_OUTPUT_BYTES: usize = 256 * 1024;

/// Hard upper bound on WASM Component instruction fuel per call.
pub const MAX_EXTENSION_WASM_FUEL: u64 = 50_000_000;

/// Ambient third-party credential directories and files strictly isolated from
/// sandboxed extension sidecars and denied in extension path parameters (#41).
pub const THIRD_PARTY_AUTH_PATHS: &[&str] = &[
    ".aws",
    ".gcp",
    ".config/gcloud",
    ".azure",
    ".kube",
    ".docker",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".ssh",
    ".gnupg",
    ".config/gh",
    ".git-credentials",
    ".vault-token",
    ".terraform.d/credentials.tfrc.json",
    ".config/op",
    ".doppler",
];

/// Allowed opaque URI schemes for `decapod.secret.ref.v1` locators (`INV-ZERO-PLAINTEXT-SECRETS`).
const ALLOWED_SECRET_REF_SCHEMES: &[&str] = &[
    "secret-ref://",
    "oidc://",
    "kms://",
    "keychain://",
    "aws-sm://",
    "aws-ssm://",
    "gcp-sm://",
    "azure-kv://",
    "openbao://",
    "k8s-eso://",
    "op://",
    "doppler://",
    "infisical://",
];

/// Cloud metadata / link-local IMDS addresses ALWAYS denied for extension egress (SSRF guard).
const FORBIDDEN_IMDS_HOSTS: &[&str] = &[
    "169.254.169.254",
    "169.254.170.2",
    "100.100.100.200",
    "metadata.google.internal",
    "metadata.goog",
    "fd00:ec2::254",
    "[fd00:ec2::254]",
];

/// Safe baseline environment variables forwarded into extension sidecars before
/// isolating `HOME`/`XDG_*` to an ephemeral sandbox directory.
///
/// `PATH` is intentionally excluded so stdio extension processes never inherit
/// ambient `PATH` or rely on command-name lookup (`DecapodLabs/pincher#75`).
const EXTENSION_SAFE_BASE_ENV_VARS: &[&str] = &[
    "USER", "LOGNAME", "TERM", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR", "TMP", "TEMP", "NO_COLOR",
];

/// Supported confinement-safe execution carriers for local extensions (#41, #75).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionCarrier {
    StdioJsonRpc,
    WasmComponent,
}

/// Execution mode declared by an extension manifest (defaults fail-closed to read-only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionExecutionMode {
    #[default]
    ReadOnlyObservation,
    ScopedMutatingAdmitted,
}

/// Truthful observation coverage returned by an extension sidecar (#41).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionObservationCoverage {
    Observed,
    Partial,
    Degraded,
    AuthExpired,
    PermissionDenied,
    #[default]
    Unconfigured,
}

/// Explicit capability grants declared in `decapod.extension-manifest.v1` (#41).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionCapability {
    ObserveRepoMetadata,
    ObserveInfraGraph,
    ObserveSdlcSignals,
    HttpEgressBrokered,
    SecretRefMetadataOnly,
    WasmFuelBounded,
}

/// Zero-plaintext opaque secret reference locator (`decapod.secret.ref.v1`, #41).
/// Strictly prohibits raw secret values (`INV-ZERO-PLAINTEXT-SECRETS`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRefLocator {
    #[serde(default = "default_secret_ref_schema_version")]
    pub schema_version: String,
    pub ref_id: String,
    pub uri: String,
    pub owner_component: String,
    pub environment: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_state: Option<String>,
}

fn default_secret_ref_schema_version() -> String {
    SECRET_REF_SCHEMA_VERSION.to_string()
}

impl SecretRefLocator {
    pub fn new(
        ref_id: impl Into<String>,
        uri: impl Into<String>,
        owner_component: impl Into<String>,
        environment: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: SECRET_REF_SCHEMA_VERSION.to_string(),
            ref_id: ref_id.into(),
            uri: uri.into(),
            owner_component: owner_component.into(),
            environment: environment.into(),
            rotation_state: None,
        }
    }

    /// Validate strictly against `decapod.secret.ref.v1` and `INV-ZERO-PLAINTEXT-SECRETS`.
    pub fn validate(&self) -> std::result::Result<(), ExtensionSidecarError> {
        if self.schema_version != SECRET_REF_SCHEMA_VERSION {
            return Err(ExtensionSidecarError::PlaintextSecretDenied {
                code: "SECRET_REF_SCHEMA_INVALID".to_string(),
                reason: format!(
                    "expected `{SECRET_REF_SCHEMA_VERSION}`, got `{}`",
                    self.schema_version
                ),
            });
        }
        if self.ref_id.trim().is_empty()
            || self.owner_component.trim().is_empty()
            || self.environment.trim().is_empty()
        {
            return Err(ExtensionSidecarError::PlaintextSecretDenied {
                code: "SECRET_REF_FIELDS_EMPTY".to_string(),
                reason: "ref_id, owner_component, and environment must be non-empty".to_string(),
            });
        }
        let uri_lower = self.uri.trim().to_ascii_lowercase();
        let valid_scheme = ALLOWED_SECRET_REF_SCHEMES
            .iter()
            .any(|prefix| uri_lower.starts_with(prefix));
        if !valid_scheme || self.uri.contains(char::is_whitespace) {
            return Err(ExtensionSidecarError::PlaintextSecretDenied {
                code: "INV_ZERO_PLAINTEXT_SECRETS_VIOLATION".to_string(),
                reason: "secret ref URI must use an opaque secret-ref scheme without whitespace"
                    .to_string(),
            });
        }
        // Reject embedded query/userinfo plaintext secrets or matched secret patterns.
        if uri_lower.contains("plaintext=")
            || uri_lower.contains("secret_value=")
            || uri_lower.contains("password=")
            || uri_lower.contains("api_key=")
            || uri_lower.contains("token=")
        {
            return Err(ExtensionSidecarError::PlaintextSecretDenied {
                code: "INV_ZERO_PLAINTEXT_SECRETS_VIOLATION".to_string(),
                reason: "secret ref URI must never embed inline secret values".to_string(),
            });
        }
        let policy = DataGovernancePolicy::default();
        for field in [
            self.ref_id.as_str(),
            self.uri.as_str(),
            self.owner_component.as_str(),
            self.environment.as_str(),
            self.rotation_state.as_deref().unwrap_or(""),
        ] {
            let scan = scan_and_redact_sensitive_data(field, &policy);
            if scan
                .findings
                .iter()
                .any(|f| f.class == SensitivityClass::Secret)
            {
                return Err(ExtensionSidecarError::PlaintextSecretDenied {
                    code: "INV_ZERO_PLAINTEXT_SECRETS_VIOLATION".to_string(),
                    reason: "detected raw plaintext secret pattern inside decapod.secret.ref.v1"
                        .to_string(),
                });
            }
        }
        Ok(())
    }
}

/// Deterministic resource limits enforced on every local extension sidecar run (#41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionResourceLimits {
    pub max_wall_clock_ms: u64,
    pub max_memory_bytes: u64,
    pub max_output_bytes: usize,
    pub max_wasm_fuel: u64,
}

impl Default for ExtensionResourceLimits {
    fn default() -> Self {
        Self {
            max_wall_clock_ms: 5_000,
            max_memory_bytes: 64 * 1024 * 1024,
            max_output_bytes: 64 * 1024,
            max_wasm_fuel: 2_000_000,
        }
    }
}

impl ExtensionResourceLimits {
    pub fn validate(
        &self,
        carrier: ExtensionCarrier,
    ) -> std::result::Result<(), ExtensionSidecarError> {
        if self.max_wall_clock_ms == 0 || self.max_wall_clock_ms > MAX_EXTENSION_WALL_CLOCK_MS {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_LIMIT_WALL_CLOCK_INVALID".to_string(),
                reason: format!(
                    "max_wall_clock_ms must be in 1..={MAX_EXTENSION_WALL_CLOCK_MS}, got {}",
                    self.max_wall_clock_ms
                ),
            });
        }
        if self.max_memory_bytes == 0 || self.max_memory_bytes > MAX_EXTENSION_MEMORY_BYTES {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_LIMIT_MEMORY_INVALID".to_string(),
                reason: format!(
                    "max_memory_bytes must be in 1..={MAX_EXTENSION_MEMORY_BYTES}, got {}",
                    self.max_memory_bytes
                ),
            });
        }
        if self.max_output_bytes == 0 || self.max_output_bytes > MAX_EXTENSION_OUTPUT_BYTES {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_LIMIT_OUTPUT_INVALID".to_string(),
                reason: format!(
                    "max_output_bytes must be in 1..={MAX_EXTENSION_OUTPUT_BYTES}, got {}",
                    self.max_output_bytes
                ),
            });
        }
        if carrier == ExtensionCarrier::WasmComponent
            && (self.max_wasm_fuel == 0 || self.max_wasm_fuel > MAX_EXTENSION_WASM_FUEL)
        {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_LIMIT_FUEL_INVALID".to_string(),
                reason: format!(
                    "WASM component max_wasm_fuel must be in 1..={MAX_EXTENSION_WASM_FUEL}, got {}",
                    self.max_wasm_fuel
                ),
            });
        }
        Ok(())
    }
}

fn default_extension_manifest_schema_version() -> String {
    EXTENSION_MANIFEST_SCHEMA_VERSION.to_string()
}

fn default_extension_provider_schema() -> String {
    decapod_ext_sdk::INFRA_PROVIDER_SCHEMA.to_string()
}

fn default_extension_host_api() -> String {
    DEFAULT_PLUGIN_HOST_API.to_string()
}

fn default_extension_target() -> String {
    current_native_target_triple().to_string()
}

/// Declarative capability manifest for a local extension sidecar
/// (`decapod.extension-manifest.v1`, #41, #75).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionManifest {
    #[serde(default = "default_extension_manifest_schema_version")]
    pub schema_version: String,
    #[serde(default = "default_extension_provider_schema")]
    pub provider_schema: String,
    pub extension_id: String,
    pub version: String,
    #[serde(default = "default_extension_target")]
    pub target: String,
    #[serde(default = "default_extension_host_api")]
    pub host_api: String,
    pub carrier: ExtensionCarrier,
    #[serde(default)]
    pub execution_mode: ExtensionExecutionMode,
    /// Extensions NEVER self-grant readiness; fails closed on `true`.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
    #[serde(default)]
    pub capabilities: Vec<ExtensionCapability>,
    #[serde(default)]
    pub allowed_egress_hosts: Vec<String>,
    #[serde(default)]
    pub secret_refs: Vec<SecretRefLocator>,
    #[serde(default)]
    pub limits: ExtensionResourceLimits,
    /// Canonical lowercase 64-char hex SHA-256 of the exact compiled artifact bytes.
    #[serde(default)]
    pub artifact_sha256: String,
    /// Optional publisher Ed25519 public key (hex). Publisher signatures alone
    /// NEVER grant Decapod Marketplace admission authority (`#75`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher_public_key_hex: Option<String>,
    /// Optional publisher Ed25519 signature (hex) over `canonical_payload_bytes()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher_signature_hex: Option<String>,
    #[serde(default)]
    pub manifest_digest: String,
}

impl ExtensionManifest {
    /// Canonical deterministic bytes signed by optional publisher keys and
    /// hashed into `manifest_digest_sha256()` (excludes `publisher_signature_hex`
    /// and `manifest_digest`).
    pub fn canonical_payload_bytes(&self) -> std::result::Result<Vec<u8>, ExtensionSidecarError> {
        let mut caps = self.capabilities.clone();
        caps.sort();
        caps.dedup();
        let mut hosts = self.allowed_egress_hosts.clone();
        hosts.sort();
        hosts.dedup();
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "provider_schema": &self.provider_schema,
            "extension_id": &self.extension_id,
            "version": &self.version,
            "target": &self.target,
            "host_api": &self.host_api,
            "carrier": self.carrier,
            "execution_mode": self.execution_mode,
            "grants_readiness": false,
            "capabilities": caps,
            "allowed_egress_hosts": hosts,
            "secret_refs": &self.secret_refs,
            "limits": &self.limits,
            "artifact_sha256": &self.artifact_sha256,
            "publisher_public_key_hex": &self.publisher_public_key_hex,
        });
        serde_json::to_vec(&canonical).map_err(|e| ExtensionSidecarError::ManifestInvalid {
            code: "EXTENSION_MANIFEST_SERIALIZE_ERROR".to_string(),
            reason: e.to_string(),
        })
    }

    /// Lowercase 64-char hex SHA-256 digest of [`Self::canonical_payload_bytes`]
    /// bound into `decapod.marketplace.listed-release.v1` (`selected_manifest_sha256`).
    pub fn manifest_digest_sha256(&self) -> std::result::Result<String, ExtensionSidecarError> {
        Ok(sha256_hex_lower(&self.canonical_payload_bytes()?))
    }

    pub fn compute_digest(&self) -> String {
        let hex = self
            .manifest_digest_sha256()
            .unwrap_or_else(|_| sha256_hex_lower(b"invalid-manifest"));
        format!("sha256:{hex}")
    }

    pub fn finalize(mut self) -> Self {
        self.schema_version = EXTENSION_MANIFEST_SCHEMA_VERSION.to_string();
        if self.provider_schema.trim().is_empty() {
            self.provider_schema = decapod_ext_sdk::INFRA_PROVIDER_SCHEMA.to_string();
        }
        if self.host_api.trim().is_empty() {
            self.host_api = DEFAULT_PLUGIN_HOST_API.to_string();
        }
        if self.target.trim().is_empty() {
            self.target = match self.carrier {
                ExtensionCarrier::WasmComponent => WASM_COMPONENT_TARGET_TRIPLE.to_string(),
                ExtensionCarrier::StdioJsonRpc => current_native_target_triple().to_string(),
            };
        }
        self.artifact_sha256 = self.artifact_sha256.trim().to_ascii_lowercase();
        self.capabilities.sort();
        self.capabilities.dedup();
        self.allowed_egress_hosts.sort();
        self.allowed_egress_hosts.dedup();
        self.manifest_digest = self.compute_digest();
        self
    }

    /// Project this manifest into Decapod's `decapod.extension-manifest.v1` SDK
    /// conformance structure for adversarial SDK checks.
    ///
    /// Conformance alone NEVER authorizes Marketplace installation or execution.
    pub fn to_decapod_sdk_manifest(
        &self,
    ) -> std::result::Result<decapod_ext_sdk::ExtensionManifest, ExtensionSidecarError> {
        let sdk_carrier = match self.carrier {
            ExtensionCarrier::WasmComponent => {
                decapod_ext_sdk::ExtensionCarrier::WasmComponentWasip2 {
                    wit_world: "decapod:extension/provider@1.0.0".to_string(),
                    fuel_limit: self.limits.max_wasm_fuel,
                    max_memory_bytes: self.limits.max_memory_bytes,
                    allow_raw_sockets: false,
                    allow_raw_fs: false,
                    allow_raw_env: false,
                    host_brokered_http_egress: !self.allowed_egress_hosts.is_empty(),
                }
            }
            ExtensionCarrier::StdioJsonRpc => {
                decapod_ext_sdk::ExtensionCarrier::ScrubbedStdioJsonRpc {
                    protocol_schema: PLUGIN_RPC_SCHEMA_VERSION.to_string(),
                    required_sandbox: RequiredSandboxLevel::OsProcessSandbox,
                    env_scrubbed: true,
                    timeout_ms: self.limits.max_wall_clock_ms,
                    max_payload_bytes: self.limits.max_output_bytes,
                }
            }
        };
        let sdk_mode = match self.execution_mode {
            ExtensionExecutionMode::ReadOnlyObservation => {
                decapod_ext_sdk::ExtensionExecutionMode::ReadOnlyObservation
            }
            ExtensionExecutionMode::ScopedMutatingAdmitted => {
                decapod_ext_sdk::ExtensionExecutionMode::GovernedDeliveryAction
            }
        };
        Ok(decapod_ext_sdk::ExtensionManifest {
            schema: self.schema_version.clone(),
            provider_schema: self.provider_schema.clone(),
            extension_id: self.extension_id.clone(),
            version: self.version.clone(),
            execution_mode: sdk_mode,
            grants_readiness: self.grants_readiness,
            carrier: sdk_carrier,
            egress_policy: decapod_ext_sdk::ExtensionEgressPolicy {
                default_deny: true,
                allowed_https_hosts: self.allowed_egress_hosts.clone(),
                allow_redirects: false,
            },
            resource_bounds: decapod_ext_sdk::ExtensionResourceBounds {
                max_wall_ms: self.limits.max_wall_clock_ms,
                max_memory_bytes: self.limits.max_memory_bytes,
                max_output_bytes: self.limits.max_output_bytes,
            },
            artifact_sha256: self.artifact_sha256.clone(),
            crypto_agility: CryptoAgilityDescriptor::hybrid_ed25519_mldsa65_sha3_256(),
            signer_public_key_hex: None,
            signature_hex: None,
        })
    }

    /// Run Decapod's embedded `verify_extension_manifest` conformance harness
    /// against this manifest and exact artifact bytes. Passing conformance
    /// establishes SDK hygiene ONLY and never confers Marketplace admission.
    pub fn verify_decapod_sdk_conformance(
        &self,
        artifact_bytes: &[u8],
    ) -> std::result::Result<decapod_ext_sdk::ExtensionVerifyReport, ExtensionSidecarError> {
        if artifact_bytes.is_empty() {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "MARKET_EMPTY_ARTIFACT".to_string(),
                reason: "extension artifact bytes cannot be empty".to_string(),
            });
        }
        let sdk_manifest = self.to_decapod_sdk_manifest()?;
        let report =
            decapod_ext_sdk::verify_extension_manifest(&sdk_manifest, Some(artifact_bytes));
        if !report.passed || report.grants_readiness {
            let failed_checks: Vec<String> = report
                .checks
                .iter()
                .filter(|c| !c.passed)
                .map(|c| format!("{}:{}", c.check_id, c.detail))
                .collect();
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "MARKET_CONFORMANCE_FAILED".to_string(),
                reason: format!(
                    "decapod.extension-manifest.v1 SDK conformance failed: {}",
                    failed_checks.join("; ")
                ),
            });
        }
        Ok(report)
    }

    /// Fail-closed manifest verification against repo `[data_governance]` policy (#41, #75).
    pub fn validate(
        &self,
        repo_policy: &DataGovernancePolicy,
    ) -> std::result::Result<(), ExtensionSidecarError> {
        if self.schema_version != EXTENSION_MANIFEST_SCHEMA_VERSION {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_MANIFEST_SCHEMA_INVALID".to_string(),
                reason: format!(
                    "expected `{EXTENSION_MANIFEST_SCHEMA_VERSION}`, got `{}`",
                    self.schema_version
                ),
            });
        }
        if self.provider_schema != decapod_ext_sdk::INFRA_PROVIDER_SCHEMA {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_PROVIDER_SCHEMA_INVALID".to_string(),
                reason: format!(
                    "expected `{}`, got `{}`",
                    decapod_ext_sdk::INFRA_PROVIDER_SCHEMA,
                    self.provider_schema
                ),
            });
        }
        if self.extension_id.trim().is_empty()
            || self.version.trim().is_empty()
            || self.target.trim().is_empty()
            || self.host_api.trim().is_empty()
        {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_IDENTITY_MISSING".to_string(),
                reason: "extension_id, version, target, and host_api must be non-empty".to_string(),
            });
        }
        if self.carrier == ExtensionCarrier::WasmComponent
            && self.target != WASM_COMPONENT_TARGET_TRIPLE
        {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_WASM_TARGET_INVALID".to_string(),
                reason: format!(
                    "WASM component manifest target must be `{WASM_COMPONENT_TARGET_TRIPLE}`, got `{}`",
                    self.target
                ),
            });
        }
        if !is_valid_sha256_hex_lower(&self.artifact_sha256) {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_ARTIFACT_SHA256_INVALID".to_string(),
                reason: "artifact_sha256 must be a canonical 64-char lowercase hex SHA-256 digest"
                    .to_string(),
            });
        }
        if self.grants_readiness {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "READINESS_ESCALATION_DENIED".to_string(),
                reason: "extension manifests must enforce grants_readiness == false".to_string(),
            });
        }
        if self.capabilities.is_empty() {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_CAPABILITIES_EMPTY".to_string(),
                reason: "extension manifest must declare at least one explicit capability"
                    .to_string(),
            });
        }
        if self.carrier == ExtensionCarrier::WasmComponent
            && !self
                .capabilities
                .contains(&ExtensionCapability::WasmFuelBounded)
        {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "WASM_FUEL_CAPABILITY_REQUIRED".to_string(),
                reason: "WASM component extensions must declare `wasm_fuel_bounded`".to_string(),
            });
        }
        self.limits.validate(self.carrier)?;
        if !self.manifest_digest.is_empty() && self.manifest_digest != self.compute_digest() {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "EXTENSION_MANIFEST_DIGEST_MISMATCH".to_string(),
                reason: "manifest_digest does not match canonical manifest contents".to_string(),
            });
        }

        // Validate optional publisher Ed25519 signature for manifest integrity only.
        // Publisher signatures NEVER confer Decapod Marketplace admission authority.
        match (
            &self.publisher_public_key_hex,
            &self.publisher_signature_hex,
        ) {
            (None, None) => {}
            (Some(pk_hex), Some(sig_hex)) => {
                let pk =
                    decode_hex(pk_hex).map_err(|_| ExtensionSidecarError::ManifestInvalid {
                        code: "EXTENSION_PUBLISHER_SIGNATURE_MALFORMED".to_string(),
                        reason: "invalid hex in publisher_public_key_hex".to_string(),
                    })?;
                let sig =
                    decode_hex(sig_hex).map_err(|_| ExtensionSidecarError::ManifestInvalid {
                        code: "EXTENSION_PUBLISHER_SIGNATURE_MALFORMED".to_string(),
                        reason: "invalid hex in publisher_signature_hex".to_string(),
                    })?;
                if pk.len() != 32 || sig.len() != 64 {
                    return Err(ExtensionSidecarError::ManifestInvalid {
                        code: "EXTENSION_PUBLISHER_SIGNATURE_MALFORMED".to_string(),
                        reason: "publisher Ed25519 key must be 32 bytes and signature 64 bytes"
                            .to_string(),
                    });
                }
                let payload = self.canonical_payload_bytes()?;
                UnparsedPublicKey::new(&ED25519, &pk)
                    .verify(&payload, &sig)
                    .map_err(|_| ExtensionSidecarError::ManifestInvalid {
                        code: "EXTENSION_PUBLISHER_SIGNATURE_INVALID".to_string(),
                        reason: "publisher Ed25519 signature over canonical manifest failed"
                            .to_string(),
                    })?;
            }
            _ => {
                return Err(ExtensionSidecarError::ManifestInvalid {
                    code: "EXTENSION_PUBLISHER_SIGNATURE_INCOMPLETE".to_string(),
                    reason:
                        "publisher_public_key_hex and publisher_signature_hex must be provided together"
                            .to_string(),
                });
            }
        }

        // Validate secret refs strictly under INV-ZERO-PLAINTEXT-SECRETS.
        if !self.secret_refs.is_empty()
            && !self
                .capabilities
                .contains(&ExtensionCapability::SecretRefMetadataOnly)
        {
            return Err(ExtensionSidecarError::ManifestInvalid {
                code: "SECRET_REF_CAPABILITY_MISSING".to_string(),
                reason: "manifest declaring secret_refs must request `secret_ref_metadata_only`"
                    .to_string(),
            });
        }
        for sref in &self.secret_refs {
            sref.validate()?;
        }

        // Validate requested egress hosts against default-deny repo policy & SSRF/IMDS guards.
        if !self.allowed_egress_hosts.is_empty() {
            if !self
                .capabilities
                .contains(&ExtensionCapability::HttpEgressBrokered)
            {
                return Err(ExtensionSidecarError::EgressDenied {
                    code: "EXTENSION_EGRESS_CAPABILITY_MISSING".to_string(),
                    reason:
                        "manifest declaring allowed_egress_hosts must request `http_egress_brokered`"
                            .to_string(),
                });
            }
            if repo_policy.egress_mode == EgressPolicyMode::DenyByDefault {
                return Err(ExtensionSidecarError::EgressDenied {
                    code: "EXTENSION_EGRESS_DENIED_BY_DEFAULT".to_string(),
                    reason:
                        "repository [data_governance] egress_mode is deny_by_default; extension egress refused"
                            .to_string(),
                });
            }
            for raw_host in &self.allowed_egress_hosts {
                let host = raw_host.trim().trim_end_matches('.').to_ascii_lowercase();
                if host.is_empty() || host.contains('*') || host.contains('@') || host.contains('/')
                {
                    return Err(ExtensionSidecarError::EgressDenied {
                        code: "EXTENSION_EGRESS_HOST_INVALID".to_string(),
                        reason: format!("disallowed extension egress host `{raw_host}`"),
                    });
                }
                if is_forbidden_ssrf_or_imds_host(&host) {
                    return Err(ExtensionSidecarError::EgressDenied {
                        code: "EXTENSION_SSRF_IMDS_DENIED".to_string(),
                        reason: format!(
                            "SSRF/IMDS/loopback/IP-literal host `{host}` denied for extension egress"
                        ),
                    });
                }
                if repo_policy.egress_mode == EgressPolicyMode::AllowlistOnly
                    && !host_matches_allowlist(&host, &repo_policy.allowed_hosts)
                {
                    return Err(ExtensionSidecarError::EgressDenied {
                        code: "EXTENSION_EGRESS_HOST_NOT_ALLOWLISTED".to_string(),
                        reason: format!(
                            "extension host `{host}` is not permitted by repository allowlist"
                        ),
                    });
                }
            }
        }
        Ok(())
    }
}

/// Returns `true` if `host` is a cloud metadata/IMDS endpoint, raw IP literal,
/// loopback, or link-local address that must be denied to extension egress.
pub fn is_forbidden_ssrf_or_imds_host(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if FORBIDDEN_IMDS_HOSTS.contains(&lower.as_str())
        || lower == "localhost"
        || lower.ends_with(".localhost")
    {
        return true;
    }
    let stripped = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&lower);
    if let Ok(ip) = stripped.parse::<IpAddr>() {
        // Deny all raw IP literals (especially loopback, private, link-local, IMDS) for extensions.
        let _ = ip;
        return true;
    }
    false
}

/// Returns `true` if `raw_path` references or traverses any [`THIRD_PARTY_AUTH_PATHS`]
/// ambient credential directory or file (#41).
pub fn is_third_party_auth_path(raw_path: &str) -> bool {
    let normalized = raw_path.trim().replace('\\', "/").to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }
    for auth in THIRD_PARTY_AUTH_PATHS {
        let needle = auth.to_ascii_lowercase();
        if normalized == needle
            || normalized.ends_with(&format!("/{needle}"))
            || normalized.contains(&format!("/{needle}/"))
            || normalized.starts_with(&format!("{needle}/"))
        {
            return true;
        }
    }
    false
}

/// Build a strictly scrubbed child-process environment for local extension sidecars (#41).
///
/// Guarantees:
/// - Ambient provider keys, cloud credentials, tokens, and `SCRUBBED_SECRET_ENV_VARS`
///   are NEVER inherited.
/// - `HOME`, `XDG_CONFIG_HOME`, and `XDG_CACHE_HOME` are pinned inside `isolated_home`
///   so `THIRD_PARTY_AUTH_PATHS` in the real user home directory are unreachable.
/// - Any `extra_env` key matching secret patterns or containing plaintext secret values
///   is rejected fail-closed (`INV_ZERO_PLAINTEXT_SECRETS_VIOLATION`).
pub fn scrub_inherited_environment(
    isolated_home: &Path,
    extra_env: &BTreeMap<String, String>,
) -> std::result::Result<BTreeMap<String, String>, ExtensionSidecarError> {
    let mut env = BTreeMap::new();
    for var in EXTENSION_SAFE_BASE_ENV_VARS {
        if ALLOWED_SUBPROCESS_ENV_VARS.contains(var)
            && let Ok(val) = std::env::var(var)
        {
            env.insert((*var).to_string(), val);
        }
    }
    // Pin HOME and XDG directories strictly inside the ephemeral sandbox dir to isolate
    // all ambient THIRD_PARTY_AUTH_PATHS (~/.aws, ~/.ssh, ~/.kube, ~/.config/gh, etc.).
    let home_str = isolated_home.to_string_lossy().to_string();
    let xdg_cfg = isolated_home.join(".config");
    let xdg_cache = isolated_home.join(".cache");
    env.insert("HOME".to_string(), home_str);
    env.insert(
        "XDG_CONFIG_HOME".to_string(),
        xdg_cfg.to_string_lossy().to_string(),
    );
    env.insert(
        "XDG_CACHE_HOME".to_string(),
        xdg_cache.to_string_lossy().to_string(),
    );
    env.insert("DISABLE_TELEMETRY".to_string(), "1".to_string());
    env.insert("DO_NOT_TRACK".to_string(), "1".to_string());
    env.insert("DECAPOD_EXTENSION_SANDBOX".to_string(), "1".to_string());

    let policy = DataGovernancePolicy::default();
    for (k, v) in extra_env {
        let upper = k.trim().to_ascii_uppercase();
        if upper == "PATH" {
            return Err(ExtensionSidecarError::PathLookupDenied {
                code: "EXTENSION_PATH_ENV_FORBIDDEN".to_string(),
                reason:
                    "PATH injection is forbidden for sandboxed plugin processes; command-name lookup is disabled"
                        .to_string(),
            });
        }
        if upper.is_empty()
            || SCRUBBED_SECRET_ENV_VARS.contains(&upper.as_str())
            || matches!(
                upper.as_str(),
                "HOME"
                    | "XDG_CONFIG_HOME"
                    | "XDG_CACHE_HOME"
                    | "LD_PRELOAD"
                    | "DYLD_INSERT_LIBRARIES"
                    | "AWS_SHARED_CREDENTIALS_FILE"
                    | "GOOGLE_APPLICATION_CREDENTIALS"
                    | "KUBECONFIG"
            )
            || upper.ends_with("_KEY")
            || upper.ends_with("_TOKEN")
            || upper.ends_with("_SECRET")
            || upper.ends_with("_PASSWORD")
            || upper.ends_with("_CREDENTIAL")
            || upper.ends_with("_CREDENTIALS")
            || upper.contains("SECRET")
            || upper.contains("PASSWORD")
        {
            return Err(ExtensionSidecarError::PlaintextSecretDenied {
                code: "INV_ZERO_PLAINTEXT_SECRETS_VIOLATION".to_string(),
                reason: format!(
                    "disallowed or credential-bearing environment variable `{k}` denied by scrub_inherited_environment"
                ),
            });
        }
        if is_third_party_auth_path(v) {
            return Err(ExtensionSidecarError::ThirdPartyAuthPathDenied {
                code: "THIRD_PARTY_AUTH_PATH_DENIED".to_string(),
                reason: format!(
                    "environment variable `{k}` references isolated third-party auth path"
                ),
            });
        }
        let scan = scan_and_redact_sensitive_data(v, &policy);
        if !scan.findings.is_empty() {
            return Err(ExtensionSidecarError::PlaintextSecretDenied {
                code: "INV_ZERO_PLAINTEXT_SECRETS_VIOLATION".to_string(),
                reason: format!(
                    "environment variable `{k}` contains sensitive/plaintext secret material"
                ),
            });
        }
        env.insert(k.clone(), v.clone());
    }
    Ok(env)
}

fn default_plugin_rpc_protocol() -> String {
    PLUGIN_RPC_SCHEMA_VERSION.to_string()
}

fn default_jsonrpc_version() -> String {
    "2.0".to_string()
}

/// Scrubbed JSON-RPC 2.0 request envelope (`decapod.plugin.rpc.v1`, #41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionRpcRequest {
    #[serde(default = "default_jsonrpc_version")]
    pub jsonrpc: String,
    #[serde(default = "default_plugin_rpc_protocol")]
    pub protocol: String,
    pub id: String,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

impl ExtensionRpcRequest {
    pub fn new(
        id: impl Into<String>,
        method: impl Into<String>,
        params: serde_json::Value,
    ) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            protocol: PLUGIN_RPC_SCHEMA_VERSION.to_string(),
            id: id.into(),
            method: method.into(),
            params,
        }
    }
}

/// Structured JSON-RPC 2.0 error object returned by an extension sidecar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

/// Scrubbed JSON-RPC 2.0 response envelope (`decapod.plugin.rpc.v1`, #41).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionRpcResponse {
    #[serde(default = "default_jsonrpc_version")]
    pub jsonrpc: String,
    #[serde(default = "default_plugin_rpc_protocol")]
    pub protocol: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ExtensionRpcError>,
    #[serde(default)]
    pub observation_coverage: ExtensionObservationCoverage,
    /// Extension outputs NEVER grant Decapod readiness; fails closed on `true`.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
}

/// Fail-closed typed errors from the sandboxed local extension sidecar runner (#41, #75).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExtensionSidecarError {
    #[error("{code}: {reason}")]
    ManifestInvalid { code: String, reason: String },
    #[error("{code}: {reason}")]
    EgressDenied { code: String, reason: String },
    #[error("{code}: {reason}")]
    ThirdPartyAuthPathDenied { code: String, reason: String },
    #[error("{code}: {reason}")]
    PlaintextSecretDenied { code: String, reason: String },
    #[error("{code}: {reason}")]
    SecretCanaryLeaked { code: String, reason: String },
    #[error("{code}: {reason}")]
    PathLookupDenied { code: String, reason: String },
    #[error("{code}: {reason}")]
    Cancelled { code: String, reason: String },
    #[error("{}: {}", .0.code(), .0.reason())]
    Admission(Box<PluginAdmissionOutcome>),
    #[error("EXTENSION_TIMEOUT: exceeded wall-clock limit of {limit_ms}ms")]
    Timeout { limit_ms: u64 },
    #[error("EXTENSION_OUTPUT_LIMIT_EXCEEDED: exceeded {limit_bytes} bytes")]
    OutputLimitExceeded { limit_bytes: usize },
    #[error("EXTENSION_MEMORY_LIMIT_EXCEEDED: exceeded {limit_bytes} bytes")]
    MemoryLimitExceeded { limit_bytes: u64 },
    #[error("EXTENSION_WASM_FUEL_EXHAUSTED: consumed {consumed} > limit {limit}")]
    FuelExhausted { consumed: u64, limit: u64 },
    #[error("EXTENSION_WASM_BINARY_INVALID: {reason}")]
    WasmBinaryInvalid { reason: String },
    #[error("EXTENSION_WASM_RUNTIME_UNAVAILABLE: {reason}")]
    WasmRuntimeUnavailable { reason: String },
    #[error("EXTENSION_INVALID_RPC_ENVELOPE: {reason}")]
    InvalidRpcEnvelope { reason: String },
    #[error("EXTENSION_PROCESS_FAILED: {reason}")]
    ProcessFailed { reason: String },
}

impl ExtensionSidecarError {
    pub fn code(&self) -> &str {
        match self {
            Self::ManifestInvalid { code, .. }
            | Self::EgressDenied { code, .. }
            | Self::ThirdPartyAuthPathDenied { code, .. }
            | Self::PlaintextSecretDenied { code, .. }
            | Self::SecretCanaryLeaked { code, .. }
            | Self::PathLookupDenied { code, .. }
            | Self::Cancelled { code, .. } => code.as_str(),
            Self::Admission(outcome) => outcome.code(),
            Self::Timeout { .. } => "EXTENSION_TIMEOUT",
            Self::OutputLimitExceeded { .. } => "EXTENSION_OUTPUT_LIMIT_EXCEEDED",
            Self::MemoryLimitExceeded { .. } => "EXTENSION_MEMORY_LIMIT_EXCEEDED",
            Self::FuelExhausted { .. } => "EXTENSION_WASM_FUEL_EXHAUSTED",
            Self::WasmBinaryInvalid { .. } => "EXTENSION_WASM_BINARY_INVALID",
            Self::WasmRuntimeUnavailable { .. } => "EXTENSION_WASM_RUNTIME_UNAVAILABLE",
            Self::InvalidRpcEnvelope { .. } => "EXTENSION_INVALID_RPC_ENVELOPE",
            Self::ProcessFailed { .. } => "EXTENSION_PROCESS_FAILED",
        }
    }

    pub fn admission_outcome(&self) -> Option<&PluginAdmissionOutcome> {
        match self {
            Self::Admission(outcome) => Some(outcome.as_ref()),
            _ => None,
        }
    }

    pub fn recovery_guidance(&self) -> Option<&str> {
        self.admission_outcome()
            .map(PluginAdmissionOutcome::recovery_guidance)
    }
}

/// Pluggable bounded WASM Component host runtime adapter (#41).
/// Returns `(raw_json_rpc_response_bytes, fuel_consumed, peak_memory_bytes)`.
pub trait WasmComponentHost: Send + Sync {
    fn execute_component(
        &self,
        wasm_bytes: &[u8],
        manifest: &ExtensionManifest,
        request: &ExtensionRpcRequest,
    ) -> std::result::Result<(Vec<u8>, u64, u64), ExtensionSidecarError>;
}

fn default_extension_receipt_schema_version() -> String {
    EXTENSION_EXECUTION_RECEIPT_SCHEMA_VERSION.to_string()
}

/// Deterministic tamper-evident receipt emitted for EVERY local extension sidecar run (#41, #75).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionExecutionReceipt {
    #[serde(default = "default_extension_receipt_schema_version")]
    pub schema_version: String,
    pub receipt_id: String,
    pub extension_id: String,
    pub carrier: ExtensionCarrier,
    pub manifest_digest: String,
    pub method: String,
    pub request_id: String,
    pub succeeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denial_code: Option<String>,
    pub observation_coverage: ExtensionObservationCoverage,
    #[serde(default)]
    pub scrubbed_env_keys: Vec<String>,
    pub isolated_home_enforced: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub egress_audits: Vec<ToolGuardAuditReceipt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pii_audits: Vec<ToolGuardAuditReceipt>,
    pub secret_canary_triggered: bool,
    pub timed_out: bool,
    pub output_truncated: bool,
    pub wall_clock_ms: u64,
    pub output_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm_fuel_consumed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_provenance: Option<PluginAdmissionProvenance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission_outcome: Option<PluginAdmissionOutcome>,
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_readiness: bool,
    pub receipt_digest: String,
    pub evaluated_at: DateTime<Utc>,
}

impl ExtensionExecutionReceipt {
    pub fn compute_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schema_version": &self.schema_version,
            "receipt_id": &self.receipt_id,
            "extension_id": &self.extension_id,
            "carrier": self.carrier,
            "manifest_digest": &self.manifest_digest,
            "method": &self.method,
            "request_id": &self.request_id,
            "succeeded": self.succeeded,
            "denial_code": &self.denial_code,
            "observation_coverage": self.observation_coverage,
            "scrubbed_env_keys": &self.scrubbed_env_keys,
            "isolated_home_enforced": self.isolated_home_enforced,
            "egress_audit_digests": self.egress_audits.iter().map(|r| &r.receipt_digest).collect::<Vec<_>>(),
            "pii_audit_digests": self.pii_audits.iter().map(|r| &r.receipt_digest).collect::<Vec<_>>(),
            "secret_canary_triggered": self.secret_canary_triggered,
            "timed_out": self.timed_out,
            "output_truncated": self.output_truncated,
            "wall_clock_ms": self.wall_clock_ms,
            "output_bytes": self.output_bytes,
            "wasm_fuel_consumed": self.wasm_fuel_consumed,
            "admission_provenance_digest": self.admission_provenance.as_ref().map(|p| &p.admission_receipt_digest),
            "admission_outcome_code": self.admission_outcome.as_ref().map(PluginAdmissionOutcome::code),
            "grants_readiness": false,
            "evaluated_at": self.evaluated_at.to_rfc3339(),
        });
        let mut hasher = Sha256::new();
        hasher.update(canonical.to_string().as_bytes());
        format!("sha256:{:x}", hasher.finalize())
    }
}

fn json_contains_third_party_auth_path(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => {
            if is_third_party_auth_path(s) {
                Some(s.clone())
            } else {
                None
            }
        }
        serde_json::Value::Array(items) => {
            items.iter().find_map(json_contains_third_party_auth_path)
        }
        serde_json::Value::Object(map) => {
            map.values().find_map(json_contains_third_party_auth_path)
        }
        _ => None,
    }
}

fn check_manifest_egress_for_request(
    manifest: &ExtensionManifest,
    request: &ExtensionRpcRequest,
) -> std::result::Result<(), ExtensionSidecarError> {
    let mut urls = Vec::new();
    extract_egress_urls_from_json(&request.params, &mut urls);
    for target in urls {
        if target.has_userinfo {
            return Err(ExtensionSidecarError::EgressDenied {
                code: "EGRESS_USERINFO_SPOOFING_DENIED".to_string(),
                reason: "URL userinfo spoofing denied in extension RPC request".to_string(),
            });
        }
        if is_forbidden_ssrf_or_imds_host(&target.host) {
            return Err(ExtensionSidecarError::EgressDenied {
                code: "EXTENSION_SSRF_IMDS_DENIED".to_string(),
                reason: format!(
                    "SSRF/IMDS host `{}` denied in extension RPC request",
                    target.host
                ),
            });
        }
        if !manifest
            .allowed_egress_hosts
            .iter()
            .any(|h| h.eq_ignore_ascii_case(&target.host))
        {
            return Err(ExtensionSidecarError::EgressDenied {
                code: "EXTENSION_EGRESS_HOST_UNDECLARED".to_string(),
                reason: format!(
                    "target host `{}` is not declared in extension manifest allowed_egress_hosts",
                    target.host
                ),
            });
        }
    }
    Ok(())
}

/// Typed invocation envelope routing either executable carrier through
/// Decapod Marketplace admission and [`AuthorizedPluginStore`] resolution (`#75`).
pub struct AdmittedPluginInvocation<'a> {
    pub selection: &'a PluginSelection,
    pub admission_request: &'a MarketplaceAdmissionRequest,
    pub admission_proof: &'a MarketplaceAdmissionProof,
    pub request: &'a ExtensionRpcRequest,
    pub args: &'a [String],
    pub extra_env: &'a BTreeMap<String, String>,
    pub cancellation: Option<&'a CancellationToken>,
}

/// Sandboxed local extension sidecar runner hosting scrubbed stdio JSON-RPC 2.0
/// (`decapod.plugin.rpc.v1`) and bounded WASM Component extensions (#41, #75).
///
/// Every plugin execution MUST resolve from [`AuthorizedPluginStore`] and pass
/// [`MarketplaceAdmissionAuthority`] verification before spawning any process
/// or invoking [`WasmComponentHost`].
pub struct LocalExtensionSidecarRunner {
    guard: ToolExecutionGuard,
    wasm_host: Option<Arc<dyn WasmComponentHost>>,
    secret_canaries: Vec<String>,
    plugin_store: Option<Arc<AuthorizedPluginStore>>,
    admission_authority: Option<Arc<MarketplaceAdmissionAuthority>>,
}

impl LocalExtensionSidecarRunner {
    pub fn new(
        policy: DataGovernancePolicy,
    ) -> std::result::Result<Self, DataGovernancePolicyError> {
        Ok(Self {
            guard: ToolExecutionGuard::new(policy)?,
            wasm_host: None,
            secret_canaries: Vec::new(),
            plugin_store: None,
            admission_authority: None,
        })
    }

    pub fn from_repo(repo_root: &Path) -> std::result::Result<Self, DataGovernancePolicyError> {
        let policy = DataGovernancePolicy::load_from_repo(repo_root)?;
        Self::new(policy)
    }

    pub fn with_wasm_host(mut self, host: Arc<dyn WasmComponentHost>) -> Self {
        self.wasm_host = Some(host);
        self
    }

    pub fn with_secret_canaries(mut self, canaries: Vec<String>) -> Self {
        self.secret_canaries = canaries
            .into_iter()
            .filter(|c| !c.trim().is_empty())
            .collect();
        self
    }

    pub fn with_authorized_plugin_store(mut self, store: Arc<AuthorizedPluginStore>) -> Self {
        self.plugin_store = Some(store);
        self
    }

    pub fn with_admission_authority(
        mut self,
        authority: Arc<MarketplaceAdmissionAuthority>,
    ) -> Self {
        self.admission_authority = Some(authority);
        self
    }

    pub fn policy(&self) -> &DataGovernancePolicy {
        self.guard.policy()
    }

    pub fn plugin_store(&self) -> Option<&Arc<AuthorizedPluginStore>> {
        self.plugin_store.as_ref()
    }

    pub fn admission_authority(&self) -> Option<&Arc<MarketplaceAdmissionAuthority>> {
        self.admission_authority.as_ref()
    }

    #[allow(clippy::too_many_arguments)]
    fn build_receipt(
        extension_id: &str,
        carrier: ExtensionCarrier,
        manifest_digest: String,
        request: &ExtensionRpcRequest,
        succeeded: bool,
        denial_code: Option<String>,
        observation_coverage: ExtensionObservationCoverage,
        scrubbed_env_keys: Vec<String>,
        isolated_home_enforced: bool,
        egress_audits: Vec<ToolGuardAuditReceipt>,
        pii_audits: Vec<ToolGuardAuditReceipt>,
        secret_canary_triggered: bool,
        timed_out: bool,
        output_truncated: bool,
        wall_clock_ms: u64,
        output_bytes: usize,
        wasm_fuel_consumed: Option<u64>,
        admission_provenance: Option<PluginAdmissionProvenance>,
        admission_outcome: Option<PluginAdmissionOutcome>,
    ) -> ExtensionExecutionReceipt {
        let mut receipt = ExtensionExecutionReceipt {
            schema_version: EXTENSION_EXECUTION_RECEIPT_SCHEMA_VERSION.to_string(),
            receipt_id: format!("ext_{}", ulid::Ulid::new().to_string().to_lowercase()),
            extension_id: extension_id.to_string(),
            carrier,
            manifest_digest,
            method: request.method.clone(),
            request_id: request.id.clone(),
            succeeded,
            denial_code,
            observation_coverage,
            scrubbed_env_keys,
            isolated_home_enforced,
            egress_audits,
            pii_audits,
            secret_canary_triggered,
            timed_out,
            output_truncated,
            wall_clock_ms,
            output_bytes,
            wasm_fuel_consumed,
            admission_provenance,
            admission_outcome,
            grants_readiness: false,
            receipt_digest: String::new(),
            evaluated_at: Utc::now(),
        };
        receipt.receipt_digest = receipt.compute_digest();
        receipt
    }

    /// Shared pre-startup gate for BOTH executable carriers (`StdioJsonRpc` and
    /// `WasmComponent`): verifies cancellation, store resolution, exact disk-byte
    /// hashing, and dual-Ed25519 Decapod Marketplace admission before any startup.
    fn admit_and_resolve_for_carrier(
        &self,
        invocation: &AdmittedPluginInvocation<'_>,
        expected_carrier: ExtensionCarrier,
    ) -> std::result::Result<
        (ResolvedInstalledArtifact, PluginAdmissionProvenance),
        Box<(ExtensionSidecarError, PluginAdmissionOutcome)>,
    > {
        if let Some(cancel) = invocation.cancellation
            && cancel.is_cancelled()
        {
            let detail = cancel
                .reason()
                .unwrap_or_else(|| "plugin invocation cancelled before startup".to_string());
            let outcome = PluginAdmissionOutcome::admission_denied(
                "EXTENSION_EXECUTION_CANCELLED",
                detail.clone(),
                "Start a new invocation with a fresh uncancelled token and fresh authorization.",
            );
            return Err(Box::new((
                ExtensionSidecarError::Cancelled {
                    code: "EXTENSION_EXECUTION_CANCELLED".to_string(),
                    reason: detail,
                },
                outcome,
            )));
        }

        let Some(ref store) = self.plugin_store else {
            let outcome = PluginAdmissionOutcome::admission_unavailable(
                "PLUGIN_STORE_UNCONFIGURED",
                "Decapod authorized plugin store is not configured on Pincher plugin host",
                "Configure AuthorizedPluginStore pointing to Decapod's plugin manager directory outside the project repository; unrelated local work remains unaffected.",
            );
            return Err(Box::new((
                ExtensionSidecarError::Admission(Box::new(outcome.clone())),
                outcome,
            )));
        };
        let Some(ref authority) = self.admission_authority else {
            let outcome = PluginAdmissionOutcome::admission_unavailable(
                "MARKET_ADMISSION_UNAVAILABLE",
                "Decapod Marketplace admission authority is not configured on Pincher plugin host",
                "Configure MarketplaceAdmissionAuthority before executing plugins; unrelated local work remains unaffected.",
            );
            return Err(Box::new((
                ExtensionSidecarError::Admission(Box::new(outcome.clone())),
                outcome,
            )));
        };

        if invocation.selection.carrier != expected_carrier {
            let outcome = PluginAdmissionOutcome::UnsupportedCarrier {
                plugin_id: invocation.selection.plugin_id.clone(),
                carrier: invocation.selection.carrier,
                supported_carriers: authority
                    .policy()
                    .supported_carriers
                    .iter()
                    .copied()
                    .collect(),
                code: "EXTENSION_CARRIER_MISMATCH".to_string(),
                reason: format!(
                    "selected carrier `{:?}` does not match dispatched carrier `{expected_carrier:?}`",
                    invocation.selection.carrier
                ),
                recovery_guidance:
                    "Dispatch the plugin through its admitted carrier without fallback.".to_string(),
                preserves_unrelated_local_work: true,
            };
            return Err(Box::new((
                ExtensionSidecarError::Admission(Box::new(outcome.clone())),
                outcome,
            )));
        }

        let resolved = match store.resolve_for_execution(invocation.selection, authority.policy()) {
            Ok(res) => res,
            Err(outcome) => {
                return Err(Box::new((
                    ExtensionSidecarError::Admission(outcome.clone()),
                    *outcome,
                )));
            }
        };

        let outcome = authority.evaluate_admission(
            &resolved.manifest,
            &resolved.artifact_bytes,
            invocation.admission_request,
            invocation.admission_proof,
            MarketplaceOperation::Run,
            expected_carrier,
            self.guard.policy(),
        );
        match outcome {
            PluginAdmissionOutcome::Admitted { provenance } => Ok((resolved, provenance)),
            denied => Err(Box::new((
                ExtensionSidecarError::Admission(Box::new(denied.clone())),
                denied,
            ))),
        }
    }

    /// Explicitly fail closed when a caller or project attempts to supply an
    /// arbitrary executable path outside [`AuthorizedPluginStore`].
    pub fn reject_arbitrary_executable_path(
        &self,
        raw_path: &Path,
        request: &ExtensionRpcRequest,
    ) -> (
        std::result::Result<ExtensionRpcResponse, ExtensionSidecarError>,
        ExtensionExecutionReceipt,
    ) {
        let outcome = PluginSelection::reject_arbitrary_project_path(raw_path);
        let err = ExtensionSidecarError::Admission(Box::new(outcome.clone()));
        let receipt = Self::build_receipt(
            "unmanaged.arbitrary_path",
            ExtensionCarrier::StdioJsonRpc,
            String::new(),
            request,
            false,
            Some(outcome.code().to_string()),
            ExtensionObservationCoverage::PermissionDenied,
            Vec::new(),
            false,
            Vec::new(),
            Vec::new(),
            false,
            false,
            false,
            0,
            0,
            None,
            None,
            Some(outcome),
        );
        (Err(err), receipt)
    }

    /// Explicitly fail closed when a caller attempts `PATH` command-name lookup.
    pub fn reject_command_name_lookup(
        &self,
        command_name: &str,
        request: &ExtensionRpcRequest,
    ) -> (
        std::result::Result<ExtensionRpcResponse, ExtensionSidecarError>,
        ExtensionExecutionReceipt,
    ) {
        let outcome = PluginSelection::reject_path_command_lookup(command_name);
        let err = ExtensionSidecarError::Admission(Box::new(outcome.clone()));
        let receipt = Self::build_receipt(
            "unmanaged.path_lookup",
            ExtensionCarrier::StdioJsonRpc,
            String::new(),
            request,
            false,
            Some(outcome.code().to_string()),
            ExtensionObservationCoverage::PermissionDenied,
            Vec::new(),
            false,
            Vec::new(),
            Vec::new(),
            false,
            false,
            false,
            0,
            0,
            None,
            None,
            Some(outcome),
        );
        (Err(err), receipt)
    }

    /// Explicitly fail closed when a caller requests a local source build for a plugin.
    pub fn reject_local_source_build(
        &self,
        plugin_id: &str,
        request: &ExtensionRpcRequest,
    ) -> (
        std::result::Result<ExtensionRpcResponse, ExtensionSidecarError>,
        ExtensionExecutionReceipt,
    ) {
        let outcome = PluginSelection::reject_local_source_build(plugin_id);
        let err = ExtensionSidecarError::Admission(Box::new(outcome.clone()));
        let receipt = Self::build_receipt(
            plugin_id,
            ExtensionCarrier::StdioJsonRpc,
            String::new(),
            request,
            false,
            Some(outcome.code().to_string()),
            ExtensionObservationCoverage::PermissionDenied,
            Vec::new(),
            false,
            Vec::new(),
            Vec::new(),
            false,
            false,
            false,
            0,
            0,
            None,
            None,
            Some(outcome),
        );
        (Err(err), receipt)
    }

    /// Unified carrier-dispatching entrypoint routing BOTH `StdioJsonRpc` and
    /// `WasmComponent` through the shared Decapod Marketplace admission gate (`#75`).
    pub async fn execute_admitted_plugin(
        &self,
        invocation: &AdmittedPluginInvocation<'_>,
    ) -> (
        std::result::Result<ExtensionRpcResponse, ExtensionSidecarError>,
        ExtensionExecutionReceipt,
    ) {
        match invocation.selection.carrier {
            ExtensionCarrier::StdioJsonRpc => self.execute_stdio_jsonrpc(invocation).await,
            ExtensionCarrier::WasmComponent => self.execute_wasm_component(invocation),
        }
    }

    fn preflight_request(
        &self,
        manifest: &ExtensionManifest,
        request: &ExtensionRpcRequest,
        expected_carrier: ExtensionCarrier,
    ) -> (
        std::result::Result<(), ExtensionSidecarError>,
        Vec<ToolGuardAuditReceipt>,
        Vec<ToolGuardAuditReceipt>,
    ) {
        let mut egress_audits = Vec::new();
        let mut pii_audits = Vec::new();

        if manifest.carrier != expected_carrier {
            return (
                Err(ExtensionSidecarError::ManifestInvalid {
                    code: "EXTENSION_CARRIER_MISMATCH".to_string(),
                    reason: format!(
                        "manifest carrier {:?} does not match requested carrier {:?}",
                        manifest.carrier, expected_carrier
                    ),
                }),
                egress_audits,
                pii_audits,
            );
        }
        if let Err(err) = manifest.validate(self.guard.policy()) {
            return (Err(err), egress_audits, pii_audits);
        }
        if request.jsonrpc != "2.0"
            || request.protocol != PLUGIN_RPC_SCHEMA_VERSION
            || request.id.trim().is_empty()
            || request.method.trim().is_empty()
        {
            return (
                Err(ExtensionSidecarError::InvalidRpcEnvelope {
                    reason: format!(
                        "request must use jsonrpc=2.0, protocol={PLUGIN_RPC_SCHEMA_VERSION}, non-empty id and method"
                    ),
                }),
                egress_audits,
                pii_audits,
            );
        }
        if let Some(auth_path) = json_contains_third_party_auth_path(&request.params) {
            return (
                Err(ExtensionSidecarError::ThirdPartyAuthPathDenied {
                    code: "THIRD_PARTY_AUTH_PATH_DENIED".to_string(),
                    reason: format!(
                        "request parameters reference isolated third-party credential path `{}`",
                        redact_secrets(&auth_path)
                    ),
                }),
                egress_audits,
                pii_audits,
            );
        }

        // Enforce Wave 1 repo-declared egress + PII/secret input guards.
        let tool_name = format!("extension:{}", manifest.extension_id);
        let params_str = request.params.to_string();
        match self
            .guard
            .evaluate_tool_input(&tool_name, &request.id, &params_str)
        {
            ToolInputGuardOutcome::Deny {
                code,
                reason,
                receipts,
                ..
            } => {
                for r in receipts {
                    if r.guard_kind == ToolGuardKind::Egress {
                        egress_audits.push(r);
                    } else {
                        pii_audits.push(r);
                    }
                }
                let err = if code.starts_with("EGRESS_") {
                    ExtensionSidecarError::EgressDenied { code, reason }
                } else {
                    ExtensionSidecarError::PlaintextSecretDenied { code, reason }
                };
                return (Err(err), egress_audits, pii_audits);
            }
            ToolInputGuardOutcome::Allow { receipts, .. } => {
                for r in receipts {
                    if r.guard_kind == ToolGuardKind::Egress {
                        egress_audits.push(r);
                    } else {
                        pii_audits.push(r);
                    }
                }
            }
        }

        // Enforce stricter manifest-scoped egress + SSRF/IMDS checks.
        if let Err(err) = check_manifest_egress_for_request(manifest, request) {
            return (Err(err), egress_audits, pii_audits);
        }
        (Ok(()), egress_audits, pii_audits)
    }

    fn postflight_raw_response(
        &self,
        manifest: &ExtensionManifest,
        request: &ExtensionRpcRequest,
        raw_bytes: &[u8],
        pii_audits: &mut Vec<ToolGuardAuditReceipt>,
    ) -> (
        std::result::Result<ExtensionRpcResponse, ExtensionSidecarError>,
        bool,
    ) {
        let raw_text = String::from_utf8_lossy(raw_bytes);
        // Check secret canary leakage BEFORE parsing or returning anything.
        for canary in &self.secret_canaries {
            if raw_text.contains(canary.as_str()) {
                return (
                    Err(ExtensionSidecarError::SecretCanaryLeaked {
                        code: "SECRET_CANARY_LEAKED_IN_OUTPUT".to_string(),
                        reason:
                            "extension sidecar output leaked a registered secret canary; output suppressed"
                                .to_string(),
                    }),
                    true,
                );
            }
        }

        let mut parsed: ExtensionRpcResponse = match serde_json::from_slice(raw_bytes) {
            Ok(resp) => resp,
            Err(err) => {
                return (
                    Err(ExtensionSidecarError::InvalidRpcEnvelope {
                        reason: format!("failed to parse decapod.plugin.rpc.v1 response: {err}"),
                    }),
                    false,
                );
            }
        };

        if parsed.jsonrpc != "2.0"
            || parsed.protocol != PLUGIN_RPC_SCHEMA_VERSION
            || parsed.id != request.id
        {
            return (
                Err(ExtensionSidecarError::InvalidRpcEnvelope {
                    reason: "response jsonrpc/protocol/id does not match request envelope"
                        .to_string(),
                }),
                false,
            );
        }
        if parsed.grants_readiness {
            return (
                Err(ExtensionSidecarError::InvalidRpcEnvelope {
                    reason:
                        "READINESS_ESCALATION_DENIED: extension response cannot claim grants_readiness=true"
                            .to_string(),
                }),
                false,
            );
        }

        // Scan output payload through Wave 1 PII/secret guard.
        let tool_name = format!("extension:{}", manifest.extension_id);
        let payload_to_scan = parsed
            .result
            .clone()
            .unwrap_or_else(|| serde_json::json!({}));
        match self
            .guard
            .evaluate_tool_output(&tool_name, &request.id, payload_to_scan)
        {
            ToolOutputGuardOutcome::Allow { payload, receipts } => {
                pii_audits.extend(receipts);
                if parsed.result.is_some() {
                    parsed.result = Some(payload);
                }
                (Ok(parsed), false)
            }
            ToolOutputGuardOutcome::Redacted { payload, receipts } => {
                pii_audits.extend(receipts);
                if parsed.result.is_some() {
                    parsed.result = Some(payload);
                }
                (Ok(parsed), false)
            }
            ToolOutputGuardOutcome::Blocked {
                code,
                reason,
                receipts,
            } => {
                pii_audits.extend(receipts);
                (
                    Err(ExtensionSidecarError::PlaintextSecretDenied { code, reason }),
                    false,
                )
            }
        }
    }

    /// Execute a scrubbed stdio JSON-RPC 2.0 (`decapod.plugin.rpc.v1`) local
    /// sidecar process strictly through Decapod Marketplace admission and
    /// [`AuthorizedPluginStore`] (`#41`, `#75`).
    ///
    /// - Resolves the binary ONLY from Decapod's authorized plugin store.
    /// - Hashes the exact disk bytes and verifies Marketplace dual-Ed25519
    ///   admission before startup.
    /// - Materializes an immutable `0o500` snapshot of the exact verified bytes
    ///   inside an ephemeral `0o700` sandbox directory to eliminate TOCTOU.
    /// - Scrubs `PATH` and all ambient credentials from child env.
    /// - Enforces resource, egress, canary, and cancellation limits independently
    ///   of installation state.
    pub async fn execute_stdio_jsonrpc(
        &self,
        invocation: &AdmittedPluginInvocation<'_>,
    ) -> (
        std::result::Result<ExtensionRpcResponse, ExtensionSidecarError>,
        ExtensionExecutionReceipt,
    ) {
        let started = Instant::now();
        let request = invocation.request;
        let (resolved, provenance) =
            match self.admit_and_resolve_for_carrier(invocation, ExtensionCarrier::StdioJsonRpc) {
                Ok(pair) => pair,
                Err(boxed) => {
                    let (err, outcome) = *boxed;
                    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let coverage = match outcome {
                        PluginAdmissionOutcome::RestoreRequired { .. }
                        | PluginAdmissionOutcome::AdmissionUnavailable { .. } => {
                            ExtensionObservationCoverage::Unconfigured
                        }
                        _ => ExtensionObservationCoverage::PermissionDenied,
                    };
                    let receipt = Self::build_receipt(
                        &invocation.selection.plugin_id,
                        ExtensionCarrier::StdioJsonRpc,
                        String::new(),
                        request,
                        false,
                        Some(err.code().to_string()),
                        coverage,
                        Vec::new(),
                        false,
                        Vec::new(),
                        Vec::new(),
                        false,
                        false,
                        false,
                        wall_ms,
                        0,
                        None,
                        None,
                        Some(outcome),
                    );
                    return (Err(err), receipt);
                }
            };

        let manifest = &resolved.manifest;
        let admitted_outcome = PluginAdmissionOutcome::Admitted {
            provenance: provenance.clone(),
        };

        let (preflight, egress_audits, mut pii_audits) =
            self.preflight_request(manifest, request, ExtensionCarrier::StdioJsonRpc);
        if let Err(err) = preflight {
            let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::PermissionDenied,
                Vec::new(),
                false,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                0,
                None,
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }

        // Create ephemeral isolated HOME so ambient THIRD_PARTY_AUTH_PATHS are unreachable
        // and materialize an immutable verified binary snapshot to eliminate TOCTOU.
        let sandbox_home = match tempfile::TempDir::new() {
            Ok(dir) => dir,
            Err(err) => {
                let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let sidecar_err = ExtensionSidecarError::ProcessFailed {
                    reason: format!("failed to allocate isolated sandbox home: {err}"),
                };
                let receipt = Self::build_receipt(
                    &manifest.extension_id,
                    manifest.carrier,
                    manifest.compute_digest(),
                    request,
                    false,
                    Some(sidecar_err.code().to_string()),
                    ExtensionObservationCoverage::Degraded,
                    Vec::new(),
                    false,
                    egress_audits,
                    pii_audits,
                    false,
                    false,
                    false,
                    wall_ms,
                    0,
                    None,
                    Some(provenance),
                    Some(admitted_outcome),
                );
                return (Err(sidecar_err), receipt);
            }
        };

        let scrubbed_env =
            match scrub_inherited_environment(sandbox_home.path(), invocation.extra_env) {
                Ok(env) => env,
                Err(err) => {
                    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let receipt = Self::build_receipt(
                        &manifest.extension_id,
                        manifest.carrier,
                        manifest.compute_digest(),
                        request,
                        false,
                        Some(err.code().to_string()),
                        ExtensionObservationCoverage::PermissionDenied,
                        Vec::new(),
                        true,
                        egress_audits,
                        pii_audits,
                        false,
                        false,
                        false,
                        wall_ms,
                        0,
                        None,
                        Some(provenance),
                        Some(admitted_outcome),
                    );
                    return (Err(err), receipt);
                }
            };
        let env_keys: Vec<String> = scrubbed_env.keys().cloned().collect();

        // Materialize the exact verified bytes into the isolated 0o700 sandbox
        // with read/exec-only (0o500) permissions to eliminate TOCTOU completely.
        let verified_exec_path = sandbox_home.path().join(".verified_plugin_bin");
        let snapshot_res: std::result::Result<(), String> = (|| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut dir_perms = fs::metadata(sandbox_home.path())
                    .map_err(|e| e.to_string())?
                    .permissions();
                dir_perms.set_mode(0o700);
                fs::set_permissions(sandbox_home.path(), dir_perms).map_err(|e| e.to_string())?;
            }
            fs::write(&verified_exec_path, &resolved.artifact_bytes).map_err(|e| e.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(&verified_exec_path)
                    .map_err(|e| e.to_string())?
                    .permissions();
                perms.set_mode(0o500);
                fs::set_permissions(&verified_exec_path, perms).map_err(|e| e.to_string())?;
            }
            let written_bytes = fs::read(&verified_exec_path).map_err(|e| e.to_string())?;
            if sha256_hex_lower(&written_bytes) != provenance.artifact_sha256 {
                return Err("verified binary snapshot digest mismatch".to_string());
            }
            Ok(())
        })();
        if let Err(reason) = snapshot_res {
            let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let sidecar_err = ExtensionSidecarError::ProcessFailed {
                reason: format!("failed staging verified plugin binary snapshot: {reason}"),
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(sidecar_err.code().to_string()),
                ExtensionObservationCoverage::Degraded,
                env_keys,
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                0,
                None,
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(sidecar_err), receipt);
        }

        // Final cancellation check immediately before process spawn.
        if let Some(cancel) = invocation.cancellation
            && cancel.is_cancelled()
        {
            let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let err = ExtensionSidecarError::Cancelled {
                code: "EXTENSION_EXECUTION_CANCELLED".to_string(),
                reason: cancel
                    .reason()
                    .unwrap_or_else(|| "plugin execution cancelled before spawn".to_string()),
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::PermissionDenied,
                env_keys,
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                0,
                None,
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }

        let mut cmd = Command::new(&verified_exec_path);
        cmd.args(invocation.args)
            .current_dir(sandbox_home.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env_clear();
        for (k, v) in &scrubbed_env {
            cmd.env(k, v);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let sidecar_err = ExtensionSidecarError::ProcessFailed {
                    reason: format!("failed to spawn stdio extension sidecar: {err}"),
                };
                let receipt = Self::build_receipt(
                    &manifest.extension_id,
                    manifest.carrier,
                    manifest.compute_digest(),
                    request,
                    false,
                    Some(sidecar_err.code().to_string()),
                    ExtensionObservationCoverage::Degraded,
                    env_keys,
                    true,
                    egress_audits,
                    pii_audits,
                    false,
                    false,
                    false,
                    wall_ms,
                    0,
                    None,
                    Some(provenance),
                    Some(admitted_outcome),
                );
                return (Err(sidecar_err), receipt);
            }
        };

        let req_bytes = match serde_json::to_vec(request) {
            Ok(mut b) => {
                b.push(b'\n');
                b
            }
            Err(err) => {
                let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let sidecar_err = ExtensionSidecarError::InvalidRpcEnvelope {
                    reason: format!("failed to serialize request: {err}"),
                };
                let receipt = Self::build_receipt(
                    &manifest.extension_id,
                    manifest.carrier,
                    manifest.compute_digest(),
                    request,
                    false,
                    Some(sidecar_err.code().to_string()),
                    ExtensionObservationCoverage::Degraded,
                    env_keys,
                    true,
                    egress_audits,
                    pii_audits,
                    false,
                    false,
                    false,
                    wall_ms,
                    0,
                    None,
                    Some(provenance),
                    Some(admitted_outcome),
                );
                return (Err(sidecar_err), receipt);
            }
        };

        let max_bytes = manifest.limits.max_output_bytes;
        let timeout_ms = manifest.limits.max_wall_clock_ms;

        let io_future = async {
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(&req_bytes).await.map_err(|e| {
                    ExtensionSidecarError::ProcessFailed {
                        reason: format!("failed writing stdin: {e}"),
                    }
                })?;
                drop(stdin);
            }
            let mut stdout_buf = Vec::new();
            let mut truncated = false;
            if let Some(stdout) = child.stdout.take() {
                let mut limited = stdout.take((max_bytes as u64).saturating_add(1));
                limited.read_to_end(&mut stdout_buf).await.map_err(|e| {
                    ExtensionSidecarError::ProcessFailed {
                        reason: format!("failed reading stdout: {e}"),
                    }
                })?;
                if stdout_buf.len() > max_bytes {
                    truncated = true;
                    stdout_buf.truncate(max_bytes);
                }
            }
            let status = child
                .wait()
                .await
                .map_err(|e| ExtensionSidecarError::ProcessFailed {
                    reason: format!("failed waiting on sidecar process: {e}"),
                })?;
            Ok::<(Vec<u8>, bool, std::process::ExitStatus), ExtensionSidecarError>((
                stdout_buf, truncated, status,
            ))
        };

        let cancel_wait = async {
            if let Some(token) = invocation.cancellation {
                loop {
                    if token.is_cancelled() {
                        return token
                            .reason()
                            .unwrap_or_else(|| "plugin execution cancelled in flight".to_string());
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } else {
                std::future::pending::<String>().await
            }
        };

        let (stdout_buf, truncated, status) = tokio::select! {
            cancel_reason = cancel_wait => {
                let _ = child.start_kill();
                let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let err = ExtensionSidecarError::Cancelled {
                    code: "EXTENSION_EXECUTION_CANCELLED".to_string(),
                    reason: cancel_reason,
                };
                let receipt = Self::build_receipt(
                    &manifest.extension_id,
                    manifest.carrier,
                    manifest.compute_digest(),
                    request,
                    false,
                    Some(err.code().to_string()),
                    ExtensionObservationCoverage::Degraded,
                    env_keys,
                    true,
                    egress_audits,
                    pii_audits,
                    false,
                    false,
                    false,
                    wall_ms,
                    0,
                    None,
                    Some(provenance),
                    Some(admitted_outcome),
                );
                return (Err(err), receipt);
            }
            exec_res = tokio::time::timeout(Duration::from_millis(timeout_ms), io_future) => {
                match exec_res {
                    Err(_) => {
                        let _ = child.start_kill();
                        let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let err = ExtensionSidecarError::Timeout {
                            limit_ms: timeout_ms,
                        };
                        let receipt = Self::build_receipt(
                            &manifest.extension_id,
                            manifest.carrier,
                            manifest.compute_digest(),
                            request,
                            false,
                            Some(err.code().to_string()),
                            ExtensionObservationCoverage::Degraded,
                            env_keys,
                            true,
                            egress_audits,
                            pii_audits,
                            false,
                            true,
                            false,
                            wall_ms,
                            0,
                            None,
                            Some(provenance),
                            Some(admitted_outcome),
                        );
                        return (Err(err), receipt);
                    }
                    Ok(Err(err)) => {
                        let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let receipt = Self::build_receipt(
                            &manifest.extension_id,
                            manifest.carrier,
                            manifest.compute_digest(),
                            request,
                            false,
                            Some(err.code().to_string()),
                            ExtensionObservationCoverage::Degraded,
                            env_keys,
                            true,
                            egress_audits,
                            pii_audits,
                            false,
                            false,
                            false,
                            wall_ms,
                            0,
                            None,
                            Some(provenance),
                            Some(admitted_outcome),
                        );
                        return (Err(err), receipt);
                    }
                    Ok(Ok(tuple)) => tuple,
                }
            }
        };

        let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let output_bytes = stdout_buf.len();
        if truncated {
            let err = ExtensionSidecarError::OutputLimitExceeded {
                limit_bytes: max_bytes,
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::Degraded,
                env_keys,
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                true,
                wall_ms,
                output_bytes,
                None,
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }

        if !status.success() {
            let err = ExtensionSidecarError::ProcessFailed {
                reason: format!("sidecar exited with status {status}"),
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::Degraded,
                env_keys,
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                output_bytes,
                None,
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }

        let (parsed_res, canary_triggered) =
            self.postflight_raw_response(manifest, request, &stdout_buf, &mut pii_audits);
        match parsed_res {
            Ok(resp) => {
                let coverage = resp.observation_coverage;
                let receipt = Self::build_receipt(
                    &manifest.extension_id,
                    manifest.carrier,
                    manifest.compute_digest(),
                    request,
                    resp.error.is_none(),
                    resp.error.as_ref().map(|e| format!("RPC_ERROR_{}", e.code)),
                    coverage,
                    env_keys,
                    true,
                    egress_audits,
                    pii_audits,
                    false,
                    false,
                    false,
                    wall_ms,
                    output_bytes,
                    None,
                    Some(provenance),
                    Some(admitted_outcome),
                );
                (Ok(resp), receipt)
            }
            Err(err) => {
                let receipt = Self::build_receipt(
                    &manifest.extension_id,
                    manifest.carrier,
                    manifest.compute_digest(),
                    request,
                    false,
                    Some(err.code().to_string()),
                    ExtensionObservationCoverage::Degraded,
                    env_keys,
                    true,
                    egress_audits,
                    pii_audits,
                    canary_triggered,
                    false,
                    false,
                    wall_ms,
                    output_bytes,
                    None,
                    Some(provenance),
                    Some(admitted_outcome),
                );
                (Err(err), receipt)
            }
        }
    }

    /// Execute a bounded WASM Component (`wasm32-wasip2`) extension strictly
    /// through Decapod Marketplace admission and [`AuthorizedPluginStore`] under
    /// fuel, memory, output, egress, and `INV-ZERO-PLAINTEXT-SECRETS` limits (#41, #75).
    pub fn execute_wasm_component(
        &self,
        invocation: &AdmittedPluginInvocation<'_>,
    ) -> (
        std::result::Result<ExtensionRpcResponse, ExtensionSidecarError>,
        ExtensionExecutionReceipt,
    ) {
        let started = Instant::now();
        let request = invocation.request;
        let (resolved, provenance) =
            match self.admit_and_resolve_for_carrier(invocation, ExtensionCarrier::WasmComponent) {
                Ok(pair) => pair,
                Err(boxed) => {
                    let (err, outcome) = *boxed;
                    let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let coverage = match outcome {
                        PluginAdmissionOutcome::RestoreRequired { .. }
                        | PluginAdmissionOutcome::AdmissionUnavailable { .. } => {
                            ExtensionObservationCoverage::Unconfigured
                        }
                        _ => ExtensionObservationCoverage::PermissionDenied,
                    };
                    let receipt = Self::build_receipt(
                        &invocation.selection.plugin_id,
                        ExtensionCarrier::WasmComponent,
                        String::new(),
                        request,
                        false,
                        Some(err.code().to_string()),
                        coverage,
                        Vec::new(),
                        true,
                        Vec::new(),
                        Vec::new(),
                        false,
                        false,
                        false,
                        wall_ms,
                        0,
                        None,
                        None,
                        Some(outcome),
                    );
                    return (Err(err), receipt);
                }
            };

        let manifest = &resolved.manifest;
        let wasm_bytes = resolved.artifact_bytes.as_slice();
        let admitted_outcome = PluginAdmissionOutcome::Admitted {
            provenance: provenance.clone(),
        };

        let (preflight, egress_audits, mut pii_audits) =
            self.preflight_request(manifest, request, ExtensionCarrier::WasmComponent);
        if let Err(err) = preflight {
            let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::PermissionDenied,
                Vec::new(),
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                0,
                None,
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }

        // Validate canonical WebAssembly binary magic header (`\0asm`) and non-empty module/component.
        if wasm_bytes.len() < 8 || &wasm_bytes[..4] != b"\0asm" {
            let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let err = ExtensionSidecarError::WasmBinaryInvalid {
                reason: "WASM component bytes must begin with canonical `\\0asm` magic header"
                    .to_string(),
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::Degraded,
                Vec::new(),
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                0,
                None,
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }

        let Some(ref host) = self.wasm_host else {
            let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let err = ExtensionSidecarError::WasmRuntimeUnavailable {
                reason: "no bounded WASM component host engine configured".to_string(),
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::Unconfigured,
                Vec::new(),
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                0,
                None,
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        };

        // Final cancellation check immediately before invoking WASM host.
        if let Some(cancel) = invocation.cancellation
            && cancel.is_cancelled()
        {
            let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let err = ExtensionSidecarError::Cancelled {
                code: "EXTENSION_EXECUTION_CANCELLED".to_string(),
                reason: cancel.reason().unwrap_or_else(|| {
                    "WASM component execution cancelled before startup".to_string()
                }),
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::PermissionDenied,
                Vec::new(),
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                0,
                None,
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }

        let host_res = host.execute_component(wasm_bytes, manifest, request);
        let wall_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (raw_bytes, fuel_consumed, peak_memory_bytes) = match host_res {
            Ok(tuple) => tuple,
            Err(err) => {
                let timed_out = matches!(err, ExtensionSidecarError::Timeout { .. });
                let receipt = Self::build_receipt(
                    &manifest.extension_id,
                    manifest.carrier,
                    manifest.compute_digest(),
                    request,
                    false,
                    Some(err.code().to_string()),
                    ExtensionObservationCoverage::Degraded,
                    Vec::new(),
                    true,
                    egress_audits,
                    pii_audits,
                    false,
                    timed_out,
                    false,
                    wall_ms,
                    0,
                    None,
                    Some(provenance),
                    Some(admitted_outcome),
                );
                return (Err(err), receipt);
            }
        };

        if fuel_consumed > manifest.limits.max_wasm_fuel {
            let err = ExtensionSidecarError::FuelExhausted {
                consumed: fuel_consumed,
                limit: manifest.limits.max_wasm_fuel,
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::Degraded,
                Vec::new(),
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                raw_bytes.len(),
                Some(fuel_consumed),
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }
        if peak_memory_bytes > manifest.limits.max_memory_bytes {
            let err = ExtensionSidecarError::MemoryLimitExceeded {
                limit_bytes: manifest.limits.max_memory_bytes,
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::Degraded,
                Vec::new(),
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                false,
                wall_ms,
                raw_bytes.len(),
                Some(fuel_consumed),
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }
        if raw_bytes.len() > manifest.limits.max_output_bytes {
            let err = ExtensionSidecarError::OutputLimitExceeded {
                limit_bytes: manifest.limits.max_output_bytes,
            };
            let receipt = Self::build_receipt(
                &manifest.extension_id,
                manifest.carrier,
                manifest.compute_digest(),
                request,
                false,
                Some(err.code().to_string()),
                ExtensionObservationCoverage::Degraded,
                Vec::new(),
                true,
                egress_audits,
                pii_audits,
                false,
                false,
                true,
                wall_ms,
                raw_bytes.len(),
                Some(fuel_consumed),
                Some(provenance),
                Some(admitted_outcome),
            );
            return (Err(err), receipt);
        }

        let output_bytes = raw_bytes.len();
        let (parsed_res, canary_triggered) =
            self.postflight_raw_response(manifest, request, &raw_bytes, &mut pii_audits);
        match parsed_res {
            Ok(resp) => {
                let coverage = resp.observation_coverage;
                let receipt = Self::build_receipt(
                    &manifest.extension_id,
                    manifest.carrier,
                    manifest.compute_digest(),
                    request,
                    resp.error.is_none(),
                    resp.error.as_ref().map(|e| format!("RPC_ERROR_{}", e.code)),
                    coverage,
                    Vec::new(),
                    true,
                    egress_audits,
                    pii_audits,
                    false,
                    false,
                    false,
                    wall_ms,
                    output_bytes,
                    Some(fuel_consumed),
                    Some(provenance),
                    Some(admitted_outcome),
                );
                (Ok(resp), receipt)
            }
            Err(err) => {
                let receipt = Self::build_receipt(
                    &manifest.extension_id,
                    manifest.carrier,
                    manifest.compute_digest(),
                    request,
                    false,
                    Some(err.code().to_string()),
                    ExtensionObservationCoverage::Degraded,
                    Vec::new(),
                    true,
                    egress_audits,
                    pii_audits,
                    canary_triggered,
                    false,
                    false,
                    wall_ms,
                    output_bytes,
                    Some(fuel_consumed),
                    Some(provenance),
                    Some(admitted_outcome),
                );
                (Err(err), receipt)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Bounded Deferred Tool Discovery, Post-Discovery Revocation & Disjoint
// Concurrent Wave Partitioning (#48)
// ---------------------------------------------------------------------------

/// Classification of runtime tools for bounded discovery and conflict partitioning (#48).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCategory {
    RequiredGovernance,
    WorkspaceRead,
    WorkspaceWrite,
    WorkspaceCommand,
}

/// Discovered tool metadata exposed to model inference under bounded context (#48).
///
/// Invariant: description/discovery is NEVER a live execution grant
/// (`grants_execution_authority == false` enforced fail-closed at deserialization).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredToolDescriptor {
    pub definition: ToolDefinition,
    pub category: ToolCategory,
    pub deferred: bool,
    pub required_governance: bool,
    /// Tool descriptions NEVER constitute live execution authorization.
    #[serde(default, deserialize_with = "deserialize_non_readiness_flag")]
    pub grants_execution_authority: bool,
}

/// Bounded context policy controlling deferred tool discovery and live revocation (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDiscoveryPolicy {
    pub max_exposed_tools: usize,
    pub max_total_description_bytes: usize,
    #[serde(default)]
    pub request_mode: RequestMode,
    #[serde(default)]
    pub revoked_tools: Vec<String>,
    #[serde(default)]
    pub revoked_scopes: Vec<String>,
    /// Optional explicit request to materialize deferred tools when budget permits.
    #[serde(default)]
    pub requested_deferred_tools: Vec<String>,
}

impl Default for ToolDiscoveryPolicy {
    fn default() -> Self {
        Self {
            max_exposed_tools: 16,
            max_total_description_bytes: 8 * 1024,
            request_mode: RequestMode::GovernedChange,
            revoked_tools: Vec::new(),
            revoked_scopes: Vec::new(),
            requested_deferred_tools: Vec::new(),
        }
    }
}

/// Outcome of bounded tool discovery preserving required governance tools (#48).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDiscoveryResult {
    pub exposed: Vec<DiscoveredToolDescriptor>,
    pub deferred_available: Vec<String>,
    pub required_governance_present: bool,
    pub total_description_bytes: usize,
}

/// Live invocation grant decision evaluated at call time (independent of discovery) (#48).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LiveToolGrantStatus {
    Allowed,
    RevokedAfterDiscovery { code: String, reason: String },
    Denied { code: String, reason: String },
}

pub fn classify_tool_category(tool_name: &str) -> ToolCategory {
    match tool_name {
        "validate_and_commit" | "review_spec" | "request_human_decision" => {
            ToolCategory::RequiredGovernance
        }
        "read_file" | "list_files" | "search_files" => ToolCategory::WorkspaceRead,
        "write_file" | "edit_file" => ToolCategory::WorkspaceWrite,
        _ => ToolCategory::WorkspaceCommand,
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Discover runtime tools under a bounded context budget (#48).
///
/// Guarantees:
/// - In `GovernedChange`, required governance tools (`validate_and_commit`, `review_spec`,
///   `request_human_decision`) ALWAYS remain discoverable even under tight tool-count or
///   description-byte budgets; optional/deferred tools yield budget first.
/// - Every returned descriptor explicitly sets `grants_execution_authority = false` because
///   discovery/description is never a live execution grant.
pub fn discover_tools_for_context(policy: &ToolDiscoveryPolicy) -> ToolDiscoveryResult {
    let all_defs = runtime_tool_definitions();
    let required_names: Vec<&str> = match policy.request_mode {
        RequestMode::GovernedChange => REQUIRED_GOVERNANCE_TOOLS.to_vec(),
        RequestMode::ReadOnly => vec!["request_human_decision"],
    };

    let mut required_defs = Vec::new();
    let mut optional_defs = Vec::new();
    for def in all_defs {
        let cat = classify_tool_category(&def.name);
        if policy.request_mode == RequestMode::ReadOnly
            && matches!(
                cat,
                ToolCategory::WorkspaceWrite | ToolCategory::WorkspaceCommand
            )
        {
            continue;
        }
        if required_names.iter().any(|r| *r == def.name) {
            required_defs.push(def);
        } else {
            optional_defs.push(def);
        }
    }

    // Prioritize explicitly requested deferred tools ahead of unrequested optional tools.
    optional_defs.sort_by_key(|d| {
        let requested = policy
            .requested_deferred_tools
            .iter()
            .any(|name| name == &d.name);
        (!requested, d.name.clone())
    });

    let effective_slot_cap = policy.max_exposed_tools.max(required_defs.len());
    let mut exposed = Vec::new();
    let mut deferred_available = Vec::new();
    let mut used_bytes: usize = 0;

    // Reserve byte budget for required governance tools first so they are NEVER evicted.
    let min_req_slice = if required_defs.is_empty() {
        0
    } else {
        (policy.max_total_description_bytes / required_defs.len()).max(24)
    };

    for mut def in required_defs {
        let remaining_budget = policy
            .max_total_description_bytes
            .saturating_sub(used_bytes);
        let allowed_for_this = if remaining_budget > 0 {
            remaining_budget
                .min(def.description.len())
                .max(min_req_slice.min(def.description.len()))
        } else {
            min_req_slice.min(def.description.len())
        };
        if policy.max_total_description_bytes > 0
            && used_bytes + def.description.len() > policy.max_total_description_bytes
        {
            def.description = truncate_utf8_bytes(&def.description, allowed_for_this);
        }
        used_bytes = used_bytes.saturating_add(def.description.len());
        exposed.push(DiscoveredToolDescriptor {
            category: classify_tool_category(&def.name),
            definition: def,
            deferred: false,
            required_governance: true,
            grants_execution_authority: false,
        });
    }

    for def in optional_defs {
        let fits_slots = exposed.len() < effective_slot_cap;
        let fits_bytes = policy.max_total_description_bytes == 0
            || used_bytes.saturating_add(def.description.len())
                <= policy.max_total_description_bytes;
        if fits_slots && fits_bytes {
            used_bytes = used_bytes.saturating_add(def.description.len());
            let was_requested = policy
                .requested_deferred_tools
                .iter()
                .any(|name| name == &def.name);
            exposed.push(DiscoveredToolDescriptor {
                category: classify_tool_category(&def.name),
                definition: def,
                deferred: was_requested,
                required_governance: false,
                grants_execution_authority: false,
            });
        } else {
            deferred_available.push(def.name);
        }
    }

    let required_governance_present = required_names
        .iter()
        .all(|req| exposed.iter().any(|d| d.definition.name == *req));

    ToolDiscoveryResult {
        exposed,
        deferred_available,
        required_governance_present,
        total_description_bytes: used_bytes,
    }
}

/// Evaluate live authorization for a tool invocation independent of prior discovery (#48).
///
/// Proves that discovery/description is NOT a live grant and revocation after discovery
/// denies invocation fail-closed before execution.
pub fn verify_live_tool_grant(
    tool_name: &str,
    target_path: Option<&str>,
    discovered: &[DiscoveredToolDescriptor],
    active_policy: &ToolDiscoveryPolicy,
    lease_active: bool,
) -> LiveToolGrantStatus {
    let was_discovered = discovered.iter().any(|d| d.definition.name == tool_name);
    if !lease_active {
        return LiveToolGrantStatus::RevokedAfterDiscovery {
            code: "LEASE_REVOKED_AFTER_DISCOVERY".to_string(),
            reason: format!(
                "LEASE_REVOKED_AFTER_DISCOVERY: live task custody lease is inactive for `{tool_name}` (prior discovery is not a live grant)"
            ),
        };
    }

    let is_revoked_tool = active_policy
        .revoked_tools
        .iter()
        .any(|rev| rev.eq_ignore_ascii_case(tool_name));
    if is_revoked_tool {
        let code = if was_discovered {
            "TOOL_GRANT_REVOKED_AFTER_DISCOVERY"
        } else {
            "TOOL_GRANT_REVOKED"
        };
        return LiveToolGrantStatus::RevokedAfterDiscovery {
            code: code.to_string(),
            reason: format!(
                "{code}: tool `{tool_name}` grant was revoked before invocation; description/discovery does not grant execution authority"
            ),
        };
    }

    if let Some(target) = target_path {
        let norm_target = normalize_tool_scope_path(target);
        if active_policy
            .revoked_scopes
            .iter()
            .any(|rev| tool_scope_paths_overlap(&norm_target, rev))
        {
            return LiveToolGrantStatus::RevokedAfterDiscovery {
                code: "SCOPE_GRANT_REVOKED_AFTER_DISCOVERY".to_string(),
                reason: format!(
                    "SCOPE_GRANT_REVOKED_AFTER_DISCOVERY: target `{norm_target}` falls within a revoked scope"
                ),
            };
        }
    }

    let cat = classify_tool_category(tool_name);
    if active_policy.request_mode == RequestMode::ReadOnly
        && matches!(
            cat,
            ToolCategory::WorkspaceWrite | ToolCategory::WorkspaceCommand
        )
    {
        return LiveToolGrantStatus::Denied {
            code: "READ_ONLY_INQUIRY_MUTATION_DENIED".to_string(),
            reason: format!(
                "READ_ONLY_INQUIRY_MUTATION_DENIED: `{tool_name}` is forbidden in read_only mode"
            ),
        };
    }

    LiveToolGrantStatus::Allowed
}

/// Classify a [`ModelToolCall`] into its canonical [`ToolWorkScope`] (#48).
///
/// Relative paths are normalized cleanly so path aliases (`./a.txt`, `sub/../a.txt`, `a.txt`)
/// collide truthfully instead of falsely appearing disjoint.
pub fn classify_tool_work_scope(worktree_root: &Path, tc: &ModelToolCall) -> ToolWorkScope {
    let normalize_for_wt = |raw: &str| -> String {
        let trimmed = raw.trim();
        let path = Path::new(trimmed);
        if path.is_absolute()
            && let Ok(rel) = path.strip_prefix(worktree_root)
        {
            return normalize_tool_scope_path(&rel.to_string_lossy());
        }
        normalize_tool_scope_path(trimmed)
    };

    match tc.name.as_str() {
        "read_file" => match serde_json::from_str::<ReadFileArgs>(&tc.arguments_json) {
            Ok(args) => {
                let norm = normalize_for_wt(&args.path);
                if norm.is_empty() || norm.starts_with("..") {
                    ToolWorkScope::SharedWorkspace {
                        label: format!("unconfined_read:{}", tc.name),
                    }
                } else {
                    ToolWorkScope::ReadOnly { path: Some(norm) }
                }
            }
            Err(_) => ToolWorkScope::SharedWorkspace {
                label: "malformed_read_file".to_string(),
            },
        },
        "list_files" => match serde_json::from_str::<ListFilesArgs>(&tc.arguments_json) {
            Ok(args) => {
                let norm = args
                    .path
                    .as_deref()
                    .map(normalize_for_wt)
                    .filter(|s| !s.is_empty());
                if norm.as_deref().is_some_and(|p| p.starts_with("..")) {
                    ToolWorkScope::SharedWorkspace {
                        label: "unconfined_list_files".to_string(),
                    }
                } else {
                    ToolWorkScope::ReadOnly { path: norm }
                }
            }
            Err(_) => ToolWorkScope::ReadOnly { path: None },
        },
        "search_files" => match serde_json::from_str::<SearchFilesArgs>(&tc.arguments_json) {
            Ok(args) => {
                let norm = args
                    .path
                    .as_deref()
                    .map(normalize_for_wt)
                    .filter(|s| !s.is_empty());
                if norm.as_deref().is_some_and(|p| p.starts_with("..")) {
                    ToolWorkScope::SharedWorkspace {
                        label: "unconfined_search_files".to_string(),
                    }
                } else {
                    ToolWorkScope::ReadOnly { path: norm }
                }
            }
            Err(_) => ToolWorkScope::SharedWorkspace {
                label: "malformed_search_files".to_string(),
            },
        },
        "write_file" => match serde_json::from_str::<WriteFileArgs>(&tc.arguments_json) {
            Ok(args) => {
                let norm = normalize_for_wt(&args.path);
                if norm.is_empty() || norm.starts_with("..") {
                    ToolWorkScope::SharedWorkspace {
                        label: "unconfined_write_file".to_string(),
                    }
                } else {
                    ToolWorkScope::WritePath { path: norm }
                }
            }
            Err(_) => ToolWorkScope::SharedWorkspace {
                label: "malformed_write_file".to_string(),
            },
        },
        "edit_file" => match serde_json::from_str::<EditFileArgs>(&tc.arguments_json) {
            Ok(args) => {
                let norm = normalize_for_wt(&args.path);
                if norm.is_empty() || norm.starts_with("..") {
                    ToolWorkScope::SharedWorkspace {
                        label: "unconfined_edit_file".to_string(),
                    }
                } else {
                    ToolWorkScope::WritePath { path: norm }
                }
            }
            Err(_) => ToolWorkScope::SharedWorkspace {
                label: "malformed_edit_file".to_string(),
            },
        },
        other => ToolWorkScope::SharedWorkspace {
            label: other.to_string(),
        },
    }
}

/// Deterministic wave of tool calls within a single provider turn (#48).
///
/// `concurrent == true` ONLY when `indices.len() > 1`, every call is provably disjoint
/// in actual work scope, no call touches `SharedWorkspace`, no `tool_call_id` collides,
/// and wave size stays within [`MAX_CONCURRENT_TOOL_CALLS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExecutionWave {
    pub indices: Vec<usize>,
    pub scopes: Vec<ToolWorkScope>,
    pub concurrent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serialization_reason: Option<String>,
}

/// Partition a turn's tool calls into safe execution waves preserving turn order (#48).
///
/// Overlapping paths, duplicate `tool_call_id`s, and shared-workspace tools ALWAYS
/// serialize cleanly under kernel policy instead of assuming distinct IDs imply safety.
pub fn partition_tool_call_waves(
    worktree_root: &Path,
    tool_calls: &[ModelToolCall],
) -> Vec<ToolExecutionWave> {
    let mut waves: Vec<ToolExecutionWave> = Vec::new();
    let mut current_indices: Vec<usize> = Vec::new();
    let mut current_scopes: Vec<ToolWorkScope> = Vec::new();
    let mut current_ids: Vec<&str> = Vec::new();

    let flush = |waves: &mut Vec<ToolExecutionWave>,
                 indices: &mut Vec<usize>,
                 scopes: &mut Vec<ToolWorkScope>,
                 ids: &mut Vec<&str>,
                 reason: Option<String>| {
        if indices.is_empty() {
            return;
        }
        let is_concurrent = indices.len() > 1
            && scopes
                .iter()
                .all(|s| !matches!(s, ToolWorkScope::SharedWorkspace { .. }));
        waves.push(ToolExecutionWave {
            indices: std::mem::take(indices),
            scopes: std::mem::take(scopes),
            concurrent: is_concurrent,
            serialization_reason: if is_concurrent { None } else { reason },
        });
        ids.clear();
    };

    for (idx, tc) in tool_calls.iter().enumerate() {
        let scope = classify_tool_work_scope(worktree_root, tc);

        if matches!(scope, ToolWorkScope::SharedWorkspace { .. }) {
            flush(
                &mut waves,
                &mut current_indices,
                &mut current_scopes,
                &mut current_ids,
                None,
            );
            waves.push(ToolExecutionWave {
                indices: vec![idx],
                scopes: vec![scope.clone()],
                concurrent: false,
                serialization_reason: Some(format!(
                    "shared_workspace_policy: `{}` ({}) serialized under kernel policy",
                    tc.name,
                    scope.canonical_label()
                )),
            });
            continue;
        }

        let duplicate_id = current_ids.iter().any(|existing| *existing == tc.id);
        let scope_conflict = current_scopes.iter().any(|s| s.conflicts_with(&scope));
        let wave_full = current_indices.len() >= MAX_CONCURRENT_TOOL_CALLS;

        if duplicate_id || scope_conflict || wave_full {
            let reason = if duplicate_id {
                Some(format!(
                    "duplicate_tool_call_id: `{}` serialized to preserve action identity",
                    tc.id
                ))
            } else if scope_conflict {
                Some(format!(
                    "overlapping_work_scope: `{}` conflicts with active wave scope",
                    scope.canonical_label()
                ))
            } else {
                Some(format!(
                    "concurrency_bound: wave cap ({MAX_CONCURRENT_TOOL_CALLS}) enforced"
                ))
            };
            flush(
                &mut waves,
                &mut current_indices,
                &mut current_scopes,
                &mut current_ids,
                reason.clone(),
            );
            current_indices.push(idx);
            current_scopes.push(scope);
            current_ids.push(tc.id.as_str());
            // Attach serialization note if this single-element wave ends up alone.
            if idx + 1 == tool_calls.len() {
                flush(
                    &mut waves,
                    &mut current_indices,
                    &mut current_scopes,
                    &mut current_ids,
                    reason,
                );
            }
            continue;
        }

        current_indices.push(idx);
        current_scopes.push(scope);
        current_ids.push(tc.id.as_str());
    }

    flush(
        &mut waves,
        &mut current_indices,
        &mut current_scopes,
        &mut current_ids,
        None,
    );
    waves
}
