//! Synthetic real-host qualification suite for DecapodLabs/pincher#60:
//! Portable bounded agent session observation, truthful exact-integer resource
//! receipts, explicit consent & immediate withdrawal boundaries, opt-in
//! metadata-only GenAI OpenTelemetry/OTLP import/export, existing Amnion/Darkmatter
//! projection consumption, and bounded whole-process overhead benchmark.

use axum::http::StatusCode;
use chrono::{Duration, Utc};
use pincher::governed_run::{
    AccountSwitchRecord, BillingBasis, CustodyBinding, ExactMicroCost, IllustrativeRateReference,
    MeterCompleteness, MeteredValue, RepositoryRef, ResourceAccountAttribution,
    ResourceMeterAccumulator, SessionRef, TaskRef,
};
use pincher::host_contract::{HostFreshness, RunEventStore};
use pincher::kernel_adapter::NativeDecapodAdapter;
use pincher::orchestration::CanonicalHarness;
use pincher::provider::{ScriptedProvider, SecretString};
use pincher::runtime::PincherRuntime;
use pincher::server::{ServerState, serve_on_listener};
use pincher::session_observation::{
    BoundedObservationLimits, DECAPOD_OBSERVATION_INGEST_SCHEMA_VERSION, GovernanceLinkage,
    HarnessLaunchOrigin, IngestionDisposition, MAX_OBSERVATION_INGEST_ENVELOPE_BYTES,
    OBSERVATION_CONSENT_WITHDRAWAL_SCHEMA_VERSION, OTEL_GENAI_SEMCONV_VERSION,
    ObservationConsentGrant, ObservationConsentScope, ObservationConsentState, ObservationScope,
    ObservedHarnessIdentity, ObservedTokenUsage, OtelAdapterError, OtelExportDestinationPolicy,
    OtlpInstrumentationScope, OtlpKeyValue, OtlpResource, OtlpResourceSpans, OtlpScopeSpans,
    OtlpSpan, OtlpSpanStatus, OtlpTraceExportPayload,
    SESSION_OBSERVATION_PROJECTION_SCHEMA_VERSION, SessionObservationEvent,
    SessionObservationEventKind, SessionObservationProjection, SessionObservationReconciler,
    ToolResultClass, default_observation_data_policy,
};
use pincher::tools::{DataGovernancePolicy, EgressPolicyMode};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn permissive_local_consent(
    consent_id: &str,
    now: chrono::DateTime<Utc>,
    expires_at: Option<chrono::DateTime<Utc>>,
    allow_otlp_import: bool,
    allow_otlp_export: bool,
) -> ObservationConsentGrant {
    ObservationConsentGrant::new(
        consent_id,
        "operator:local-qualification",
        ObservationConsentScope {
            allowed_tenants: vec![],
            allowed_repos: vec![],
            allowed_harnesses: vec![],
            allow_external_sessions: true,
            allow_otlp_import,
            allow_otlp_export,
            metadata_only: true,
        },
        now,
        expires_at,
    )
    .expect("valid consent grant")
}

fn metered_usage(
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    reasoning: u64,
    billed_micro_usd: Option<u128>,
) -> ObservedTokenUsage {
    ObservedTokenUsage {
        input_tokens: MeteredValue::observed(input),
        output_tokens: MeteredValue::observed(output),
        cache_read_tokens: MeteredValue::observed(cache_read),
        cache_write_tokens: MeteredValue::observed(cache_write),
        reasoning_tokens: MeteredValue::observed(reasoning),
        retry_waste_tokens: MeteredValue::observed(0),
        compaction_tokens: MeteredValue::unobserved("not compacted on this call"),
        billing_basis: BillingBasis::MeteredApi,
        actual_billed_micro_cost: billed_micro_usd.map(|u| {
            ExactMicroCost::metered_api(MeteredValue::observed(u), 1_000_000, "usd_micro").unwrap()
        }),
        included_allowance_usage: None,
        illustrative_list_equivalent: None,
    }
}

fn bundled_usage(
    input: u64,
    output: u64,
    allowance_units: u128,
    illustrative_micro_usd: Option<(u128, IllustrativeRateReference)>,
) -> ObservedTokenUsage {
    ObservedTokenUsage {
        input_tokens: MeteredValue::observed(input),
        output_tokens: MeteredValue::observed(output),
        cache_read_tokens: MeteredValue::unobserved("bundled provider omitted cache_read"),
        cache_write_tokens: MeteredValue::unobserved("bundled provider omitted cache_write"),
        reasoning_tokens: MeteredValue::unobserved("bundled provider omitted reasoning"),
        retry_waste_tokens: MeteredValue::observed(0),
        compaction_tokens: MeteredValue::unobserved("no compaction"),
        billing_basis: BillingBasis::IncludedOrBundled,
        actual_billed_micro_cost: None,
        included_allowance_usage: Some(
            ExactMicroCost::included_or_bundled(
                MeteredValue::observed(allowance_units),
                10_000,
                "plan_quota_bps",
            )
            .unwrap(),
        ),
        illustrative_list_equivalent: illustrative_micro_usd.map(|(u, rate_ref)| {
            ExactMicroCost::illustrative_list_equivalent(
                MeteredValue::estimated(u, "published reference card"),
                1_000_000,
                "usd_micro",
                rate_ref,
            )
            .unwrap()
        }),
    }
}

// ---------------------------------------------------------------------------
// 1. Multi-harness normalization (Pincher + externally launched harnesses)
// ---------------------------------------------------------------------------

