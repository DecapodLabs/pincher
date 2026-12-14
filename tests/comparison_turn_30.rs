use axum::http::StatusCode;
use pincher::host_contract::{
    COMPARISON_CONTEXT_SCHEMA_VERSION, ComparisonContext, ComparisonCoverage, ComparisonRole,
    ComparisonSubjectRef, ComparisonVerdictCompleteness, HostFreshness, HostRunState, RequestMode,
    RunDetail, RunEventStore, SELECTION_CONTEXT_SCHEMA_VERSION, SelectionContext, event_types,
};
use pincher::kernel_adapter::{GovernanceKernel, NativeDecapodAdapter};
use pincher::provider::{ModelToolCall, ScriptedProvider, ScriptedTurn, SecretString};
use pincher::runtime::{PincherRuntime, StartIntentOptions};
use pincher::server::{ServerState, serve_on_listener};
use std::fs;
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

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
        ["config", "user.name", "Pincher Cmp Test"],
        ["config", "user.email", "cmp@example.com"],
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
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/auth.rs"),
        "pub fn check() -> bool { true }\n",
    )
    .unwrap();
    let kernel = NativeDecapodAdapter::new("pincher-cmp-init");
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

fn make_subject(
    role: ComparisonRole,
    repo_id: &str,
    rev: &str,
    entity_id: &str,
    label: &str,
    refs: Vec<String>,
) -> ComparisonSubjectRef {
    let total = refs.len();
    ComparisonSubjectRef {
        role,
        repo_id: repo_id.to_string(),
        revision: rev.to_string(),
        observation_id: Some(format!("obs-{entity_id}")),
        entity_kind: "evidence".to_string(),
        entity_id: entity_id.to_string(),
        label: label.to_string(),
        coverage: ComparisonCoverage::Complete,
        freshness: HostFreshness::Fresh,
        provenance: Some("source=decapod authoritative=true".to_string()),
        scope: Some("paths=src/auth.rs".to_string()),
        source_refs: refs,
        total_source_refs: total,
        truncated: false,
        available: true,
        unavailable_reason: None,
    }
}

#[test]
fn selection_context_accepts_amnion_structured_provenance_scope_freshness_and_legacy_strings_30() {
    // 1. Live Amnion structured JSON object payload (nonempty provenance + scope + tagged freshness)
    let amnion_json = serde_json::json!({
        "schema_version": SELECTION_CONTEXT_SCHEMA_VERSION,
        "repo_id": "repo:primary",
        "accepted_rev": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "entity_kind": "evidence",
        "entity_id": "ev-1",
        "label": "auth module",
        "provenance": {
            "source": "decapod",
            "transport": "cli-rpc",
            "observed_at": "2026-12-14T08:00:00Z",
            "authoritative": true
        },
        "freshness": { "stale": { "age_seconds": 42 } },
        "scope": {
            "paths": ["src/auth.rs"],
            "notes": "check auth",
            "grants_authority": false,
            "include_raw_source": false
        },
        "source_refs": ["src/auth.rs"]
    });
    let parsed: SelectionContext =
        serde_json::from_value(amnion_json).expect("Amnion structured SelectionContext must parse");
    assert_eq!(parsed.freshness, HostFreshness::Stale);
    assert!(
        parsed
            .provenance
            .as_deref()
            .unwrap()
            .contains("source=decapod")
    );
    assert!(
        parsed
            .scope
            .as_deref()
            .unwrap()
            .contains("paths=src/auth.rs")
    );

    // 2. Fail closed on authority escalation or raw source transfer inside scope object!
    let bad_auth = serde_json::json!({
        "entity_kind": "evidence",
        "entity_id": "ev-2",
        "label": "auth",
        "scope": { "paths": [], "grants_authority": true, "include_raw_source": false }
    });
    assert!(serde_json::from_value::<SelectionContext>(bad_auth).is_err());

    let bad_raw = serde_json::json!({
        "entity_kind": "evidence",
        "entity_id": "ev-3",
        "label": "auth",
        "scope": { "paths": [], "grants_authority": false, "include_raw_source": true }
    });
    assert!(serde_json::from_value::<SelectionContext>(bad_raw).is_err());

    // 3. Old client sending plain string provenance/scope/freshness still works!
    let legacy_json = serde_json::json!({
        "entity_kind": "task",
        "entity_id": "todo-1",
        "label": "legacy",
        "provenance": "decapod",
        "freshness": "fresh",
        "scope": "src/lib.rs"
    });
    let legacy: SelectionContext =
        serde_json::from_value(legacy_json).expect("Legacy SelectionContext must parse");
    assert_eq!(legacy.provenance.as_deref(), Some("decapod"));
    assert_eq!(legacy.scope.as_deref(), Some("src/lib.rs"));
    assert_eq!(legacy.freshness, HostFreshness::Fresh);
}

