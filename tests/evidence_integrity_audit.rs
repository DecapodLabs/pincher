use pincher::host_contract::{
    ComparisonContext, ComparisonCoverage, ComparisonRole, ComparisonSubjectRef,
    ComparisonVerdictCompleteness, HostFreshness, IndependentAssessment, ObservationCoverageStatus,
    ObservationPublicationDisposition, ObservationPublicationReceipt,
    ObservationPublicationTransition, ProgressDeltaKind, ProgressObservation, RunEventStore,
    event_types, qualify_progress_delta, reconcile_context_renewal,
    reconcile_observation_publication_receipt,
};
use pincher::kernel_adapter::{GovernanceKernel, NativeDecapodAdapter};
use pincher::provider::{ModelToolCall, ScriptedProvider, ScriptedTurn};
use pincher::runtime::{PincherRuntime, StartIntentOptions};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;

fn init_repo() -> TempDir {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["init", "-b", "main"])
            .status()
            .unwrap()
            .success()
    );
    for args in [
        ["config", "user.name", "Pincher Integrity Test"],
        ["config", "user.email", "integrity@example.com"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    fs::write(root.join("app.txt"), "v1\n").unwrap();
    let kernel = NativeDecapodAdapter::new("pincher-integrity-init");
    kernel.ensure_local_repo_initialized(root, true).unwrap();
    fs::write(
        root.join(".decapod/config.toml"),
        "schema_version = \"1.0.0\"\n[repo]\nbackend = \"local\"\nbase_branch = \"main\"\nmode = \"local\"\n",
    )
    .unwrap();
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["add", "."])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(root)
            .args(["commit", "-m", "init"])
            .status()
            .unwrap()
            .success()
    );
    dir
}

#[test]
fn observation_publication_reconcile_rejects_stale_partial_empty_and_overbudget_receipts() {
    let sha_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let sha_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // 1. Already-verified receipt for OLD commit A MUST be rejected when accepted head moved to B!
    let verified_old = ObservationPublicationReceipt {
        obligation_id: "obs-1".to_string(),
        repo_id: "DecapodLabs/pincher".to_string(),
        commit_sha: sha_a.to_string(),
        tree_sha: "1111111111111111111111111111111111111111".to_string(),
        predecessor_sha: None,
        disposition: ObservationPublicationDisposition::Verified,
        coverage: ObservationCoverageStatus::Complete,
        readback_verified: true,
        attempt_count: 1,
        max_attempts: 3,
        evidence_refs: vec!["rb:1".to_string()],
        reason_code: None,
        observed_at: "2026-12-14T10:00:00Z".to_string(),
    };
    assert!(
        matches!(
            reconcile_observation_publication_receipt(&verified_old, sha_b, false),
            ObservationPublicationTransition::RejectStaleContext { .. }
        ),
        "verified receipt for older commit must NOT return SkipAlreadyVerified for newer accepted head"
    );

    // 2. Partial/Stale coverage MUST NOT return SkipAlreadyVerified even when disposition=Verified & readback_verified=true!
    let mut partial_verified = verified_old.clone();
    partial_verified.coverage = ObservationCoverageStatus::Partial;
    assert!(
        !matches!(
            reconcile_observation_publication_receipt(&partial_verified, sha_a, false),
            ObservationPublicationTransition::SkipAlreadyVerified { .. }
        ),
        "partial coverage must never be treated as SkipAlreadyVerified"
    );

    // 3. Empty accepted_commit_sha or empty receipt commit_sha MUST fail closed (never ResumePublish)!
    let mut empty_commit = verified_old.clone();
    empty_commit.disposition = ObservationPublicationDisposition::Pending;
    empty_commit.readback_verified = false;
    empty_commit.commit_sha = "".to_string();
    assert!(
        matches!(
            reconcile_observation_publication_receipt(&empty_commit, "", false),
            ObservationPublicationTransition::BoundedStop { .. }
                | ObservationPublicationTransition::RejectStaleContext { .. }
        ),
        "empty commit context must fail closed"
    );

    // 4. Verified with readback_verified=false and Unknown MUST run VerifyReadbackOnly, never blind ResumePublish!
    let mut unverified_claim = verified_old.clone();
    unverified_claim.readback_verified = false;
    assert_eq!(
        reconcile_observation_publication_receipt(&unverified_claim, sha_a, false),
        ObservationPublicationTransition::VerifyReadbackOnly {
            obligation_id: "obs-1".to_string()
        }
    );
    let mut unknown = verified_old.clone();
    unknown.disposition = ObservationPublicationDisposition::Unknown;
    unknown.readback_verified = false;
    assert_eq!(
        reconcile_observation_publication_receipt(&unknown, sha_a, false),
        ObservationPublicationTransition::VerifyReadbackOnly {
            obligation_id: "obs-1".to_string()
        }
    );

    // 5. PublishedUnverified MUST respect max_attempts retry budget!
    let mut over_budget = verified_old;
    over_budget.disposition = ObservationPublicationDisposition::PublishedUnverified;
    over_budget.readback_verified = false;
    over_budget.attempt_count = 3;
    over_budget.max_attempts = 3;
    assert!(
        matches!(
            reconcile_observation_publication_receipt(&over_budget, sha_a, false),
            ObservationPublicationTransition::BoundedStop { .. }
        ),
        "PublishedUnverified must respect max_attempts budget"
    );
}