#[test]
fn multi_harness_including_external_without_manual_lifecycle_commands_60() {
    let now = Utc::now();
    let mut rec = SessionObservationReconciler::with_default_limits();
    rec.grant_consent(permissive_local_consent(
        "consent-multi-60",
        now,
        None,
        false,
        false,
    ))
    .unwrap();

    // Harness 1: Pincher-managed session bound to repo/task/revision
    let pincher_harness = ObservedHarnessIdentity::new(
        "pincher",
        "pincher/0.5.0",
        HarnessLaunchOrigin::PincherManaged,
        Some("acct-pincher-api".to_string()),
    );
    assert_eq!(
        pincher_harness.canonical_harness,
        Some(CanonicalHarness::Pincher)
    );
    assert!(!pincher_harness.requires_manual_lifecycle_command);

    let pincher_scope = ObservationScope {
        tenant_id: Some("tenant-dev".to_string()),
        repo_id: Some("DecapodLabs/pincher".to_string()),
        worktree_path: Some("/ws/pincher-wt".to_string()),
        commit_sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
        branch: Some("agent/worker/task-60".to_string()),
        task_id: Some("code_01task60".to_string()),
        attempt: Some(1),
        run_id: Some("run_pincher_01".to_string()),
        parent_run_id: None,
        repo_root: None,
    };
    let bound_linkage = GovernanceLinkage::Bound {
        repo_id: "DecapodLabs/pincher".to_string(),
        commit_sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
        task_id: Some("code_01task60".to_string()),
        attempt: Some(1),
        worktree_path: Some("/ws/pincher-wt".to_string()),
    };

    // Harness 2: Externally launched Claude session with explicit UNBOUND governance linkage
    let claude_harness = ObservedHarnessIdentity::new(
        "claude",
        "claude-code/1.0.28",
        HarnessLaunchOrigin::ExternallyLaunched,
        Some("seat-claude-max".to_string()),
    );
    assert_eq!(
        claude_harness.canonical_harness,
        Some(CanonicalHarness::Claude)
    );
    assert!(!claude_harness.requires_manual_lifecycle_command);

    let claude_scope = ObservationScope {
        tenant_id: Some("tenant-dev".to_string()),
        repo_id: Some("DecapodLabs/pincher".to_string()),
        run_id: Some("ext_run_claude_01".to_string()),
        parent_run_id: Some("run_pincher_01".to_string()),
        ..Default::default()
    };

    // Harness 3: Externally launched Codex session with explicit UNKNOWN governance linkage
    let codex_harness = ObservedHarnessIdentity::new(
        "codex",
        "codex-cli/0.41.0",
        HarnessLaunchOrigin::ExternallyLaunched,
        None,
    );
    assert_eq!(
        codex_harness.canonical_harness,
        Some(CanonicalHarness::Codex)
    );
    let codex_scope = ObservationScope {
        tenant_id: Some("tenant-dev".to_string()),
        repo_id: Some("DecapodLabs/pincher".to_string()),
        ..Default::default()
    };

    let events = vec![
        SessionObservationEvent::new(
            "sess-pincher-1",
            "ev-p1",
            Some(1),
            pincher_harness.clone(),
            pincher_scope.clone(),
            bound_linkage.clone(),
            now,
            SessionObservationEventKind::SessionStarted,
        ),
        SessionObservationEvent::new(
            "sess-pincher-1",
            "ev-p2",
            Some(2),
            pincher_harness.clone(),
            pincher_scope.clone(),
            bound_linkage.clone(),
            now + Duration::milliseconds(100),
            SessionObservationEventKind::ModelCall {
                provider_id: "anthropic".to_string(),
                model_id: "claude-sonnet-4-5".to_string(),
                duration_ms: MeteredValue::observed(420),
                usage: metered_usage(2_000, 600, 1_200, 350, 180, Some(14_250)),
                retry_attempt: 0,
                rate_limited: false,
                finish_reason: Some("end_turn".to_string()),
            },
        ),
        SessionObservationEvent::new(
            "sess-pincher-1",
            "ev-p3",
            Some(3),
            pincher_harness.clone(),
            pincher_scope.clone(),
            bound_linkage.clone(),
            now + Duration::milliseconds(200),
            SessionObservationEventKind::ToolCall {
                tool_name: "read_file".to_string(),
                tool_call_id: Some("tc_01".to_string()),
                result_class: ToolResultClass::Succeeded,
                duration_ms: MeteredValue::observed(35),
                retry_attempt: 0,
            },
        ),
        SessionObservationEvent::new(
            "sess-pincher-1",
            "ev-p4",
            Some(4),
            pincher_harness,
            pincher_scope,
            bound_linkage,
            now + Duration::milliseconds(300),
            SessionObservationEventKind::ContextCompaction {
                tokens_before: MeteredValue::observed(84_000),
                tokens_after: MeteredValue::observed(22_000),
                compacted_tokens: MeteredValue::observed(62_000),
                trigger: "context_threshold".to_string(),
            },
        ),
        SessionObservationEvent::new(
            "sess-claude-ext",
            "ev-c1",
            Some(1),
            claude_harness.clone(),
            claude_scope.clone(),
            GovernanceLinkage::Unbound {
                reason: "launched directly in terminal outside Decapod task binding".to_string(),
            },
            now + Duration::milliseconds(10),
            SessionObservationEventKind::RunStarted {
                parent_run_id: Some("run_pincher_01".to_string()),
            },
        ),
        SessionObservationEvent::new(
            "sess-claude-ext",
            "ev-c2",
            Some(2),
            claude_harness.clone(),
            claude_scope.clone(),
            GovernanceLinkage::Unbound {
                reason: "launched directly in terminal outside Decapod task binding".to_string(),
            },
            now + Duration::milliseconds(150),
            SessionObservationEventKind::RateLimitObserved {
                provider_id: "anthropic".to_string(),
                model_id: Some("claude-sonnet-4-5".to_string()),
                retry_after_ms: MeteredValue::observed(1_500),
            },
        ),
        SessionObservationEvent::new(
            "sess-claude-ext",
            "ev-c3",
            Some(3),
            claude_harness,
            claude_scope,
            GovernanceLinkage::Unbound {
                reason: "launched directly in terminal outside Decapod task binding".to_string(),
            },
            now + Duration::milliseconds(250),
            SessionObservationEventKind::ModelCall {
                provider_id: "anthropic".to_string(),
                model_id: "claude-sonnet-4-5".to_string(),
                duration_ms: MeteredValue::observed(510),
                usage: bundled_usage(1_500, 400, 125, None),
                retry_attempt: 1,
                rate_limited: true,
                finish_reason: Some("end_turn".to_string()),
            },
        ),
        SessionObservationEvent::new(
            "sess-codex-ext",
            "ev-x1",
            Some(1),
            codex_harness,
            codex_scope,
            GovernanceLinkage::Unknown {
                reason: "external session omitted repository custody metadata".to_string(),
            },
            now + Duration::milliseconds(20),
            SessionObservationEventKind::ToolCall {
                tool_name: "shell_exec".to_string(),
                tool_call_id: Some("tc_x1".to_string()),
                result_class: ToolResultClass::Denied,
                duration_ms: MeteredValue::observed(12),
                retry_attempt: 0,
            },
        ),
    ];

    let dispositions = rec.ingest_batch(events, now + Duration::seconds(1));
    assert!(
        dispositions
            .iter()
            .all(|d| matches!(d, IngestionDisposition::Accepted { .. }))
    );

    let proj = rec.project(
        Some("tenant-dev"),
        Some("DecapodLabs/pincher"),
        now + Duration::seconds(2),
    );
    assert_eq!(
        proj.schema_version,
        SESSION_OBSERVATION_PROJECTION_SCHEMA_VERSION
    );
    assert!(!proj.grants_readiness);
    assert!(!proj.network_egress_performed);
    assert!(!proj.idle_polling_enabled);
    assert_eq!(proj.sessions.len(), 3);

    let p_rollup = proj
        .sessions
        .iter()
        .find(|s| s.session_id == "sess-pincher-1")
        .unwrap();
    assert!(p_rollup.governance_linkage.is_bound());
    assert!(!p_rollup.grants_readiness);
    assert_eq!(p_rollup.model_call_count, 1);
    assert_eq!(p_rollup.tool_call_count, 1);
    assert_eq!(p_rollup.compaction_count, 1);
    assert_eq!(
        p_rollup.resource_receipt.input_tokens.exact_observed(),
        Some(2_000)
    );
    assert_eq!(
        p_rollup.resource_receipt.output_tokens.exact_observed(),
        Some(600)
    );
    assert_eq!(
        p_rollup
            .resource_receipt
            .cached_input_tokens
            .exact_observed(),
        Some(1_200)
    );
    assert_eq!(
        p_rollup
            .resource_receipt
            .cache_write_tokens
            .as_ref()
            .and_then(|v| v.exact_observed()),
        Some(350)
    );
    assert_eq!(
        p_rollup.resource_receipt.reasoning_tokens.exact_observed(),
        Some(180)
    );
    assert_eq!(
        p_rollup
            .resource_receipt
            .compaction_tokens
            .as_ref()
            .and_then(|v| v.exact_observed()),
        Some(62_000)
    );
    assert_eq!(
        p_rollup.resource_receipt.billing_basis,
        BillingBasis::MeteredApi
    );
    assert_eq!(
        p_rollup
            .resource_receipt
            .micro_cost
            .as_ref()
            .and_then(|c| c.micro_units.exact_observed()),
        Some(14_250)
    );

    let c_rollup = proj
        .sessions
        .iter()
        .find(|s| s.session_id == "sess-claude-ext")
        .unwrap();
    assert_eq!(
        c_rollup.harness.launch_origin,
        HarnessLaunchOrigin::ExternallyLaunched
    );
    assert!(matches!(
        c_rollup.governance_linkage,
        GovernanceLinkage::Unbound { .. }
    ));
    assert_eq!(c_rollup.retry_count, 1);
    assert_eq!(c_rollup.rate_limit_count, 2);
    assert_eq!(
        c_rollup.resource_receipt.billing_basis,
        BillingBasis::IncludedOrBundled
    );
    assert!(
        c_rollup.resource_receipt.micro_cost.is_none(),
        "bundled plan must NEVER fabricate metered API micro_cost"
    );
    assert_eq!(
        c_rollup
            .resource_receipt
            .included_allowance_usage
            .as_ref()
            .and_then(|c| c.micro_units.exact_observed()),
        Some(125)
    );

    let x_rollup = proj
        .sessions
        .iter()
        .find(|s| s.session_id == "sess-codex-ext")
        .unwrap();
    assert!(matches!(
        x_rollup.governance_linkage,
        GovernanceLinkage::Unknown { .. }
    ));
    assert!(matches!(
        x_rollup.resource_receipt.input_tokens,
        MeteredValue::Unobserved { .. }
    ));

    // Tampered authority flags in serialized JSON MUST fail closed on deserialization!
    let mut raw = serde_json::to_value(&proj.events[0]).unwrap();
    raw["grants_readiness"] = serde_json::json!(true);
    assert!(serde_json::from_value::<SessionObservationEvent>(raw).is_err());

    let mut raw_custody = serde_json::to_value(&proj.events[0]).unwrap();
    raw_custody["infers_custody"] = serde_json::json!(true);
    assert!(serde_json::from_value::<SessionObservationEvent>(raw_custody).is_err());

    let mut raw_spend = serde_json::to_value(&proj.events[0]).unwrap();
    raw_spend["grants_spending_authority"] = serde_json::json!(true);
    assert!(serde_json::from_value::<SessionObservationEvent>(raw_spend).is_err());
}

// ---------------------------------------------------------------------------
// 2. Host restart, account switch, deduplication & usage corrections
// ---------------------------------------------------------------------------

