//! A client may name a reviewed revision, never a worktree, Git command or proof.
//! Decapod owns all validation, authorization, branch publication and PR creation.
use super::*;
use crate::host_contract::{
    AuthorityStatus, HostFreshness, HostRunState, ProofApplicability, RunDetail,
};
use crate::kernel_adapter::{
    git_rev_parse_head, git_rev_parse_tree, read_canonical_validation_receipt,
};
use anyhow::ensure;
use decapod_kernel::core::{
    governance_document as journal, rpc::WorkspacePublishResult, workspace,
};
use serde_json::{Value, json};
use std::process::{Command, Stdio};

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Inspect,
    OpenPr,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Publication {
    repo: String,
    action: Action,
    candidate_sha: String,
    accepted_base_sha: String,
    kernel_receipt_id: String,
}

pub(super) async fn handle(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    AxumPath(run_id): AxumPath<String>,
    Json(request): Json<Publication>,
) -> Result<Json<Value>, ApiError> {
    state.verify_bearer(&headers)?;
    let repo = state.verify_repo_allowed(&request.repo)?;
    if state.allowed_repos.len() != 1
        || std::env::var("PINCHER_STUDIO_PUBLICATION").as_deref() != Ok("1")
    {
        return Err(ApiError::forbidden(
            "Publication requires a single enabled repository.",
        ));
    }
    let lock = state.publication.clone().try_lock_owned().map_err(|_| {
        ApiError::bad_request_with_code(
            "PUBLICATION_BUSY",
            "Check the current publication before retrying.",
        )
    })?;
    tokio::task::spawn_blocking(move || {
        let _guard = lock;
        let detail = state.runtime.get_run_detail(&repo, &run_id)
            .map_err(|_| ApiError::bad_request("Run evidence unavailable."))?
            .ok_or_else(|| ApiError::not_found("Run not found."))?;
        let worktree = reviewed_workspace(&repo, &run_id, &request, &detail)
            .map_err(|_| ApiError::forbidden_with_code("PUBLICATION_STALE", "Verify the current candidate and accepted base again."))?;
        let branch = detail.summary.branch.as_deref().unwrap_or_default();
        let mut response = json!({
            "run_id":run_id, "branch":branch, "state":"review",
            "candidate_sha":request.candidate_sha, "accepted_base_sha":request.accepted_base_sha,
            "kernel_receipt_id":request.kernel_receipt_id,
        });
        if request.action == Action::Inspect {
            let files = git(&worktree, &["diff", "--name-only", "--no-ext-diff", "--no-textconv",
                &request.accepted_base_sha, &request.candidate_sha, "--"])
                .map_err(|_| ApiError::bad_request("Cannot read the reviewed change."))?;
            response["files"] = json!(files.lines().collect::<Vec<_>>());
            return Ok(Json(response));
        }
        let result = publish(&state, &worktree, &request, branch)
            .map_err(|_| ApiError::service_unavailable_with_code("PUBLICATION_UNCONFIRMED", "Check remote status before retrying. Verify the active claim, exact source, target and forge authorization."))?;
        response["state"] = json!("open");
        response["pr_url"] = json!(result.pr_url);
        Ok(Json(response))
    }).await.map_err(|_| ApiError::service_unavailable_with_code("PUBLICATION_UNCONFIRMED", "Check remote status before retrying."))?
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()?;
    ensure!(output.status.success(), "Git readback failed");
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

fn reviewed_workspace(
    repo: &Path,
    run_id: &str,
    request: &Publication,
    detail: &RunDetail,
) -> Result<PathBuf> {
    let summary = &detail.summary;
    let candidate = &request.candidate_sha;
    let base = &request.accepted_base_sha;
    let receipt = Some(request.kernel_receipt_id.as_str());
    let validation = detail.validations.last().context("Missing validation")?;
    let proof = detail.proofs.last().context("Missing proof")?;
    ensure!(
        summary.run_id == run_id
            && Path::new(&summary.repo_path) == repo
            && summary.state == HostRunState::Ready
            && summary.authoritative
            && summary.publication_ready
            && summary.authority_status == AuthorityStatus::VerifiedCurrent
            && summary.proof_applicability == ProofApplicability::Current
            && summary.freshness == HostFreshness::Fresh
            && summary.head_sha.as_ref() == Some(candidate)
            && summary.accepted_base_sha.as_ref() == Some(base)
            && summary.kernel_receipt_id.as_deref() == receipt
            && validation.passed
            && validation.fail_count == 0
            && validation.publication_ready
            && validation.candidate_sha == *candidate
            && validation.accepted_base_sha.as_ref() == Some(base)
            && validation.kernel_receipt_id.as_deref() == receipt
            && proof.verified
            && proof.publication_ready
            && proof.candidate_sha == *candidate
            && proof.accepted_base_sha.as_ref() == Some(base)
            && proof.kernel_receipt_id.as_deref() == receipt,
        "Review no longer current"
    );
    let id = validate_decapod_todo_id(summary.todo_id.as_deref().context("Missing claim")?)?;
    let root = workspace::find_workspace_for_task(repo, &id)
        .context("Missing claimed workspace")?
        .canonicalize()?;
    let branch = summary.branch.as_deref().context("Missing branch")?;
    ensure!(
        summary.worktree_path.as_deref().map(Path::new) == Some(root.as_path())
            && root != repo
            && branch.starts_with("agent/")
            && git(&root, &["branch", "--show-current"])? == branch
            && git_rev_parse_head(&root)? == *candidate
            && summary.candidate_tree_sha == Some(git_rev_parse_tree(&root)?)
            && validation.candidate_tree_sha == summary.candidate_tree_sha
            && proof.candidate_tree_sha == summary.candidate_tree_sha,
        "Checkout mismatch"
    );
    let canonical = read_canonical_validation_receipt(&root)?.context("Missing kernel receipt")?;
    ensure!(
        canonical.git_revision == *candidate
            && format!("decapod:validation:{}", canonical.receipt_hash)
                == request.kernel_receipt_id
            && summary.kernel_receipt_sha256.as_ref() == Some(&canonical.receipt_hash)
            && validation.kernel_receipt_sha256 == summary.kernel_receipt_sha256
            && proof.kernel_receipt_sha256 == summary.kernel_receipt_sha256,
        "Receipt mismatch"
    );
    let dirty = git(
        &root,
        &["status", "--porcelain=v1", "--untracked-files=all"],
    )?;
    ensure!(
        dirty.is_empty() || dirty == " M .decapod/governance.json",
        "Unreviewed changes"
    );
    Ok(root)
}

// The kernel's validation receipt is written AFTER the commit. The publisher
// otherwise treats that journal delta as new material and changes the reviewed
// commit. Require it to be the only difference and preserve the original proof
// through the kernel's journal API across the fresh authoritative publication.
fn publish(
    state: &ServerState,
    root: &Path,
    request: &Publication,
    branch: &str,
) -> Result<WorkspacePublishResult> {
    let accepted: Value =
        serde_json::from_str(&git(root, &["show", "HEAD:.decapod/governance.json"])?)?;
    let original = journal::read_section(root, "validation")?.context("Missing receipt")?;
    let previous = accepted.pointer("/sections/validation").cloned();
    let mut current: Value =
        serde_json::from_slice(&fs::read(root.join(journal::GOVERNANCE_PATH))?)?;
    let sections = current["sections"]
        .as_object_mut()
        .context("Invalid journal")?;
    ensure!(
        sections.remove("validation").as_ref() == Some(&original),
        "Receipt changed"
    );
    if let Some(prior) = previous.clone() {
        sections.insert("validation".into(), prior);
    }
    ensure!(current == accepted, "Journal changed");
    journal::write_sections(root, &[("validation", previous.clone())])?;
    let outcome = (|| {
        ensure!(
            git(root, &["status", "--porcelain=v1", "--untracked-files=all"])?.is_empty()
                && git_rev_parse_head(root)? == request.candidate_sha
                && git(root, &["branch", "--show-current"])? == branch,
            "Candidate changed"
        );
        let response = state.runtime.kernel().publish_reviewed_workspace(root)?;
        verified_publication(&response, &request.candidate_sha, branch)
    })();
    ensure!(
        journal::read_section(root, "validation")? == previous,
        "Receipt advanced"
    );
    journal::write_section(root, "validation", &original)?;
    outcome
}

fn verified_publication(
    response: &Value,
    candidate: &str,
    branch: &str,
) -> Result<WorkspacePublishResult> {
    ensure!(response["success"] == true, "Publication refused");
    let result: WorkspacePublishResult = serde_json::from_value(response["result"].clone())?;
    ensure!(
        result.commit_hash == candidate
            && result.branch == branch
            && result.remote_verified
            && result.git_published
            && result.forge_admitted
            && result.pr_verified
            && result
                .pr_url
                .as_deref()
                .is_some_and(|u| u.starts_with("https://github.com/") && u.contains("/pull/")),
        "Unconfirmed publication"
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_verified_pr_for_the_exact_commit_and_branch_counts() {
        let mut response = json!({"success":true,"result":{
            "commit_hash":"reviewed","branch":"agent/test","remote_url":"https://github.com/example/project",
            "pr_url":"https://github.com/example/project/pull/1","remote_verified":true,"git_published":true,
            "forge_admitted":true,"pr_verified":true
        }});
        assert!(verified_publication(&response, "reviewed", "agent/test").is_ok());
        assert!(verified_publication(&response, "other", "agent/test").is_err());
        assert!(verified_publication(&response, "reviewed", "other").is_err());
        for flag in [
            "remote_verified",
            "git_published",
            "forge_admitted",
            "pr_verified",
        ] {
            response["result"][flag] = json!(false);
            assert!(verified_publication(&response, "reviewed", "agent/test").is_err());
            response["result"][flag] = json!(true);
        }
    }

    #[test]
    fn callers_cannot_submit_a_worktree_or_a_validation_result() {
        let mut body = json!({"action":"open_pr","repo":"example","candidate_sha":"reviewed",
            "accepted_base_sha":"base","kernel_receipt_id":"receipt"});
        assert!(serde_json::from_value::<Publication>(body.clone()).is_ok());
        body["publication_ready"] = json!(true);
        assert!(serde_json::from_value::<Publication>(body.clone()).is_err());
        body.as_object_mut().unwrap().remove("publication_ready");
        body["worktree_path"] = json!("/other");
        assert!(serde_json::from_value::<Publication>(body).is_err());
    }
}
