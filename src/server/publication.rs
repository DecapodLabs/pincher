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
    governance_document as journal, rpc::WorkspacePublishResult, validate::ValidationReceipt,
    workspace,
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
        let result = state.runtime.with_publication_custody(&repo, &detail, || publish(&state, &worktree, &request, branch))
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

// Compare the two normalized documents without this receipt. An epoch can be
// shared with other records. Only discount an entry if it belongs to this
// section and is absent on the other side. A changed shared entry is material.
fn take_receipt(
    document: &mut journal::GovernanceDocument,
    other: &journal::GovernanceDocument,
) -> Result<Option<Value>> {
    let expanded = journal::expand_historical_section(document, "validation")?;
    if let Some(section) = document.sections.remove("validation")
        && let Some(id) = section.get("epoch_ref").and_then(Value::as_str)
    {
        ensure!(
            expanded
                .as_ref()
                .and_then(|v| v.pointer("/validation_epoch/epoch_id"))
                .and_then(Value::as_str)
                == Some(id),
            "Invalid validation epoch"
        );
        if !other.epochs.contains_key(id) {
            document.epochs.remove(id);
        }
    }
    Ok(expanded)
}

fn publication_receipts(
    mut accepted: journal::GovernanceDocument,
    mut current: journal::GovernanceDocument,
    expected: &str,
) -> Result<(Option<Value>, Value)> {
    let original = take_receipt(&mut current, &accepted)?.context("Missing receipt")?;
    let previous = take_receipt(&mut accepted, &current)?;
    let receipt: ValidationReceipt = serde_json::from_value(original.clone())?;
    ensure!(
        expected == format!("decapod:validation:{}", receipt.receipt_hash)
            && serde_json::to_value(receipt)? == original,
        "Receipt changed"
    );
    ensure!(
        serde_json::to_value(current)? == serde_json::to_value(accepted)?,
        "Journal changed"
    );
    Ok((previous, original))
}

// Check and replace under Decapod’s reentrant journal lock. Never hold that
// lock across publication or overwrite a receipt produced during the attempt.
fn switch_receipt(root: &Path, expected: Option<&Value>, next: Option<Value>) -> Result<()> {
    let replaced = journal::with_lock(root, || {
        if journal::read_section(root, "validation")?.as_ref() != expected {
            return Ok(false);
        }
        journal::write_sections(root, &[("validation", next)])?;
        Ok(true)
    })?;
    ensure!(replaced, "Receipt advanced");
    Ok(())
}

// Decapod writes validation after the commit and would otherwise include it
// in a new commit. Restore the reviewed bytes for its fresh publication gate.
fn publish(
    state: &ServerState,
    root: &Path,
    request: &Publication,
    branch: &str,
) -> Result<WorkspacePublishResult> {
    let head = git(root, &["show", "HEAD:.decapod/governance.json"])?;
    with_reviewed_journal(root, head.as_bytes(), &request.kernel_receipt_id, || {
        ensure!(
            git(root, &["status", "--porcelain=v1", "--untracked-files=all"])?.is_empty()
                && git_rev_parse_head(root)? == request.candidate_sha
                && git(root, &["branch", "--show-current"])? == branch,
            "Candidate changed"
        );
        let response = state.runtime.kernel().publish_reviewed_workspace(root)?;
        verified_publication(&response, &request.candidate_sha, branch)
    })
}