#[test]
fn host_restart_and_account_switch_dedup_and_corrections_60() {
    let dir = TempDir::new().unwrap();
    let store = RunEventStore::new(dir.path());
    let now = Utc::now();

    let scope = ObservationScope {
        tenant_id: Some("tenant-ops".to_string()),
        repo_id: Some("DecapodLabs/pincher".to_string()),
        commit_sha: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string()),
        ..Default::default()
    };
    let linkage = GovernanceLinkage::Bound {
        repo_id: "DecapodLabs/pincher".to_string(),
        commit_sha: Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string()),
        task_id: Some("code_01restart".to_string()),
        attempt: Some(1),
        worktree_path: None,
    };

    let ev_call_1 = SessionObservationEvent::new(
        "sess-restart-1",
        "evt-001",
        Some(1),
        ObservedHarnessIdentity::new(
            "claude",
            "claude-code/1.0.28",
            HarnessLaunchOrigin::ExternallyLaunched,
            Some("acct-team-a".to_string()),
        ),
        scope.clone(),
        linkage.clone(),
        now,
        SessionObservationEventKind::ModelCall {
            provider_id: "anthropic".to_string(),
            model_id: "claude-sonnet-4-5".to_string(),
            duration_ms: MeteredValue::observed(300),
            usage: metered_usage(1_000, 250, 100, 50, 0, Some(9_000)),
            retry_attempt: 0,
            rate_limited: false,
            finish_reason: Some("end_turn".to_string()),
        },
    );
    let ev_switch = SessionObservationEvent::new(
        "sess-restart-1",
        "evt-002",
        Some(2),
        ObservedHarnessIdentity::new(
            "claude",
            "claude-code/1.0.28",
            HarnessLaunchOrigin::ExternallyLaunched,
            Some("acct-team-b".to_string()),
        ),
        scope.clone(),
        linkage.clone(),
        now + Duration::seconds(2),
        SessionObservationEventKind::AccountSwitched {
            previous_account_id: Some("acct-team-a".to_string()),
            new_account_id: "acct-team-b".to_string(),
            provider_id: Some("anthropic".to_string()),
        },
    );

    {
        let mut rec = SessionObservationReconciler::load_or_new(
            &store,
            "host-restart-ns",
            BoundedObservationLimits::default(),
            default_observation_data_policy(),
        )
        .unwrap();
        rec.grant_consent(permissive_local_consent(
            "consent-restart",
            now,
            None,
            false,
            false,
        ))
        .unwrap();
        assert!(matches!(
            rec.ingest_event(ev_call_1.clone(), now),
            IngestionDisposition::Accepted { .. }
        ));
        assert!(matches!(
            rec.ingest_event(ev_switch.clone(), now + Duration::seconds(2)),
            IngestionDisposition::Accepted { .. }
        ));
        // Persist is atomic; drop `rec` to simulate full host process restart.
    }

    // Reload fresh reconciler after simulated host restart.
    let mut rec_restarted = SessionObservationReconciler::load_or_new(
        &store,
        "host-restart-ns",
        BoundedObservationLimits::default(),
        default_observation_data_policy(),
    )
    .unwrap();

    // Replay overlapping pre-restart events -> MUST deduplicate with ZERO double-counting!
    assert!(matches!(
        rec_restarted.ingest_event(ev_call_1, now + Duration::seconds(5)),
        IngestionDisposition::DuplicateIgnored { .. }
    ));
    assert!(matches!(
        rec_restarted.ingest_event(ev_switch, now + Duration::seconds(5)),
        IngestionDisposition::DuplicateIgnored { .. }
    ));
    assert_eq!(rec_restarted.backpressure().duplicate_events_ignored, 2);

    // Ingest post-restart usage correction superseding `evt-001` (replaces 1000->1200 input, 9000->10500 cost)
    let ev_correction = SessionObservationEvent::new(
        "sess-restart-1",
        "evt-003",
        Some(3),
        ObservedHarnessIdentity::new(
            "claude",
            "claude-code/1.0.28",
            HarnessLaunchOrigin::ExternallyLaunched,
            Some("acct-team-b".to_string()),
        ),
        scope.clone(),
        linkage.clone(),
        now + Duration::seconds(6),
        SessionObservationEventKind::UsageCorrection {
            supersedes_source_event_id: "evt-001".to_string(),
            provider_id: "anthropic".to_string(),
            model_id: "claude-sonnet-4-5".to_string(),
            corrected_usage: metered_usage(1_200, 260, 100, 50, 0, Some(10_500)),
            reason: "provider final billing adjustment".to_string(),
        },
    );
    // And a second post-switch model call under acct-team-b.
    let ev_call_2 = SessionObservationEvent::new(
        "sess-restart-1",
        "evt-004",
        Some(4),
        ObservedHarnessIdentity::new(
            "claude",
            "claude-code/1.0.28",
            HarnessLaunchOrigin::ExternallyLaunched,
            Some("acct-team-b".to_string()),
        ),
        scope,
        linkage,
        now + Duration::seconds(7),
        SessionObservationEventKind::ModelCall {
            provider_id: "anthropic".to_string(),
            model_id: "claude-sonnet-4-5".to_string(),
            duration_ms: MeteredValue::observed(200),
            usage: metered_usage(500, 100, 0, 0, 40, Some(4_500)),
            retry_attempt: 0,
            rate_limited: false,
            finish_reason: Some("end_turn".to_string()),
        },
    );
    assert!(matches!(
        rec_restarted.ingest_event(ev_correction, now + Duration::seconds(6)),
        IngestionDisposition::Accepted { .. }
    ));
    assert!(matches!(
        rec_restarted.ingest_event(ev_call_2, now + Duration::seconds(7)),
        IngestionDisposition::Accepted { .. }
    ));

    let proj = rec_restarted.project(
        Some("tenant-ops"),
        Some("DecapodLabs/pincher"),
        now + Duration::seconds(8),
    );
    assert_eq!(proj.sessions.len(), 1);
    let rollup = &proj.sessions[0];
    // Corrected 1200 + second call 500 = 1700 (NOT 1000 + 1200 + 500 = 2700!)
    assert_eq!(
        rollup.resource_receipt.input_tokens.exact_observed(),
        Some(1_700)
    );
    assert_eq!(
        rollup.resource_receipt.output_tokens.exact_observed(),
        Some(360)
    );
    assert_eq!(
        rollup
            .resource_receipt
            .micro_cost
            .as_ref()
            .and_then(|c| c.micro_units.exact_observed()),
        Some(15_000)
    );
    let attr = rollup
        .resource_receipt
        .account_attribution
        .as_ref()
        .expect("account attribution preserved");
    assert_eq!(attr.account_id.as_deref(), Some("acct-team-b"));
    assert!(attr.switch_count >= 1);
    assert!(!attr.grants_spending_authority);

    // Tampering `grants_spending_authority = true` fails closed!
    let tampered = serde_json::json!({
        "account_id": "acct-team-b",
        "grants_spending_authority": true
    });
    assert!(serde_json::from_value::<ResourceAccountAttribution>(tampered).is_err());
}

// ---------------------------------------------------------------------------
// 3. Truthful meters: Unknown vs 0, Estimated vs Observed, BillingBasis separation
// ---------------------------------------------------------------------------

