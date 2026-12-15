//! Governed tool definitions and confined execution helpers for Pincher's
//! autonomous multi-turn agent loop.

use crate::host_contract::redact_secrets;
use crate::kernel_adapter::{ALLOWED_SUBPROCESS_ENV_VARS, collect_bounded_files};
use crate::provider::ToolDefinition;
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::process::Command;

pub const MAX_READ_BYTES: usize = 64 * 1024;
pub const MAX_COMMAND_OUTPUT_BYTES: usize = 32 * 1024;
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 60;
pub const TOOL_GUARD_AUDIT_SCHEMA_VERSION: &str = "decapod.tool-guard-audit.v1";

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
            if input[i..].starts_with(prefix) {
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
            if input[i..].starts_with("AKIA") && i + 20 <= bytes.len() {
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
                }),
                all_receipts,
            ))
        }
    }
}