#[test]
fn progress_delta_and_context_renewal_never_fabricate_facts_or_fail_open() {
    // 1. qualify_progress_delta must NEVER fabricate NewVerifiedFact when all progress flags are false!
    assert_eq!(
        qualify_progress_delta(Some("fp-1"), "fp-2", false, false, false, false),
        ProgressDeltaKind::NoProgressUnchangedRetry
    );
    assert_eq!(
        qualify_progress_delta(None, "", false, false, false, false),
        ProgressDeltaKind::NoProgressUnchangedRetry
    );

    // 2. grants_readiness=true MUST fail closed at deserialization on IndependentAssessment & ProgressObservation!
    let bad_assessment = serde_json::json!({
        "assessment_id": "a-bad",
        "kind": "independent_check",
        "result": "passed",
        "applicability": "current",
        "grants_readiness": true
    });
    assert!(
        serde_json::from_value::<IndependentAssessment>(bad_assessment).is_err(),
        "IndependentAssessment with grants_readiness=true must fail closed at deserialization"
    );
    let bad_progress = serde_json::json!({
        "kind": "implementation",
        "delta": "new_verified_fact",
        "attempt": 1,
        "summary": "x",
        "grants_readiness": true
    });
    assert!(
        serde_json::from_value::<ProgressObservation>(bad_progress).is_err(),
        "ProgressObservation with grants_readiness=true must fail closed at deserialization"
    );

    // 3. reconcile_context_renewal must fail closed when expected/recorded SHA exists but live SHA is missing!
    let missing_live = reconcile_context_renewal(
        "ren-missing-live",
        "resume",
        Some("task-1".to_string()),
        Some("1111111111111111111111111111111111111111"),
        None,
        Some("2222222222222222222222222222222222222222"),
        None,
        vec![],
        vec![],
        vec![],
        0,
    );
    assert!(
        missing_live.stale_context_rejected,
        "missing live revision must fail closed as stale_context_rejected"
    );
}