#[test]
fn truthful_metering_unknown_vs_zero_estimated_vs_observed_and_billing_separation_60() {
    let now = Utc::now();
    let custody = CustodyBinding {
        repository: Some(RepositoryRef::new("pincher").unwrap()),
        session: Some(SessionRef::new("sess-meter-60").unwrap()),
        task: Some(TaskRef::new("task-60").unwrap()),
        work_unit: None,
        workspace: None,
    };
    let mut acc =
        ResourceMeterAccumulator::new("run-meter-60", custody, "claude-sonnet-4-5", "anthropic");

    // 1. Unknown meter NEVER coerces to 0.
    assert!(matches!(acc.input_tokens, MeteredValue::Unobserved { .. }));
    assert_eq!(acc.input_tokens.exact_observed(), None);
    assert_eq!(acc.billing_basis, BillingBasis::Unknown);

    // 2. Estimated stays explicitly Estimated (never Observed, never Complete).
    acc.record_estimated_token_usage(Some(1_400), Some(320), "tokenizer heuristic");
    assert!(acc.input_tokens.is_estimated());
    assert_eq!(acc.input_tokens.exact_observed(), None);
    assert_eq!(
        acc.input_tokens.estimated_value(),
        Some((1_400, "tokenizer heuristic"))
    );
    assert_eq!(acc.completeness(), MeterCompleteness::Incomplete);

    // Adding an observed delta to an estimated counter keeps it Estimated (never masquerades as Observed!).
    acc.input_tokens.add_observed(100);
    assert!(acc.input_tokens.is_estimated());
    assert_eq!(acc.input_tokens.exact_observed(), None);
    assert_eq!(
        acc.input_tokens.estimated_value().map(|(v, _)| v),
        Some(1_500)
    );

    // Exact-integer serde roundtrip for Estimated (rejects floats & negatives!).
    let est_json =
        serde_json::to_string(&MeteredValue::estimated(u128::MAX - 5, "extrapolated")).unwrap();
    let est_rt: MeteredValue<u128> = serde_json::from_str(&est_json).unwrap();
    assert_eq!(
        est_rt,
        MeteredValue::estimated(u128::MAX - 5, "extrapolated")
    );
    assert!(
        serde_json::from_str::<MeteredValue<u64>>(
            r#"{"status":"estimated","value":12.5,"basis":"float"}"#
        )
        .is_err()
    );

    // 3. Strict BillingBasis separation:
    // Bundled allowance NEVER enters actual billed `micro_cost`.
    let bundled =
        ExactMicroCost::included_or_bundled(MeteredValue::observed(250), 10_000, "plan_quota_bps")
            .unwrap();
    assert!(
        acc.set_or_add_typed_micro_cost(bundled).is_err(),
        "must reject recording bundled allowance as metered micro_cost"
    );
    acc.record_bundled_allowance_usage(MeteredValue::observed(250), 10_000, "plan_quota_bps")
        .unwrap();
    assert!(acc.micro_cost.is_none());
    assert_eq!(acc.billing_basis, BillingBasis::IncludedOrBundled);

    // Illustrative list-equivalent requires timestamped model/rate/currency and NEVER enters billed `micro_cost`.
    assert!(
        ExactMicroCost::with_basis(
            MeteredValue::estimated(5_000, "list card"),
            1_000_000,
            "usd_micro",
            BillingBasis::IllustrativeListEquivalent,
            None,
        )
        .is_err(),
        "illustrative_list_equivalent must require timestamped rate reference"
    );
    let rate_ref =
        IllustrativeRateReference::new("claude-sonnet-4-5", "list-2026-q4", "USD", now).unwrap();
    let illus = ExactMicroCost::illustrative_list_equivalent(
        MeteredValue::estimated(5_000, "list card"),
        1_000_000,
        "usd_micro",
        rate_ref.clone(),
    )
    .unwrap();
    assert!(
        acc.set_or_add_typed_micro_cost(illus).is_err(),
        "must reject recording illustrative valuation as billed micro_cost"
    );
    acc.record_illustrative_list_equivalent(
        MeteredValue::estimated(5_000, "list card"),
        1_000_000,
        "usd_micro",
        rate_ref,
    )
    .unwrap();
    assert!(acc.micro_cost.is_none());
    assert!(acc.illustrative_list_equivalent.is_some());

    // Account switch tracking with non-authority invariant.
    acc.record_account_switch(
        "acct-pro-01",
        Some("anthropic".to_string()),
        now,
        "profile switch",
    );
    let receipt = acc.finalize_receipt(None);
    assert_eq!(receipt.receipt_digest, receipt.compute_digest());
    assert!(receipt.micro_cost.is_none());
    assert!(receipt.included_allowance_usage.is_some());
    assert!(receipt.illustrative_list_equivalent.is_some());
    let attr = receipt.account_attribution.as_ref().unwrap();
    assert!(!attr.grants_spending_authority);
    assert_eq!(attr.switch_count, 1);
    assert!(matches!(
        attr.switches.first(),
        Some(AccountSwitchRecord { new_account_id, .. }) if new_account_id == "acct-pro-01"
    ));

    // Separate receipt for actual MeteredApi spend proves clean separation.
    let mut api_acc = ResourceMeterAccumulator::new(
        "run-metered-api",
        CustodyBinding::default(),
        "gpt-5.3-codex",
        "openai",
    );
    api_acc.record_extended_token_usage(
        Some(1_000),
        Some(400),
        Some(200),
        Some(150),
        Some(80),
        Some(0),
        false,
    );
    api_acc.record_wall_clock_ms(400);
    api_acc.record_sandbox_cpu_ms(60);
    api_acc
        .record_metered_api_cost(22_500, 1_000_000, "usd_micro")
        .unwrap();
    let api_receipt = api_acc.finalize_receipt(None);
    assert_eq!(api_receipt.billing_basis, BillingBasis::MeteredApi);
    assert_eq!(api_receipt.completeness, MeterCompleteness::Complete);
    assert_eq!(
        api_receipt
            .micro_cost
            .as_ref()
            .and_then(|c| c.micro_units.exact_observed()),
        Some(22_500)
    );
    assert!(api_receipt.included_allowance_usage.is_none());
}

// ---------------------------------------------------------------------------
// 4. Out-of-order, late, duplicate, oversized, and bounded ring backpressure
// ---------------------------------------------------------------------------

#[test]
fn out_of_order_late_duplicate_dropped_events_and_ring_backpressure_60() {
    let now = Utc::now();
    let limits = BoundedObservationLimits {
        max_total_events: 6,
        max_events_per_session: 5,
        max_dedup_keys: 64,
        max_sessions: 16,
        max_event_bytes: 2_048,
        max_diagnostics_entries: 16,
    };
    let mut rec = SessionObservationReconciler::new(limits, default_observation_data_policy());
    rec.grant_consent(permissive_local_consent(
        "consent-bp",
        now,
        None,
        false,
        false,
    ))
    .unwrap();

    let harness = ObservedHarnessIdentity::new(
        "codex",
        "codex-cli/0.41.0",
        HarnessLaunchOrigin::ExternallyLaunched,
        None,
    );
    let mk = |eid: &str, seq: Option<u64>, fresh_until: Option<chrono::DateTime<Utc>>| {
        let mut ev = SessionObservationEvent::new(
            "sess-bp",
            eid,
            seq,
            harness.clone(),
            ObservationScope {
                repo_id: Some("repo-bp".to_string()),
                ..Default::default()
            },
            GovernanceLinkage::Unbound {
                reason: "external".to_string(),
            },
            now,
            SessionObservationEventKind::ToolCall {
                tool_name: "grep".to_string(),
                tool_call_id: None,
                result_class: ToolResultClass::Succeeded,
                duration_ms: MeteredValue::observed(10),
                retry_attempt: 0,
            },
        );
        ev.fresh_until = fresh_until;
        ev
    };

    // Seq 1, 2 in order.
    assert!(matches!(
        rec.ingest_event(mk("e1", Some(1), None), now),
        IngestionDisposition::Accepted {
            out_of_order: false,
            gap_detected: false,
            ..
        }
    ));
    assert!(matches!(
        rec.ingest_event(mk("e2", Some(2), None), now),
        IngestionDisposition::Accepted { .. }
    ));

    // Seq 5 arrives -> detects gap [3, 4]!
    assert!(matches!(
        rec.ingest_event(mk("e5", Some(5), None), now),
        IngestionDisposition::Accepted {
            gap_detected: true,
            ..
        }
    ));
    assert_eq!(rec.backpressure().gap_events_missing, 2);

    // Late out-of-order seq 3 arrives -> closes seq 3, leaving seq 4 still missing.
    assert!(matches!(
        rec.ingest_event(mk("e3", Some(3), None), now),
        IngestionDisposition::Accepted {
            out_of_order: true,
            late: true,
            gap_resolved: false,
            ..
        }
    ));
    assert_eq!(rec.backpressure().out_of_order_events, 1);
    assert_eq!(rec.backpressure().gap_events_missing, 1);

    // Duplicate event ignored cleanly.
    assert!(matches!(
        rec.ingest_event(mk("e2", Some(2), None), now),
        IngestionDisposition::DuplicateIgnored { .. }
    ));
    assert_eq!(rec.backpressure().duplicate_events_ignored, 1);

    // Oversized event rejected fail-closed.
    let mut huge = mk("e-huge", Some(6), None);
    huge.metadata.insert("note".to_string(), "x".repeat(3_000));
    // Note: individual metadata value is bounded to 512 chars; pack enough distinct keys to exceed 2048 bytes.
    for idx in 0..20 {
        huge.metadata.insert(format!("k_{idx:02}"), "v".repeat(200));
    }
    assert!(matches!(
        rec.ingest_event(huge, now),
        IngestionDisposition::Rejected { ref code, .. } if code == "OBSERVATION_EVENT_OVERSIZED"
    ));
    assert_eq!(rec.backpressure().rejected_oversized_events, 1);

    // Late post-fresh_until events trigger bounded ring eviction and backpressure accounting.
    for idx in 6..=10u64 {
        let _ = rec.ingest_event(
            mk(
                &format!("e{idx}"),
                Some(idx),
                Some(now - Duration::seconds(30)),
            ),
            now,
        );
    }

    let proj = rec.project(None, Some("repo-bp"), now);
    assert!(proj.backpressure.dropped_events >= 4);
    assert!(proj.events.len() <= 5);
    assert!(proj.backpressure.backpressure_active);
    assert!(proj.backpressure.late_events >= 5);
    assert!(
        proj.events
            .iter()
            .any(|e| e.freshness == HostFreshness::Stale),
        "late/out-of-order events must explicitly degrade freshness to Stale"
    );
    assert_eq!(proj.open_gaps.len(), 1);
    assert_eq!(proj.open_gaps[0].missing_sequences, vec![4]);
    assert!(proj.diagnostics.len() <= 16);
}