fn with_reviewed_journal<T>(
    root: &Path,
    head: &[u8],
    expected: &str,
    publish: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let accepted = journal::parse_historical_bytes(head)?;
    let current = journal::load(root)?.context("Missing journal")?;
    let (previous, original) = publication_receipts(accepted, current, expected)?;
    switch_receipt(root, Some(&original), previous.clone())?;
    let outcome = publish();
    switch_receipt(root, previous.as_ref(), Some(original))?;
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

    fn fixture_receipt(id: &str) -> (Value, String) {
        use decapod_kernel::core::validate::{ValidationReport, build_validation_receipt};
        let report: ValidationReport = serde_json::from_value(json!({
            "status":"ok", "elapsed_ms":12, "pass_count":1, "fail_count":0,
            "warn_count":0, "skip_count":0, "note_count":0, "advisory_count":0,
            "failures":[], "warnings":[], "drift_findings":[], "gate_timings":[],
            "temporary_artifacts_cleaned":0, "parallelism":1,
            "ci_prediction":{"result":"pass","confidence":"high","reasons":[],"recommendations":[]},
            "validation_epoch":{
                "schema_version":"1.0.0", "epoch_id":id, "evaluator_identity":"fixture",
                "evaluator_set_hash":"set", "constitution_version":"fixture",
                "constitution_hash":"constitution", "validation_profile":"workbranch",
                "validation_profile_hash":"profile", "proof_rubric":"default",
                "proof_rubric_hash":"rubric", "generated_specs_manifest_hash":"manifest",
                "generated_specs_fingerprint":"specs", "material_hashes":{}
            }
        }))
        .unwrap();
        let receipt =
            build_validation_receipt(&report, "reviewed".into(), "fixture".into(), None).unwrap();
        let expected = format!("decapod:validation:{}", receipt.receipt_hash);
        (serde_json::to_value(receipt).unwrap(), expected)
    }

    #[test]
    fn publication_round_trips_normalized_receipts_on_success_and_refusal() {
        for prior in [None, Some(fixture_receipt("previous").0)] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let journal_bytes = || fs::read(root.join(journal::GOVERNANCE_PATH)).unwrap();
            journal::write_sections(root, &[("validation", prior)]).unwrap();
            let head = journal_bytes();
            let (receipt, expected) = fixture_receipt("current");
            journal::write_section(root, "validation", &receipt).unwrap();
            let live = journal_bytes();
            let stored = journal::parse_historical_bytes(&live).unwrap();
            assert_eq!(stored.sections["validation"]["epoch_ref"], "current");
            assert_eq!(
                stored.sections["validation"]["prediction_uses_warnings"],
                true
            );
            assert_eq!(stored.epochs.len(), 1);
            for authorize in [false, true] {
                let mut called = false;
                let result = with_reviewed_journal(root, &head, &expected, || {
                    called = true;
                    assert_eq!(journal_bytes(), head);
                    ensure!(authorize, "Controller refused");
                    Ok(())
                });
                assert!(called);
                assert_eq!(result.is_ok(), authorize);
                assert_eq!(journal_bytes(), live);
                assert_eq!(
                    journal::read_section(root, "validation").unwrap().as_ref(),
                    Some(&receipt)
                );
            }
        }
    }

    #[test]
    fn publication_rejects_unrelated_changes_and_keeps_a_newer_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        journal::write_sections(root, &[]).unwrap();
        let head = fs::read(root.join(journal::GOVERNANCE_PATH)).unwrap();
        let accepted = journal::parse_historical_bytes(&head).unwrap();
        let (receipt, expected) = fixture_receipt("current");
        journal::write_section(root, "validation", &receipt).unwrap();
        let current = journal::load(root).unwrap().unwrap();
        let mut changed = current.clone();
        changed.epochs.insert("unrelated".into(), json!({}));
        assert!(publication_receipts(accepted.clone(), changed, &expected).is_err());
        let mut changed = current.clone();
        changed.baseline.accepted_commit = Some("different".into());
        assert!(publication_receipts(accepted.clone(), changed, &expected).is_err());
        let mut changed = current.clone();
        changed.sections.get_mut("validation").unwrap()["extra"] = json!(true);
        assert!(publication_receipts(accepted.clone(), changed, &expected).is_err());
        assert!(publication_receipts(accepted, current, "wrong").is_err());

        let (newer, _) = fixture_receipt("newer");
        let result = with_reviewed_journal(root, &head, &expected, || {
            journal::write_section(root, "validation", &newer)?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(
            journal::read_section(root, "validation").unwrap(),
            Some(newer)
        );
    }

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