#[test]
fn comparison_context_clamps_stale_unavailable_freshness_and_isolates_citation_ids() {
    let sha_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let sha_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // 1. JSON null freshness must NOT coerce to Fresh!
    let null_fresh: ComparisonSubjectRef = serde_json::from_value(serde_json::json!({
        "role": "before",
        "repo_id": "repo:1",
        "revision": sha_a,
        "entity_kind": "evidence",
        "entity_id": "e1",
        "label": "A",
        "freshness": null
    }))
    .unwrap();
    assert_ne!(
        null_fresh.freshness,
        HostFreshness::Fresh,
        "explicit JSON null freshness must never coerce to Fresh"
    );

    // 2. Stale / Unavailable freshness must clamp max_verdict_completeness below Complete!
    let mut before_stale = ComparisonSubjectRef {
        role: ComparisonRole::Before,
        repo_id: "repo:1".to_string(),
        revision: sha_a.to_string(),
        observation_id: None,
        entity_kind: "evidence".to_string(),
        entity_id: "e1".to_string(),
        label: "A".to_string(),
        coverage: ComparisonCoverage::Complete,
        freshness: HostFreshness::Stale,
        provenance: None,
        scope: None,
        source_refs: vec!["src/lib.rs".to_string()],
        total_source_refs: 1,
        truncated: false,
        available: true,
        unavailable_reason: None,
    };
    let after_fresh = ComparisonSubjectRef {
        role: ComparisonRole::After,
        repo_id: "repo:1".to_string(),
        revision: sha_b.to_string(),
        observation_id: None,
        entity_kind: "evidence".to_string(),
        entity_id: "e2".to_string(),
        label: "B".to_string(),
        coverage: ComparisonCoverage::Complete,
        freshness: HostFreshness::Fresh,
        provenance: None,
        scope: None,
        source_refs: vec!["src/lib.rs".to_string()],
        total_source_refs: 1,
        truncated: false,
        available: true,
        unavailable_reason: None,
    };
    let cmp_stale = ComparisonContext::new("cmp-shared", before_stale.clone(), after_fresh.clone());
    assert_ne!(
        cmp_stale.max_verdict_completeness(),
        ComparisonVerdictCompleteness::Complete,
        "stale input must never allow Complete verdict"
    );

    // 3. Unavailable freshness must mark citations non-resolvable and Inconclusive!
    before_stale.freshness = HostFreshness::Unavailable;
    let cmp_unavail =
        ComparisonContext::new("cmp-shared", before_stale.clone(), after_fresh.clone());
    assert_eq!(
        cmp_unavail.max_verdict_completeness(),
        ComparisonVerdictCompleteness::Inconclusive
    );
    let cits_unavail = cmp_unavail.build_side_bound_citations();
    assert!(!cits_unavail[0].resolvable);
    assert!(cits_unavail[0].limitation.is_some());

    // 4. Distinct pairs sharing comparison_id must NEVER emit colliding citation_ids!
    let mut b_before = after_fresh.clone();
    b_before.role = ComparisonRole::Before;
    let mut a_after = before_stale.clone();
    a_after.role = ComparisonRole::After;
    a_after.freshness = HostFreshness::Fresh;
    let cmp_rev = ComparisonContext::new("cmp-shared", b_before, a_after);
    let cits_1 = cmp_stale.build_side_bound_citations();
    let cits_2 = cmp_rev.build_side_bound_citations();
    assert_ne!(
        cits_1[0].citation_id, cits_2[0].citation_id,
        "distinct pairs sharing comparison_id must not collide on citation_id"
    );

    // 5. Empty/whitespace source_refs must be rejected by normalize_and_validate!
    let mut bad_ref = after_fresh.clone();
    bad_ref.source_refs = vec!["   ".to_string()];
    bad_ref.total_source_refs = 1;
    let mut a_clean = before_stale;
    a_clean.freshness = HostFreshness::Fresh;
    assert!(
        ComparisonContext::new("cmp-blank-ref", a_clean, bad_ref)
            .normalize_and_validate()
            .is_err(),
        "whitespace-only source_refs must fail validation"
    );
}