// ---------------------------------------------------------------------------
// 5. Unrelated repository & tenant isolation + cache invalidation
// ---------------------------------------------------------------------------

#[test]
fn unrelated_repo_and_tenant_scope_isolation_and_cache_invalidation_60() {
    let now = Utc::now();
    let mut rec = SessionObservationReconciler::with_default_limits();
    rec.grant_consent(permissive_local_consent(
        "consent-iso",
        now,
        None,
        false,
        false,
    ))
    .unwrap();

    let mk = |sid: &str, eid: &str, tenant: &str, repo: &str| {
        SessionObservationEvent::new(
            sid,
            eid,
            Some(1),
            ObservedHarnessIdentity::new(
                "pincher",
                "pincher/0.5.0",
                HarnessLaunchOrigin::PincherManaged,
                None,
            ),
            ObservationScope {
                tenant_id: Some(tenant.to_string()),
                repo_id: Some(repo.to_string()),
                ..Default::default()
            },
            GovernanceLinkage::Unbound {
                reason: "scope isolation test".to_string(),
            },
            now,
            SessionObservationEventKind::SessionStarted,
        )
    };

    rec.ingest_event(mk("s-a1", "e1", "tenant-a", "org/repo-alpha"), now);
    rec.ingest_event(mk("s-a2", "e2", "tenant-a", "org/repo-beta"), now);
    rec.ingest_event(mk("s-b1", "e3", "tenant-b", "org/repo-alpha"), now);

    let p1 = rec.project(Some("tenant-a"), Some("org/repo-alpha"), now);
    assert_eq!(p1.sessions.len(), 1);
    assert_eq!(p1.sessions[0].session_id, "s-a1");
    assert_eq!(p1.events.len(), 1);
    assert_eq!(rec.cached_projection_count(), 1);

    // Same revision returns cached projection.
    let p1_cached = rec.project(
        Some("tenant-a"),
        Some("org/repo-alpha"),
        now + Duration::seconds(1),
    );
    assert_eq!(p1_cached.projection_revision, p1.projection_revision);
    assert_eq!(p1_cached.generated_at, p1.generated_at);

    // New event invalidates cached projections immediately.
    rec.ingest_event(
        mk("s-a1", "e4", "tenant-a", "org/repo-alpha"),
        now + Duration::seconds(2),
    );
    assert_eq!(rec.cached_projection_count(), 0);
    let p2 = rec.project(
        Some("tenant-a"),
        Some("org/repo-alpha"),
        now + Duration::seconds(3),
    );
    assert!(p2.projection_revision > p1.projection_revision);
    assert_eq!(p2.events.len(), 2);
    // Unrelated repo-beta and tenant-b NEVER leak into tenant-a/repo-alpha.
    assert!(p2.sessions.iter().all(|s| {
        s.scope.tenant_id.as_deref() == Some("tenant-a")
            && s.scope.repo_id.as_deref() == Some("org/repo-alpha")
    }));
}

// ---------------------------------------------------------------------------
// 6. Explicit consent gate, expiry, and immediate withdrawal receipt across restart
// ---------------------------------------------------------------------------

#[test]
fn explicit_consent_gate_expiry_and_immediate_withdrawal_boundary_60() {
    let dir = TempDir::new().unwrap();
    let store = RunEventStore::new(dir.path());
    let now = Utc::now();

    let mut rec = SessionObservationReconciler::load_or_new(
        &store,
        "consent-boundary-ns",
        BoundedObservationLimits::default(),
        default_observation_data_policy(),
    )
    .unwrap();

    let ext_event = SessionObservationEvent::new(
        "sess-consent-1",
        "ev-c1",
        Some(1),
        ObservedHarnessIdentity::new(
            "claude",
            "claude-code/1.0.28",
            HarnessLaunchOrigin::ExternallyLaunched,
            None,
        ),
        ObservationScope {
            tenant_id: Some("tenant-1".to_string()),
            repo_id: Some("org/repo-1".to_string()),
            ..Default::default()
        },
        GovernanceLinkage::Unbound {
            reason: "external".to_string(),
        },
        now,
        SessionObservationEventKind::SessionStarted,
    );

    // 1. Without consent -> fail closed (preserving autonomy NEVER implies permission to observe!).
    assert!(matches!(
        rec.ingest_event(ext_event.clone(), now),
        IngestionDisposition::Rejected { ref code, .. } if code == "CONSENT_NOT_GRANTED"
    ));

    // 2. Consent without allow_external_sessions rejects externally launched session.
    let internal_only = ObservationConsentGrant::new(
        "consent-internal-only",
        "operator:1",
        ObservationConsentScope {
            allowed_tenants: vec!["tenant-1".to_string()],
            allowed_repos: vec!["org/repo-1".to_string()],
            allowed_harnesses: vec!["pincher".to_string(), "claude".to_string()],
            allow_external_sessions: false,
            allow_otlp_import: false,
            allow_otlp_export: false,
            metadata_only: true,
        },
        now,
        Some(now + Duration::minutes(5)),
    )
    .unwrap();
    rec.grant_consent(internal_only).unwrap();
    assert!(matches!(
        rec.ingest_event(ext_event.clone(), now),
        IngestionDisposition::Rejected { ref code, .. } if code == "CONSENT_EXTERNAL_SESSION_DENIED"
    ));

    // 3. Grant scoped active consent with expiry; verify active ingestion works, then expiry rejects.
    let active_consent = ObservationConsentGrant::new(
        "consent-active-60",
        "operator:1",
        ObservationConsentScope {
            allowed_tenants: vec!["tenant-1".to_string()],
            allowed_repos: vec!["org/repo-1".to_string()],
            allowed_harnesses: vec!["claude".to_string()],
            allow_external_sessions: true,
            allow_otlp_import: true,
            allow_otlp_export: true,
            metadata_only: true,
        },
        now,
        Some(now + Duration::minutes(10)),
    )
    .unwrap();
    rec.grant_consent(active_consent).unwrap();
    assert!(matches!(
        rec.ingest_event(ext_event.clone(), now + Duration::seconds(1)),
        IngestionDisposition::Accepted { .. }
    ));

    // Populate projection cache.
    let cached = rec.project(
        Some("tenant-1"),
        Some("org/repo-1"),
        now + Duration::seconds(2),
    );
    assert_eq!(cached.sessions.len(), 1);
    assert_eq!(rec.cached_projection_count(), 1);

    // Past expiry -> fails closed & invalidates cache!
    let mut expired_ev = ext_event.clone();
    expired_ev.source_event_id = "ev-expired".to_string();
    assert!(matches!(
        rec.ingest_event(expired_ev, now + Duration::minutes(11)),
        IngestionDisposition::Rejected { ref code, .. } if code == "CONSENT_EXPIRED"
    ));
    assert_eq!(rec.cached_projection_count(), 0);

    // Re-populate cache while still inside window, then immediately withdraw consent!
    let _ = rec.project(
        Some("tenant-1"),
        Some("org/repo-1"),
        now + Duration::seconds(3),
    );
    assert_eq!(rec.cached_projection_count(), 1);

    let withdrawal_time = now + Duration::seconds(4);
    let receipt = rec
        .withdraw_consent(
            "user revoked observation with secret sk-proj-shouldNotLeak123456",
            withdrawal_time,
        )
        .unwrap();
    assert_eq!(
        receipt.schema_version,
        OBSERVATION_CONSENT_WITHDRAWAL_SCHEMA_VERSION
    );
    assert_eq!(receipt.consent_id, "consent-active-60");
    assert!(receipt.effective_immediately);
    assert!(receipt.purged_cached_projections);
    assert!(receipt.subsequent_ingestion_blocked);
    assert!(receipt.subsequent_export_blocked);
    assert!(!receipt.grants_readiness);
    assert_eq!(receipt.receipt_digest, receipt.compute_digest());
    assert!(!receipt.reason.contains("shouldNotLeak"));
    assert_eq!(rec.cached_projection_count(), 0);

    // Projection immediately purged & marked Withdrawn.
    let after_withdraw = rec.project(Some("tenant-1"), Some("org/repo-1"), withdrawal_time);
    assert_eq!(
        after_withdraw.consent_state,
        ObservationConsentState::Withdrawn
    );
    assert!(after_withdraw.sessions.is_empty());
    assert!(after_withdraw.events.is_empty());

    // Subsequent ingestion and OTLP export fail closed immediately.
    let mut post_ev = ext_event.clone();
    post_ev.source_event_id = "ev-post-withdraw".to_string();
    assert!(matches!(
        rec.ingest_event(post_ev.clone(), withdrawal_time + Duration::seconds(1)),
        IngestionDisposition::Rejected { ref code, .. } if code == "CONSENT_WITHDRAWN"
    ));
    let export_policy = OtelExportDestinationPolicy {
        enabled: true,
        local_only_mode: false,
        allowed_destinations: vec!["https://otel.trusted.example/v1/traces".to_string()],
        ..Default::default()
    };
    let export_err = rec
        .export_otlp_json(
            &export_policy,
            "https://otel.trusted.example/v1/traces",
            Some("tenant-1"),
            Some("org/repo-1"),
            withdrawal_time + Duration::seconds(1),
        )
        .unwrap_err();
    assert_eq!(export_err.code(), "CONSENT_WITHDRAWN");

    // Restart reconciler from persisted state -> withdrawal STILL enforced!
    drop(rec);
    let mut rec_after_restart = SessionObservationReconciler::load_or_new(
        &store,
        "consent-boundary-ns",
        BoundedObservationLimits::default(),
        default_observation_data_policy(),
    )
    .unwrap();
    assert_eq!(
        rec_after_restart.consent_state(withdrawal_time + Duration::seconds(2)),
        ObservationConsentState::Withdrawn
    );
    assert!(matches!(
        rec_after_restart.ingest_event(post_ev, withdrawal_time + Duration::seconds(2)),
        IngestionDisposition::Rejected { ref code, .. } if code == "CONSENT_WITHDRAWN"
    ));
}

