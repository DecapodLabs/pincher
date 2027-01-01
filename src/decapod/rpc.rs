use crate::decapod::cli::{Advisory, Attestation, ContextCapsule, DecapodResponse, Interlock};
use decapod_kernel::core::rpc::{
    AgentInitParams, ContextCapsuleQueryParams, ContextResolveParams, StoreQueryParams,
    StoreUpsertParams, TodoAddParams, TodoClaimParams, TodoListParams, ValidateRunParams,
    WorkspaceEnsureParams, WorkspaceStatusParams,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::process::Stdio;
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct RpcClient {
    session_token: Option<String>,
}

impl RpcClient {
    pub fn new() -> Self {
        Self {
            session_token: None,
        }
    }

    pub fn with_session(mut self, token: impl Into<String>) -> Self {
        self.session_token = Some(token.into());
        self
    }

    pub fn session_token(&self) -> Option<&str> {
        self.session_token.as_deref()
    }

    pub async fn call<T: for<'de> Deserialize<'de> + Default>(
        &self,
        operation: &str,
        params: Option<Value>,
    ) -> anyhow::Result<DecapodResponse<T>> {
        let mut cmd = Command::new("decapod");
        cmd.arg("rpc").arg("--op").arg(operation);

        if let Some(token) = &self.session_token {
            cmd.env("DECAPOD_SESSION_PASSWORD", token);
        }

        if let Some(p) = params {
            let params_str = serde_json::to_string(&p)?;
            cmd.arg("--params").arg(params_str);
        }

        let output = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;

        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "RPC call failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);

        if let Ok(response) = serde_json::from_str(&stdout) {
            return Ok(response);
        }

        for line in stdout.lines() {
            if let Ok(response) = serde_json::from_str(line) {
                return Ok(response);
            }
        }

        Err(anyhow::anyhow!("failed to parse RPC response"))
    }

    pub async fn agent_init(&self, agent_id: &str) -> anyhow::Result<RpcResponse> {
        let mut cmd = Command::new("decapod");
        cmd.arg("rpc")
            .arg("--op")
            .arg("agent.init")
            .arg("--params")
            .arg(serde_json::to_string(&AgentInitParams {})?);
        if !agent_id.trim().is_empty() {
            cmd.env("DECAPOD_AGENT_ID", agent_id.trim());
        }
        if let Some(token) = &self.session_token {
            cmd.env("DECAPOD_SESSION_PASSWORD", token);
        }
        let output = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;
        if !output.status.success() {
            return Err(anyhow::anyhow!(
                "RPC call failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let response: DecapodResponse<Value> = serde_json::from_str(&stdout).or_else(|_| {
            stdout
                .lines()
                .find_map(|line| serde_json::from_str(line).ok())
                .ok_or_else(|| anyhow::anyhow!("failed to parse RPC response"))
        })?;
        Ok(response.into())
    }

    pub async fn context_resolve(&self, scopes: Vec<&str>) -> anyhow::Result<RpcResponse> {
        let params = ContextResolveParams {
            task_id: None,
            op: None,
            touched_paths: None,
            intent_tags: Some(scopes.into_iter().map(str::to_string).collect()),
            query: None,
            limit: None,
            advisory_token_budget: None,
            as_of: None,
            evidence_plan: None,
            inquisition_queries: None,
            tier: None,
            host_administered_duties: None,
            display_mode: None,
        };
        self.call("context.resolve", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }

    pub async fn context_scope(
        &self,
        query: &str,
        limit: Option<usize>,
    ) -> anyhow::Result<RpcResponse> {
        let params = ContextResolveParams {
            task_id: None,
            op: None,
            touched_paths: None,
            intent_tags: None,
            query: Some(query.to_string()),
            limit,
            advisory_token_budget: None,
            as_of: None,
            evidence_plan: None,
            inquisition_queries: None,
            tier: None,
            host_administered_duties: None,
            display_mode: None,
        };
        self.call("context.scope", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }

    pub async fn store_upsert(
        &self,
        entity_type: &str,
        key: &str,
        value: Value,
    ) -> anyhow::Result<RpcResponse> {
        let params = StoreUpsertParams {
            entity: Some(entity_type.to_string()),
            payload: Some(json!({ "id": key, "value": value })),
            provenance: None,
        };
        self.call("store.upsert", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }

    pub async fn store_query(
        &self,
        entity_type: &str,
        query: Value,
    ) -> anyhow::Result<RpcResponse> {
        let params = StoreQueryParams {
            entity: Some(entity_type.to_string()),
            query: Some(query),
        };
        self.call("store.query", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }

    pub async fn validate_run(&self) -> anyhow::Result<RpcResponse> {
        let params = ValidateRunParams {
            gate: None,
            refresh_specs: false,
            snapshot_prepare: false,
            snapshot_resume: None,
            snapshot_adopt: None,
            provider_artifacts: None,
            carrier_proof: None,
            target: None,
        };
        self.call("validate.run", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }

    pub async fn workspace_ensure(&self) -> anyhow::Result<RpcResponse> {
        let params = WorkspaceEnsureParams { branch: None };
        self.call("workspace.ensure", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }

    pub async fn workspace_status(&self) -> anyhow::Result<RpcResponse> {
        self.call(
            "workspace.status",
            Some(serde_json::to_value(WorkspaceStatusParams {})?),
        )
        .await
        .map(|r| r.into())
    }

    pub async fn todo_add(
        &self,
        content: &str,
        priority: Option<&str>,
    ) -> anyhow::Result<RpcResponse> {
        let params = TodoAddParams {
            title: content.to_string(),
            description: String::new(),
            priority: priority.unwrap_or("medium").to_string(),
            tags: String::new(),
            owner: String::new(),
            due: None,
            ref_id: String::new(),
            scope: String::new(),
            dir: None,
            depends_on: String::new(),
            blocks: String::new(),
            parent: None,
            one_shot: 0,
            external_intent_uri: None,
            sync_policy: None,
        };
        self.call("todo.add", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }

    pub async fn todo_claim(&self, task_id: &str) -> anyhow::Result<RpcResponse> {
        let params = TodoClaimParams {
            id: task_id.to_string(),
            lease_seconds: None,
            intent_anchor: None,
        };
        self.call("todo.claim", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }

    pub async fn todo_list(&self, status: Option<&str>) -> anyhow::Result<RpcResponse> {
        let params = TodoListParams {
            status: status.map(str::to_string),
            ..Default::default()
        };
        self.call("todo.list", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }

    pub async fn workunit_init(
        &self,
        _task_id: &str,
        _intent_ref: &str,
    ) -> anyhow::Result<RpcResponse> {
        Err(anyhow::anyhow!(
            "UNSUPPORTED_RPC_OP: `workunit.init` is not exposed by decapod {}",
            decapod_kernel::library_version()
        ))
    }

    pub async fn capsule_query(
        &self,
        topic: &str,
        scope: &str,
        task_id: Option<&str>,
    ) -> anyhow::Result<RpcResponse> {
        let params = ContextCapsuleQueryParams {
            topic: topic.to_string(),
            scope: scope.to_string(),
            task_id: task_id.map(str::to_string),
            workunit_id: None,
            limit: None,
            risk_tier: None,
            write: None,
        };
        self.call("context.capsule.query", Some(serde_json::to_value(params)?))
            .await
            .map(|r| r.into())
    }
}

impl Default for RpcClient {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct RpcResponse {
    pub success: bool,
    pub id: Option<String>,
    pub receipt: Option<crate::decapod::cli::Receipt>,
    pub context_capsule: Option<ContextCapsule>,
    pub allowed_next_ops: Vec<String>,
    pub blocked_by: Vec<Interlock>,
    pub interlock: Option<Interlock>,
    pub advisory: Option<Advisory>,
    pub attestation: Option<Attestation>,
    pub error: Option<String>,
}

impl From<DecapodResponse<Value>> for RpcResponse {
    fn from(r: DecapodResponse<Value>) -> Self {
        Self {
            success: r.success,
            id: r.id,
            receipt: r.receipt,
            context_capsule: r.context_capsule,
            allowed_next_ops: r.allowed_next_ops,
            blocked_by: r.blocked_by,
            interlock: r.interlock,
            advisory: r.advisory,
            attestation: r.attestation,
            error: r.error,
        }
    }
}

impl RpcResponse {
    pub fn is_blocked(&self) -> bool {
        !self.blocked_by.is_empty() || self.interlock.as_ref().map(|i| i.blocking).unwrap_or(false)
    }

    pub fn get_blocking_policies(&self) -> Vec<&Interlock> {
        self.blocked_by.iter().filter(|i| i.blocking).collect()
    }

    pub fn has_advisory(&self) -> bool {
        self.advisory.is_some()
    }

    pub fn has_attestation(&self) -> bool {
        self.attestation.is_some()
    }

    pub fn is_attested(&self) -> bool {
        self.attestation.as_ref().map(|a| a.passed).unwrap_or(false)
    }
}