#[tokio::test]
async fn runtime_assessment_identity_dedup_abstention_and_resume_with_message_stale_rejection() {
    let repo = init_repo();
    let cache = TempDir::new().unwrap();
    let store = RunEventStore::new(cache.path());
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-int-rt"));

    let write_tc = ModelToolCall {
        id: "tc_1".to_string(),
        name: "write_file".to_string(),
        arguments_json: serde_json::json!({ "path": "app.txt", "content": "v2\n" }).to_string(),
    };
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Response {
            deltas: vec!["edit".to_string()],
            tool_calls: vec![write_tc],
        },
        ScriptedTurn::Response {
            deltas: vec!["done".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["should not execute on stale head".to_string()],
            tool_calls: vec![],
        },
    ]));

    let runtime = PincherRuntime::new(kernel, provider, store.clone(), "pincher-int-rt");
    let mut opts =
        StartIntentOptions::new(repo.path(), "Test assessment identity and stale resume");
    opts.run_project_tests = false;
    let detail = runtime.run_intent(opts).await.unwrap();
    let run_id = detail.summary.run_id.clone();
    let head_sha = detail.summary.head_sha.clone().unwrap();

    // 1. Record assessment for subject A
    let ass_a = IndependentAssessment {
        assessment_id: "ass-1".to_string(),
        subject_sha: Some(head_sha.clone()),
        criterion: Some("unit-suite".to_string()),
        kind: "independent_check".to_string(),
        result: "passed".to_string(),
        applicability: "current".to_string(),
        evidence_refs: vec!["rcpt:a".to_string()],
        limitations: vec![],
        supersedes_assessment_id: None,
        grants_readiness: false,
    };
    let after_a = runtime
        .record_independent_assessment(repo.path(), &run_id, ass_a.clone())
        .unwrap();
    assert_eq!(after_a.assessments.len(), 1);

    // 1b. Explicit abstention with NO free-form limitation MUST survive in RunDetail::assessments with grants_readiness=false!
    let abst = IndependentAssessment {
        assessment_id: "ass-abstain-1".to_string(),
        subject_sha: Some(head_sha.clone()),
        criterion: Some("perf-check".to_string()),
        kind: "independent_check".to_string(),
        result: "abstained".to_string(),
        applicability: "current".to_string(),
        evidence_refs: vec!["rcpt:abstain".to_string()],
        limitations: vec![],
        supersedes_assessment_id: None,
        grants_readiness: false,
    };
    let after_abst = runtime
        .record_independent_assessment(repo.path(), &run_id, abst)
        .unwrap();
    assert!(
        after_abst
            .assessments
            .iter()
            .any(|a| a.assessment_id == "ass-abstain-1"
                && a.result == "abstained"
                && !a.grants_readiness),
        "silent abstention must survive in RunDetail::assessments"
    );

    // 1c. Canonical supersession on same (subject_sha, criterion) succeeds when supersedes_assessment_id is set,
    //     while contradictory verdict WITHOUT supersedes_assessment_id fails closed!
    let mut unsuperseded_contra = ass_a.clone();
    unsuperseded_contra.assessment_id = "ass-contra-nosup".to_string();
    unsuperseded_contra.result = "failed".to_string();
    unsuperseded_contra.evidence_refs = vec!["rcpt:fail-nosup".to_string()];
    assert!(
        runtime
            .record_independent_assessment(repo.path(), &run_id, unsuperseded_contra)
            .is_err(),
        "contradictory verdict on same (subject, criterion) without supersedes_assessment_id must fail closed"
    );
    let mut superseded_contra = ass_a.clone();
    superseded_contra.assessment_id = "ass-2".to_string();
    superseded_contra.result = "failed".to_string();
    superseded_contra.supersedes_assessment_id = Some("ass-1".to_string());
    superseded_contra.evidence_refs = vec!["rcpt:a-superseded-fail".to_string()];
    runtime
        .record_independent_assessment(repo.path(), &run_id, superseded_contra)
        .unwrap();

    // 2. Exact duplicate retry MUST be idempotent (no duplicate assessment.observed event appended!)
    runtime
        .record_independent_assessment(repo.path(), &run_id, ass_a.clone())
        .unwrap();
    let ev_count = store
        .read_events(repo.path(), &run_id, None)
        .unwrap()
        .iter()
        .filter(|e| e.event_type == event_types::ASSESSMENT_OBSERVED)
        .count();
    assert_eq!(
        ev_count, 3,
        "exact duplicate assessment retry must be idempotent"
    );

    // 3. Same assessment_id with DIFFERENT subject MUST be rejected fail-closed!
    let mut ass_b = ass_a.clone();
    ass_b.subject_sha = Some("9999999999999999999999999999999999999999".to_string());
    ass_b.result = "failed".to_string();
    ass_b.evidence_refs = vec!["rcpt:b".to_string()];
    assert!(
        runtime
            .record_independent_assessment(repo.path(), &run_id, ass_b)
            .is_err(),
        "reusing assessment_id across distinct subjects must fail closed"
    );

    // 4. Same assessment_id with DIFFERENT criterion MUST be rejected fail-closed!
    let mut ass_crit = ass_a;
    ass_crit.criterion = Some("security-scan".to_string());
    assert!(
        runtime
            .record_independent_assessment(repo.path(), &run_id, ass_crit)
            .is_err(),
        "reusing assessment_id across distinct criteria must fail closed"
    );

    // 5. Externally advance worktree HEAD, then call resume_run WITH a message -> MUST still reject STALE_CONTEXT_REJECTED!
    let wt = Path::new(detail.summary.worktree_path.as_deref().unwrap());
    fs::write(wt.join("drift.txt"), "external\n").unwrap();
    assert!(
        Command::new("git")
            .current_dir(wt)
            .args(["add", "drift.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(wt)
            .args(["commit", "-m", "external drift"])
            .status()
            .unwrap()
            .success()
    );
    let err = runtime
        .resume_run(repo.path(), &run_id, Some("continue anyway"))
        .await
        .expect_err("resume_run with message must NOT bypass STALE_CONTEXT_REJECTED");
    assert!(
        err.to_string().contains("STALE_CONTEXT_REJECTED"),
        "expected STALE_CONTEXT_REJECTED, got: {err}"
    );
}