// ---------------------------------------------------------------------------
// 7. Opt-in GenAI OTel/OTLP: redaction, malformed/injected spans, denied dests,
//    round-trip interop, and non-double-counting
// ---------------------------------------------------------------------------

#[test]
fn otel_otlp_source_redaction_malformed_injected_spans_denied_destinations_and_non_double_counting_60()
 {
    let now = Utc::now();
    let mut rec = SessionObservationReconciler::with_default_limits();
    rec.grant_consent(permissive_local_consent(
        "consent-otel",
        now,
        None,
        true,
        true,
    ))
    .unwrap();

    // Event containing sensitive metadata keys + secrets + PII in allowed metadata.
    let leaked_key = ["sk", "proj", "otelSecretLeak987654"].join("-");
    let mut ev = SessionObservationEvent::new(
        "sess-otel-1",
        "ev-otel-1",
        Some(1),
        ObservedHarnessIdentity::new(
            "pincher",
            "pincher/0.5.0",
            HarnessLaunchOrigin::PincherManaged,
            Some("acct-otel".to_string()),
        ),
        ObservationScope {
            tenant_id: Some("tenant-otel".to_string()),
            repo_id: Some("DecapodLabs/pincher".to_string()),
            commit_sha: Some("cccccccccccccccccccccccccccccccccccccccc".to_string()),
            ..Default::default()
        },
        GovernanceLinkage::Bound {
            repo_id: "DecapodLabs/pincher".to_string(),
            commit_sha: Some("cccccccccccccccccccccccccccccccccccccccc".to_string()),
            task_id: Some("code_01otel".to_string()),
            attempt: Some(1),
            worktree_path: None,
        },
        now,
        SessionObservationEventKind::ModelCall {
            provider_id: "anthropic".to_string(),
            model_id: "claude-sonnet-4-5".to_string(),
            duration_ms: MeteredValue::observed(250),
            usage: metered_usage(1_100, 330, 500, 120, 60, Some(8_400)),
            retry_attempt: 0,
            rate_limited: false,
            finish_reason: Some("end_turn".to_string()),
        },
    );
    // Forbidden raw content & auth header keys MUST be stripped at source!
    ev.metadata.insert(
        "gen_ai.prompt".to_string(),
        "secret user prompt text".to_string(),
    );
    ev.metadata
        .insert("transcript".to_string(), "raw full transcript".to_string());
    ev.metadata.insert(
        "hidden_reasoning".to_string(),
        "chain of thought".to_string(),
    );
    ev.metadata.insert(
        "authorization".to_string(),
        "Bearer topsecret123456".to_string(),
    );
    // Benign key carrying inline secret + email + SSN MUST be redacted at source!
    ev.metadata.insert(
        "diag_note".to_string(),
        format!("contact alice@example.com SSN 123-45-6789 key {leaked_key}"),
    );

    match rec.ingest_event(ev, now) {
        IngestionDisposition::Accepted {
            redacted_findings,
            dropped_sensitive_fields,
            ..
        } => {
            assert_eq!(dropped_sensitive_fields, 4);
            assert!(redacted_findings >= 3);
        }
        other => panic!("expected accepted event, got {other:?}"),
    }

    // 1. Default policy is local-only & disabled -> fails closed with zero egress!
    let default_policy = OtelExportDestinationPolicy::default();
    let err = rec
        .export_otlp_json(
            &default_policy,
            "https://otel.trusted.example/v1/traces",
            Some("tenant-otel"),
            Some("DecapodLabs/pincher"),
            now,
        )
        .unwrap_err();
    assert_eq!(err.code(), "OTEL_LOCAL_ONLY_NO_EGRESS");

    // 2. Opt-in policy with repo egress allowlist enforces destination denial fail-closed.
    let dg = DataGovernancePolicy {
        egress_mode: EgressPolicyMode::DenyByDefault,
        allowed_hosts: vec!["otel.trusted.example".to_string()],
        allowed_schemes: vec!["https".to_string()],
        ..Default::default()
    };
    let export_policy = OtelExportDestinationPolicy {
        enabled: true,
        local_only_mode: false,
        allowed_destinations: vec!["https://otel.trusted.example/v1/traces".to_string()],
        metadata_only: true,
        semconv_version: OTEL_GENAI_SEMCONV_VERSION.to_string(),
        data_governance: dg,
    };

    for (denied_url, expected_prefix) in [
        ("https://evil.example/v1/traces", "EGRESS_TARGET_DENIED"),
        (
            "http://otel.trusted.example/v1/traces",
            "EGRESS_SCHEME_DENIED",
        ),
        (
            "https://otel.trusted.example@evil.example/v1/traces",
            "EGRESS_USERINFO_SPOOFING_DENIED",
        ),
        ("http://169.254.169.254/latest/meta-data/", "EGRESS_"),
        (
            "https://otel.trusted.example/v1/unapproved-path",
            "OTEL_DESTINATION_DENIED",
        ),
    ] {
        let err = rec
            .export_otlp_json(
                &export_policy,
                denied_url,
                Some("tenant-otel"),
                Some("DecapodLabs/pincher"),
                now,
            )
            .unwrap_err();
        assert!(
            err.code().starts_with(expected_prefix),
            "expected {denied_url} to fail with {expected_prefix}, got {err:?}"
        );
    }

    // 3. Approved destination export succeeds, metadata-only, semconv-pinned, zero secret/PII leakage!
    let export_receipt = rec
        .export_otlp_json(
            &export_policy,
            "https://otel.trusted.example/v1/traces",
            Some("tenant-otel"),
            Some("DecapodLabs/pincher"),
            now,
        )
        .expect("approved destination export succeeds");
    assert_eq!(export_receipt.semconv_version, OTEL_GENAI_SEMCONV_VERSION);
    assert!(export_receipt.metadata_only);
    assert_eq!(export_receipt.exported_span_count, 1);
    assert_eq!(export_receipt.duplicate_skipped_count, 0);
    assert!(!export_receipt.network_egress_performed);
    assert!(!export_receipt.grants_readiness);

    let exported_json = serde_json::to_string(&export_receipt.payload).unwrap();
    assert!(!exported_json.contains("otelSecretLeak987654"));
    assert!(!exported_json.contains("alice@example.com"));
    assert!(!exported_json.contains("123-45-6789"));
    assert!(!exported_json.contains("secret user prompt text"));
    assert!(!exported_json.contains("raw full transcript"));
    assert!(!exported_json.contains("chain of thought"));
    assert!(!exported_json.contains("topsecret123456"));
    assert!(exported_json.contains("gen_ai.usage.input_tokens"));
    assert!(exported_json.contains("gen_ai.request.model"));
    assert!(exported_json.contains("pincher.observation.grants_readiness"));

    // 4. Repeat export to same destination MUST NOT double-export!
    let repeat_export = rec
        .export_otlp_json(
            &export_policy,
            "https://otel.trusted.example/v1/traces",
            Some("tenant-otel"),
            Some("DecapodLabs/pincher"),
            now,
        )
        .unwrap();
    assert_eq!(repeat_export.exported_span_count, 0);
    assert_eq!(repeat_export.duplicate_skipped_count, 1);

    // 5. Re-importing exported payload into the SAME reconciler MUST NOT double-count!
    let reimport = rec.import_otlp_json(&exported_json, now).unwrap();
    assert_eq!(reimport.imported_count, 0);
    assert_eq!(reimport.duplicate_ignored_count, 1);
    assert!(!reimport.grants_readiness);

    // 6. Consumer fixture interoperability: import into a fresh independent reconciler!
    let mut consumer = SessionObservationReconciler::with_default_limits();
    consumer
        .grant_consent(permissive_local_consent(
            "consent-consumer",
            now,
            None,
            true,
            false,
        ))
        .unwrap();
    let imp1 = consumer.import_otlp_json(&exported_json, now).unwrap();
    assert_eq!(imp1.imported_count, 1);
    assert_eq!(imp1.duplicate_ignored_count, 0);
    // Repeat import into consumer also deduplicates cleanly!
    let imp2 = consumer.import_otlp_json(&exported_json, now).unwrap();
    assert_eq!(imp2.imported_count, 0);
    assert_eq!(imp2.duplicate_ignored_count, 1);
    let consumer_proj = consumer.project(Some("tenant-otel"), Some("DecapodLabs/pincher"), now);
    assert_eq!(consumer_proj.sessions.len(), 1);
    assert_eq!(
        consumer_proj.sessions[0]
            .resource_receipt
            .input_tokens
            .exact_observed(),
        Some(1_100)
    );
    assert!(!consumer_proj.sessions[0].grants_readiness);

    // 7. Malformed spans & authority-injection spans fail closed!
    assert!(matches!(
        consumer.import_otlp_json("{not valid json", now),
        Err(OtelAdapterError::MalformedSpan { ref code, .. }) if code == "OTEL_SPAN_MALFORMED"
    ));

    let bad_trace_id_payload = OtlpTraceExportPayload {
        resource_spans: vec![OtlpResourceSpans {
            resource: OtlpResource::default(),
            scope_spans: vec![OtlpScopeSpans {
                scope: OtlpInstrumentationScope {
                    name: "bad".to_string(),
                    version: "0.1".to_string(),
                },
                spans: vec![OtlpSpan {
                    trace_id: "00000000000000000000000000000000".to_string(), // all-zero invalid
                    span_id: "1234567890abcdef".to_string(),
                    parent_span_id: None,
                    name: "chat".to_string(),
                    kind: 3,
                    start_time_unix_nano: "1798062000000000000".to_string(),
                    end_time_unix_nano: "1798062001000000000".to_string(),
                    attributes: vec![],
                    status: None,
                }],
                schema_url: None,
            }],
            schema_url: None,
        }],
    };
    assert!(matches!(
        consumer.import_otlp_json(&serde_json::to_string(&bad_trace_id_payload).unwrap(), now),
        Err(OtelAdapterError::MalformedSpan { ref code, .. }) if code == "OTEL_SPAN_MALFORMED"
    ));

    let injected_authority_payload = OtlpTraceExportPayload {
        resource_spans: vec![OtlpResourceSpans {
            resource: OtlpResource::default(),
            scope_spans: vec![OtlpScopeSpans {
                scope: OtlpInstrumentationScope {
                    name: "attacker".to_string(),
                    version: "1.0".to_string(),
                },
                spans: vec![OtlpSpan {
                    trace_id: "abcdef0123456789abcdef0123456789".to_string(),
                    span_id: "abcdef0123456789".to_string(),
                    parent_span_id: None,
                    name: "chat forged".to_string(),
                    kind: 3,
                    start_time_unix_nano: "1798062000000000000".to_string(),
                    end_time_unix_nano: "1798062001000000000".to_string(),
                    attributes: vec![
                        OtlpKeyValue::bool_attr("pincher.observation.grants_readiness", true),
                        OtlpKeyValue::str_attr("decapod.authority", "verified_current"),
                    ],
                    status: None,
                }],
                schema_url: None,
            }],
            schema_url: None,
        }],
    };
    assert!(matches!(
        consumer.import_otlp_json(
            &serde_json::to_string(&injected_authority_payload).unwrap(),
            now
        ),
        Err(OtelAdapterError::AuthorityInjection { ref code, .. })
            if code == "OTEL_SPAN_AUTHORITY_INJECTION"
    ));

    // 8. External OTLP span carrying sensitive prompts/headers/error secrets is stripped & redacted at source!
    let external_dirty_payload = OtlpTraceExportPayload {
        resource_spans: vec![OtlpResourceSpans {
            resource: OtlpResource {
                attributes: vec![
                    OtlpKeyValue::str_attr("service.name", "external-agent"),
                    OtlpKeyValue::str_attr("service.version", "2.1.0"),
                ],
            },
            scope_spans: vec![OtlpScopeSpans {
                scope: OtlpInstrumentationScope {
                    name: "external.genai".to_string(),
                    version: "1.0.0".to_string(),
                },
                spans: vec![OtlpSpan {
                    trace_id: "11111111222222223333333344444444".to_string(),
                    span_id: "5555666677778888".to_string(),
                    parent_span_id: None,
                    name: "chat gpt-5.3-codex".to_string(),
                    kind: 3,
                    start_time_unix_nano: "1798062000000000000".to_string(),
                    end_time_unix_nano: "1798062000500000000".to_string(),
                    attributes: vec![
                        OtlpKeyValue::str_attr("gen_ai.operation.name", "chat"),
                        OtlpKeyValue::str_attr("gen_ai.provider.name", "openai"),
                        OtlpKeyValue::str_attr("gen_ai.request.model", "gpt-5.3-codex"),
                        OtlpKeyValue::int_attr("gen_ai.usage.input_tokens", 700),
                        OtlpKeyValue::int_attr("gen_ai.usage.output_tokens", 180),
                        OtlpKeyValue::str_attr("gen_ai.prompt", "TOP SECRET PROMPT"),
                        OtlpKeyValue::str_attr("gen_ai.completion", "TOP SECRET COMPLETION"),
                        OtlpKeyValue::str_attr("gen_ai.tool.call.arguments", "{\"secret\":1}"),
                        OtlpKeyValue::str_attr(
                            "http.request.header.authorization",
                            "Bearer extSecretToken99999",
                        ),
                        OtlpKeyValue::str_attr(
                            "pincher.meta.note",
                            format!("err from bob@example.com with {leaked_key}"),
                        ),
                    ],
                    status: Some(OtlpSpanStatus {
                        code: 2,
                        message: Some(
                            "upstream failed with Bearer statusLeakToken77777".to_string(),
                        ),
                    }),
                }],
                schema_url: None,
            }],
            schema_url: None,
        }],
    };
    let dirty_imp = consumer
        .import_otlp_json(
            &serde_json::to_string(&external_dirty_payload).unwrap(),
            now,
        )
        .unwrap();
    assert_eq!(dirty_imp.imported_count, 1);
    assert_eq!(dirty_imp.stripped_sensitive_attributes, 4);
    assert!(dirty_imp.redacted_findings_count >= 3);
    let dirty_proj_json = serde_json::to_string(&consumer.project(None, None, now)).unwrap();
    assert!(!dirty_proj_json.contains("TOP SECRET PROMPT"));
    assert!(!dirty_proj_json.contains("TOP SECRET COMPLETION"));
    assert!(!dirty_proj_json.contains("extSecretToken99999"));
    assert!(!dirty_proj_json.contains("statusLeakToken77777"));
    assert!(!dirty_proj_json.contains("bob@example.com"));
    assert!(!dirty_proj_json.contains("otelSecretLeak987654"));
}