#[tokio::test]
async fn comparison_turn_wire_exchange_context_switch_delayed_unavailable_reversed_truncated_and_resume_30()
 {
    let repo = init_repo();
    let cache = TempDir::new().unwrap();
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-cmp-30"));

    // Scripted turns:
    // 1. Delayed response for A/B comparison (also attempts a write_file which MUST be denied read-only!)
    // 2. Follow-up turn on same run after user changes selection focus
    // 3. Unavailable-side comparison
    // 4. Truncated large reference-set comparison (>16 refs)
    // 5. Old single-subject client (no comparison_context)
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedTurn::Delayed {
            delay_ms: 40,
            deltas: vec!["Comparing rev A and rev B".to_string()],
            tool_calls: vec![ModelToolCall {
                id: "tc_ro_mut".to_string(),
                name: "write_file".to_string(),
                arguments_json: serde_json::json!({
                    "path": "src/auth.rs",
                    "content": "MUTATED\n"
                })
                .to_string(),
            }],
        },
        ScriptedTurn::Response {
            deltas: vec!["Answer bound strictly to rev A vs rev B.".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["Follow-up reply still bound to rev A vs rev B.".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["Cannot complete verdict: after side unavailable.".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["Summary covers first 16 refs only; partial evidence.".to_string()],
            tool_calls: vec![],
        },
        ScriptedTurn::Response {
            deltas: vec!["Single-subject old client reply.".to_string()],
            tool_calls: vec![],
        },
    ]));

    let store = RunEventStore::new(cache.path());
    let runtime = PincherRuntime::new(kernel, provider, store.clone(), "pincher-cmp-30");
    let token = "pincher-30-auth-token";
    let state = ServerState::new(
        runtime.clone(),
        None,
        SecretString::new(token),
        vec![repo.path().to_path_buf()],
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let srv = tokio::spawn(async move {
        serve_on_listener(listener, state, async move {
            let _ = rx.await;
        })
        .await
        .unwrap();
    });

    let client = reqwest::Client::new();
    let auth = format!("Bearer {token}");

    // Distinct revisions AND a second repo using identical labels/filenames!
    let before_a = make_subject(
        ComparisonRole::Before,
        "repo:primary",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "ent-a",
        "auth.rs",
        vec!["src/auth.rs".to_string()],
    );
    let after_b = make_subject(
        ComparisonRole::After,
        "repo:secondary",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "ent-b",
        "auth.rs",
        vec!["src/auth.rs".to_string()],
    );
    let cmp_ab = ComparisonContext::new("cmp-ab", before_a.clone(), after_b.clone());
    let cmp_ba = ComparisonContext::new("cmp-ba", after_b.clone(), before_a.clone());
    // Swapping sides MUST have a distinct fingerprint from retrying the same order!
    assert_ne!(cmp_ab.pair_fingerprint, cmp_ba.pair_fingerprint);
    assert_eq!(
        cmp_ab.pair_fingerprint,
        ComparisonContext::compute_pair_fingerprint(&before_a, &after_b)
    );

    // 1. Live wire exchange to POST /v1/explain (Amnion-format comparison payload).
    let resp = client
        .post(format!("http://{addr}/v1/explain"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "prompt": "What changed between primary@A and secondary@B?",
            "mode": "read_only",
            "synchronous": true,
            "comparison_context": cmp_ab
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let detail_ab: RunDetail = resp.json().await.unwrap();
    // Mutating tool attempted in read-only comparison was DENIED; file untouched!
    assert!(
        detail_ab
            .denied_actions
            .iter()
            .any(|d| d.code == "READ_ONLY_INQUIRY_MUTATION_DENIED")
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("src/auth.rs")).unwrap(),
        "pub fn check() -> bool { true }\n"
    );
    assert_eq!(detail_ab.comparisons.len(), 1);
    let rec_ab = &detail_ab.comparisons[0];
    assert_eq!(rec_ab.context.pair_fingerprint, cmp_ab.pair_fingerprint);
    assert_eq!(rec_ab.citations.len(), 2);
    // Citations strictly distinguish originating side & repo even with identical labels/filenames!
    assert_eq!(rec_ab.citations[0].side, ComparisonRole::Before);
    assert_eq!(rec_ab.citations[0].repo_id, "repo:primary");
    assert_eq!(
        rec_ab.citations[0].revision,
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(rec_ab.citations[1].side, ComparisonRole::After);
    assert_eq!(rec_ab.citations[1].repo_id, "repo:secondary");
    assert_eq!(
        rec_ab.citations[1].revision,
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    );

    // Verify persisted event log has comparison.bound + comparison.citations for replay!
    let evs = store
        .read_events(repo.path(), &detail_ab.summary.run_id, None)
        .unwrap();
    assert!(
        evs.iter()
            .any(|e| e.event_type == event_types::COMPARISON_BOUND)
    );
    assert!(
        evs.iter()
            .any(|e| e.event_type == event_types::COMPARISON_CITATIONS)
    );

    // 2. Context switch in flight / follow-up turn: sending a different SelectionContext
    //    must NOT alter the bound comparison pair!
    let switched_ctx = SelectionContext {
        schema_version: SELECTION_CONTEXT_SCHEMA_VERSION.to_string(),
        repo_id: Some("repo:other".to_string()),
        accepted_rev: Some("cccccccccccccccccccccccccccccccccccccccc".to_string()),
        workspace_branch: None,
        entity_kind: "task".to_string(),
        entity_id: "unrelated-task".to_string(),
        label: "unrelated".to_string(),
        provenance: None,
        freshness: HostFreshness::Fresh,
        scope: None,
        source_refs: vec![],
    };
    let resumed_ab = runtime
        .send_message_with_options(
            repo.path(),
            &detail_ab.summary.run_id,
            "Which checks still apply?",
            None,
            Some(switched_ctx),
        )
        .await
        .unwrap();
    assert_eq!(
        resumed_ab
            .summary
            .comparison_context
            .as_ref()
            .unwrap()
            .pair_fingerprint,
        cmp_ab.pair_fingerprint
    );
    assert!(resumed_ab.summary.selection_context.is_none());

    // 3. One unavailable side -> verdict completeness CANNOT be Complete (must be Inconclusive)!
    let mut unavailable_after = after_b.clone();
    unavailable_after.available = false;
    unavailable_after.coverage = ComparisonCoverage::Missing;
    unavailable_after.unavailable_reason = Some("remote mirror offline".to_string());
    let cmp_unavail = ComparisonContext::new("cmp-unavail", before_a.clone(), unavailable_after);
    let mut opts_unavail = StartIntentOptions::new(repo.path(), "Compare with missing side");
    opts_unavail.request_mode = RequestMode::ReadOnly;
    opts_unavail.comparison_context = Some(cmp_unavail);
    let detail_unavail = runtime.run_intent(opts_unavail).await.unwrap();
    assert_eq!(
        detail_unavail.comparisons[0].verdict_completeness,
        ComparisonVerdictCompleteness::Inconclusive
    );

    // 4. Large reference set crossing summary limit (>16 refs) -> truncated=true, Partial (NEVER Complete)!
    let many_refs: Vec<String> = (0..25).map(|i| format!("src/module_{i:02}.rs")).collect();
    let large_before = make_subject(
        ComparisonRole::Before,
        "repo:primary",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "ent-large",
        "large set",
        many_refs,
    );
    let cmp_large = ComparisonContext::new("cmp-large", large_before, after_b);
    let mut opts_large = StartIntentOptions::new(repo.path(), "Compare large ref set");
    opts_large.request_mode = RequestMode::ReadOnly;
    opts_large.comparison_context = Some(cmp_large);
    let detail_large = runtime.run_intent(opts_large).await.unwrap();
    assert!(detail_large.comparisons[0].context.before.truncated);
    assert_eq!(
        detail_large.comparisons[0].verdict_completeness,
        ComparisonVerdictCompleteness::Partial
    );
    assert!(
        detail_large.comparisons[0]
            .coverage_notes
            .iter()
            .any(|n| n.contains("truncated"))
    );

    // 5. Old client without comparison_context preserves single-subject contract!
    let old_resp = client
        .post(format!("http://{addr}/v1/explain"))
        .header("Authorization", &auth)
        .json(&serde_json::json!({
            "repo": repo.path().to_string_lossy(),
            "prompt": "Explain src/auth.rs",
            "synchronous": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(old_resp.status(), StatusCode::CREATED);
    let old_detail: RunDetail = old_resp.json().await.unwrap();
    assert!(old_detail.comparisons.is_empty());
    assert!(old_detail.summary.comparison_context.is_none());

    // 6. Attempting GovernedChange with comparison_context fails closed (COMPARISON_READ_ONLY_REQUIRED)!
    let mut bad_mut = StartIntentOptions::new(repo.path(), "Mutate during comparison");
    bad_mut.request_mode = RequestMode::GovernedChange;
    bad_mut.comparison_context = Some(cmp_ab);
    let blocked_mut = runtime.run_intent(bad_mut).await.unwrap();
    assert_eq!(blocked_mut.summary.state, HostRunState::Blocked);
    assert_eq!(
        blocked_mut.denied_actions[0].code,
        "COMPARISON_READ_ONLY_REQUIRED"
    );
    assert!(blocked_mut.summary.todo_id.is_none());
    assert_eq!(COMPARISON_CONTEXT_SCHEMA_VERSION, "comparison.context.v1");

    let _ = tx.send(());
    let _ = srv.await;
}
