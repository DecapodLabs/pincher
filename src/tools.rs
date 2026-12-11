//! Governed tool definitions and confined execution helpers for Pincher's
//! autonomous multi-turn agent loop.

use crate::host_contract::redact_secrets;
use crate::kernel_adapter::{ALLOWED_SUBPROCESS_ENV_VARS, collect_bounded_files};
use crate::provider::ToolDefinition;
use anyhow::{Context, Result, anyhow};
use serde::Deserialize;
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

pub const MAX_READ_BYTES: usize = 64 * 1024;
pub const MAX_COMMAND_OUTPUT_BYTES: usize = 32 * 1024;
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 60;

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
}

pub async fn execute_run_command(
    worktree_root: &Path,
    command: &str,
    args: &[String],
    timeout_secs: u64,
) -> Result<CommandExecOutput> {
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
            })
        }
        Ok(Err(err)) => Err(anyhow!("command `{command}` failed: {err}")),
        Err(_) => Ok(CommandExecOutput {
            success: false,
            exit_code: None,
            stdout: String::new(),
            stderr: format!("command `{command}` timed out after {timeout_secs}s"),
            timed_out: true,
        }),
    }
}