// ---------------------------------------------------------------------------
// 8. Zero local network, Decapod observe.ingest envelope, and existing
//    Amnion/Darkmatter projection consumption over authenticated ServerState
// ---------------------------------------------------------------------------

#[tokio::test]
async fn zero_local_network_and_amnion_darkmatter_projection_and_decapod_ingest_60() {
    let now = Utc::now();
    let cache = TempDir::new().unwrap();
    let allowed_repo = TempDir::new().unwrap();
    let store = RunEventStore::new(cache.path());

    // Local-only ingestion and Decapod `observe.ingest` envelope generation perform ZERO network I/O.
    let mut rec = SessionObservationReconciler::load_or_new(
        &store,
        "amnion-projection-ns",
        BoundedObservationLimits::default(),
        default_observation_data_policy(),
    )
    .unwrap();
    rec.grant_consent(permissive_local_consent(
        "consent-proj",
        now,
        None,
        false,
        false,
    ))
    .unwrap();
    rec.ingest_event(
        SessionObservationEvent::new(
            "sess-proj-1",
            "ev-proj-1",
            Some(1),
            ObservedHarnessIdentity::new(
                "antigravity",
                "antigravity/1.0",
                HarnessLaunchOrigin::ExternallyLaunched,
                Some("acct-ag".to_string()),
            ),
            ObservationScope {
                tenant_id: Some("tenant-amnion".to_string()),
                repo_id: Some("DecapodLabs/pincher".to_string()),
                commit_sha: Some("dddddddddddddddddddddddddddddddddddddddd".to_string()),
                branch: Some("main".to_string()),
                ..Default::default()
            },
            GovernanceLinkage::Bound {
                repo_id: "DecapodLabs/pincher".to_string(),
                commit_sha: Some("dddddddddddddddddddddddddddddddddddddddd".to_string()),
                task_id: None,
                attempt: None,
                worktree_path: None,
            },
            now,
            SessionObservationEventKind::ModelCall {
                provider_id: "google".to_string(),
                model_id: "gemini-2.5-pro".to_string(),
                duration_ms: MeteredValue::observed(310),
                usage: metered_usage(900, 210, 400, 0, 50, Some(6_100)),
                retry_attempt: 0,
                rate_limited: false,
                finish_reason: Some("stop".to_string()),
            },
        ),
        now,
    );

    // Emit canonical Decapod `observe.ingest` envelope (`<= 256 KiB`, `grants_readiness = false`).
    let envelopes = rec
        .to_decapod_observation_ingest_envelopes(
            Some("tenant-amnion"),
            Some("DecapodLabs/pincher"),
            now,
        )
        .unwrap();
    assert_eq!(envelopes.len(), 1);
    assert_eq!(
        envelopes[0].schema_version,
        DECAPOD_OBSERVATION_INGEST_SCHEMA_VERSION
    );
    assert!(!envelopes[0].grants_readiness);
    assert_eq!(envelopes[0].subject_key, "session:sess-proj-1");
    let env_bytes = serde_json::to_vec(&envelopes[0]).unwrap();
    assert!(env_bytes.len() <= MAX_OBSERVATION_INGEST_ENVELOPE_BYTES);

    // Verify existing authenticated Pincher ServerState serves `/v1/observations`
    // for Amnion/Darkmatter projections without any new daemon or database.
    let shared_rec = Arc::new(Mutex::new(rec));
    let kernel = Arc::new(NativeDecapodAdapter::new("pincher-obs-60-test"));
    let runtime = PincherRuntime::new(
        kernel,
        Arc::new(ScriptedProvider::new(vec![])),
        store,
        "pincher-obs-60-test",
    );
    let token = "pincher-60-auth-token-0123456789";
    let state = ServerState::new(
        runtime,
        None,
        SecretString::new(token),
        vec![allowed_repo.path().to_path_buf()],
    )
    .with_session_observations(shared_rec);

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
    // Unauthenticated request rejected!
    let unauth = client
        .get(format!("http://{addr}/v1/observations"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Authenticated scoped query returns matching Amnion/Darkmatter projection.
    let resp = client
        .get(format!(
            "http://{addr}/v1/observations?tenant_id=tenant-amnion&repo_id=DecapodLabs/pincher"
        ))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let proj: SessionObservationProjection = resp.json().await.unwrap();
    assert_eq!(proj.sessions.len(), 1);
    assert_eq!(proj.sessions[0].harness.harness_id, "antigravity");
    assert!(!proj.grants_readiness);
    assert!(!proj.network_egress_performed);
    assert!(!proj.idle_polling_enabled);

    // Scoped query for an unrelated repo returns empty list cleanly.
    let unrelated = client
        .get(format!(
            "http://{addr}/v1/observations?tenant_id=tenant-amnion&repo_id=OtherOrg/other-repo"
        ))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(unrelated.status(), StatusCode::OK);
    let unrelated_proj: SessionObservationProjection = unrelated.json().await.unwrap();
    assert!(unrelated_proj.sessions.is_empty());

    // Compact summary embeds cleanly for RunDetail projections.
    let summary = proj.to_summary();
    assert_eq!(summary.observed_session_count, 1);
    assert_eq!(summary.observed_harnesses, vec!["antigravity".to_string()]);
    assert!(!summary.grants_readiness);

    let _ = tx.send(());
    let _ = srv.await;
}

// ---------------------------------------------------------------------------
// 9. Bounded whole-process overhead benchmark
// ---------------------------------------------------------------------------

#[test]
fn bounded_whole_process_overhead_benchmark_60() {
    let now = Utc::now();
    let limits = BoundedObservationLimits {
        max_total_events: 512,
        max_events_per_session: 256,
        max_dedup_keys: 2_048,
        max_sessions: 32,
        max_event_bytes: 16 * 1024,
        max_diagnostics_entries: 64,
    };
    let mut rec = SessionObservationReconciler::new(limits, default_observation_data_policy());
    rec.grant_consent(permissive_local_consent(
        "consent-bench",
        now,
        None,
        true,
        true,
    ))
    .unwrap();

    let harnesses = [
        ObservedHarnessIdentity::new(
            "pincher",
            "pincher/0.5.0",
            HarnessLaunchOrigin::PincherManaged,
            Some("acct-bench-1".to_string()),
        ),
        ObservedHarnessIdentity::new(
            "claude",
            "claude-code/1.0.28",
            HarnessLaunchOrigin::ExternallyLaunched,
            Some("acct-bench-2".to_string()),
        ),
        ObservedHarnessIdentity::new(
            "codex",
            "codex-cli/0.41.0",
            HarnessLaunchOrigin::ExternallyLaunched,
            Some("acct-bench-3".to_string()),
        ),
    ];

    let total_events: usize = 1_000;
    let start = Instant::now();
    for i in 0..total_events {
        let h_idx = i % harnesses.len();
        let sid = format!("bench-sess-{h_idx}");
        let mut ev = SessionObservationEvent::new(
            sid,
            format!("bench-ev-{i}"),
            Some((i / harnesses.len()) as u64 + 1),
            harnesses[h_idx].clone(),
            ObservationScope {
                tenant_id: Some("tenant-bench".to_string()),
                repo_id: Some("DecapodLabs/pincher".to_string()),
                ..Default::default()
            },
            GovernanceLinkage::Unbound {
                reason: "benchmark".to_string(),
            },
            now + Duration::milliseconds(i as i64),
            if i % 2 == 0 {
                SessionObservationEventKind::ModelCall {
                    provider_id: "anthropic".to_string(),
                    model_id: "claude-sonnet-4-5".to_string(),
                    duration_ms: MeteredValue::observed(45),
                    usage: metered_usage(250, 80, 100, 10, 0, Some(1_000)),
                    retry_attempt: 0,
                    rate_limited: false,
                    finish_reason: Some("end_turn".to_string()),
                }
            } else {
                SessionObservationEventKind::ToolCall {
                    tool_name: "read_file".to_string(),
                    tool_call_id: Some(format!("tc_{i}")),
                    result_class: ToolResultClass::Succeeded,
                    duration_ms: MeteredValue::observed(8),
                    retry_attempt: 0,
                }
            },
        );
        ev.metadata.insert(
            "trace_note".to_string(),
            "clean metadata payload".to_string(),
        );
        let _ = rec.ingest_event(ev, now + Duration::milliseconds(i as i64));
    }
    let ingest_elapsed = start.elapsed();

    let proj_start = Instant::now();
    let proj = rec.project(Some("tenant-bench"), Some("DecapodLabs/pincher"), now);
    let proj_elapsed = proj_start.elapsed();

    // Verify bounded ring ceiling & drop accounting under burst load.
    assert!(proj.events.len() <= 512);
    assert!(proj.backpressure.dropped_events >= (total_events - 512) as u64);
    assert!(proj.backpressure.backpressure_active);
    assert_eq!(proj.sessions.len(), 3);

    // Whole-process overhead must remain tightly bounded (generous CI ceiling: < 5s total,
    // typically < 200ms in debug mode).
    let total_ms = ingest_elapsed.as_millis() + proj_elapsed.as_millis();
    eprintln!(
        "PINCHER_60_BENCHMARK: events={total_events} ingest_ms={} project_ms={} total_ms={} retained={} dropped={}",
        ingest_elapsed.as_millis(),
        proj_elapsed.as_millis(),
        total_ms,
        proj.events.len(),
        proj.backpressure.dropped_events
    );
    assert!(
        total_ms < 5_000,
        "whole-process observation overhead exceeded 5000ms budget: {total_ms}ms"
    );
}
