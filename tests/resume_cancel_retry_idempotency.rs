use pincher::governed_run::*;
use pincher::host_contract::{
    EgressScope, HostRunState, ProviderErrorKind, RunEventStore, event_types,
};
use pincher::kernel_adapter::{GovernanceKernel, NativeDecapodAdapter};
use pincher::provider::{
    ChatMessage, DeltaCallback, ModelCompletion, ModelProvider, ModelToolCall, ProviderCallError,
    ProviderFuture, ProviderStatus, ScriptedProvider, ScriptedTurn, ToolDefinition,
};
use pincher::runtime::{
    PincherRuntime, RuntimeActionError, RuntimeActionErrorKind, StartIntentOptions,
};
use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Deterministic governed_run fakes & helpers
// ---------------------------------------------------------------------------

fn id<T: Ref>(value: &str) -> T {
    T::make(value)
}

trait Ref: Sized {
    fn make(value: &str) -> Self;
}

macro_rules! refs {
    ($($ty:ty),+ $(,)?) => {
        $(impl Ref for $ty {
            fn make(value: &str) -> Self {
                <$ty>::new(value).expect("fixture reference")
            }
        })+
    };
}

refs!(
    RunId,
    IntentId,
    SessionRef,
    TaskRef,
    WorkUnitRef,
    RepositoryRef,
    WorkspaceRef,
    CustodyReceiptRef,
    ContextEvidenceRef,
    ApprovalInterlockRef,
    ApprovalEvidenceRef,
    ValidationEvidenceRef,
    ProofEvidenceRef,
    ProviderProposalRef,
    CorrelationId,
    IdempotencyKey,
);

fn complete_custody() -> CustodyBinding {
    CustodyBinding::complete(
        id("session-1"),
        id("task-1"),
        id("work-unit-1"),
        id("repo-1"),
        id("workspace-1"),
    )
}

fn make_request(
    run: &str,
    intent: &str,
    corr: &str,
    idem: &str,
    custody: CustodyBinding,
) -> RunRequest {
    RunRequest::v1(id(run), id(intent), id(corr), id(idem), custody)
}

#[derive(Clone, Default)]
struct RecordingSink {
    events: Arc<Mutex<Vec<RunEvent>>>,
}

impl RecordingSink {
    fn snapshot(&self) -> Vec<RunEvent> {
        self.events.lock().unwrap().clone()
    }
}

impl EventSink for RecordingSink {
    fn publish(&mut self, event: RunEvent) -> Result<(), EventSinkError> {
        self.events.lock().unwrap().push(event);
        Ok(())
    }
}

#[derive(Clone)]
struct ScriptedControlPlane {
    calls: Arc<Mutex<Vec<&'static str>>>,
    custody_results: Arc<Mutex<VecDeque<Result<CustodyEvidence, DecapodPortError>>>>,
    context_results: Arc<Mutex<VecDeque<Result<ContextEvidence, DecapodPortError>>>>,
    interlock_results: Arc<Mutex<VecDeque<Result<InterlockDecision, DecapodPortError>>>>,
    approval_results: Arc<Mutex<VecDeque<Result<ApprovalStatus, DecapodPortError>>>>,
    validation_results: Arc<Mutex<VecDeque<Result<ValidationEvidence, DecapodPortError>>>>,
    proof_results: Arc<Mutex<VecDeque<Result<ProofEvidence, DecapodPortError>>>>,
    default_approval: Arc<Mutex<ApprovalStatus>>,
    default_interlock: Arc<Mutex<InterlockDecision>>,
    cancel_on_stage: Option<(&'static str, CancellationToken, &'static str)>,
}

impl ScriptedControlPlane {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            custody_results: Arc::new(Mutex::new(VecDeque::new())),
            context_results: Arc::new(Mutex::new(VecDeque::new())),
            interlock_results: Arc::new(Mutex::new(VecDeque::new())),
            approval_results: Arc::new(Mutex::new(VecDeque::new())),
            validation_results: Arc::new(Mutex::new(VecDeque::new())),
            proof_results: Arc::new(Mutex::new(VecDeque::new())),
            default_approval: Arc::new(Mutex::new(ApprovalStatus::NotRequired)),
            default_interlock: Arc::new(Mutex::new(InterlockDecision::Allow { advisory: None })),
            cancel_on_stage: None,
        }
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, stage: &'static str) {
        self.calls.lock().unwrap().push(stage);
        if let Some((target, token, reason)) = &self.cancel_on_stage
            && *target == stage
        {
            token.cancel(*reason);
        }
    }
}

impl DecapodControlPlane for ScriptedControlPlane {
    fn validate_custody(
        &self,
        binding: &CustodyBinding,
    ) -> Result<CustodyEvidence, DecapodPortError> {
        self.record("custody");
        if let Some(res) = self.custody_results.lock().unwrap().pop_front() {
            return res;
        }
        Ok(CustodyEvidence {
            session: binding.session.clone().unwrap(),
            task: binding.task.clone().unwrap(),
            work_unit: binding.work_unit.clone().unwrap(),
            repository: binding.repository.clone().unwrap(),
            workspace: binding.workspace.clone().unwrap(),
            receipt: id("custody-1"),
            workspace_allowed: true,
        })
    }

    fn resolve_context(
        &self,
        _custody: &CustodyEvidence,
        _intent: &IntentId,
    ) -> Result<ContextEvidence, DecapodPortError> {
        self.record("context");
        if let Some(res) = self.context_results.lock().unwrap().pop_front() {
            return res;
        }
        Ok(ContextEvidence {
            reference: id("context-1"),
            resolved: true,
        })
    }

    fn evaluate_interlocks(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<InterlockDecision, DecapodPortError> {
        self.record("interlocks");
        if let Some(res) = self.interlock_results.lock().unwrap().pop_front() {
            return res;
        }
        Ok(self.default_interlock.lock().unwrap().clone())
    }

    fn approval_status(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
    ) -> Result<ApprovalStatus, DecapodPortError> {
        self.record("approval");
        if let Some(res) = self.approval_results.lock().unwrap().pop_front() {
            return res;
        }
        Ok(self.default_approval.lock().unwrap().clone())
    }

    fn validate(
        &self,
        _custody: &CustodyEvidence,
        _context: &ContextEvidence,
        _proposal: &ProviderProposal,
    ) -> Result<ValidationEvidence, DecapodPortError> {
        self.record("validation");
        if let Some(res) = self.validation_results.lock().unwrap().pop_front() {
            return res;
        }
        Ok(ValidationEvidence {
            reference: id("validation-1"),
            passed: true,
        })
    }

    fn obtain_proof(
        &self,
        _custody: &CustodyEvidence,
        _validation: &ValidationEvidence,
    ) -> Result<ProofEvidence, DecapodPortError> {
        self.record("proof");
        if let Some(res) = self.proof_results.lock().unwrap().pop_front() {
            return res;
        }
        Ok(ProofEvidence {
            reference: id("proof-1"),
            backed: true,
        })
    }
}

#[derive(Clone)]
struct ScriptedProviderTurn {
    calls: Arc<Mutex<Vec<GovernedInferenceRequest>>>,
    results: Arc<Mutex<VecDeque<Result<ProviderProposal, ProviderError>>>>,
    cancel_after_infer: Option<(CancellationToken, &'static str)>,
}

impl ScriptedProviderTurn {
    fn new(results: Vec<Result<ProviderProposal, ProviderError>>) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            results: Arc::new(Mutex::new(results.into())),
            cancel_after_infer: None,
        }
    }

    fn ok_default() -> Self {
        Self::new(Vec::new())
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl ProviderTurn for ScriptedProviderTurn {
    fn infer(&self, request: GovernedInferenceRequest) -> Result<ProviderProposal, ProviderError> {
        self.calls.lock().unwrap().push(request);
        let result = self.results.lock().unwrap().pop_front().unwrap_or_else(|| {
            Ok(ProviderProposal {
                reference: id("proposal-1"),
                output_digest: "sha256:proposal-1".to_string(),
            })
        });
        if let Some((token, reason)) = &self.cancel_after_infer {
            token.cancel(*reason);
        }
        result
    }
}

struct StubReconciler {
    status: ReconciliationStatus,
}

impl EffectReconciler for StubReconciler {
    fn reconcile_uncertain_effect(
        &self,
        _custody: &CustodyEvidence,
        _key: &IdempotencyKey,
        _work_class: WorkClass,
    ) -> Result<ReconciliationStatus, DecapodPortError> {
        Ok(self.status.clone())
    }
}

// ---------------------------------------------------------------------------
// 1. Approval Resume & Authoritative Readback Tests
// ---------------------------------------------------------------------------

#[test]
fn blocked_approval_resumes_only_after_fresh_decapod_approval_granted() {
    let control = ScriptedControlPlane::new();
    *control.default_approval.lock().unwrap() = ApprovalStatus::Pending {
        reference: id("interlock-approval-1"),
        remediation: Remediation::new("approve via Decapod policy gate"),
    };
    let provider = ScriptedProviderTurn::ok_default();
    let sink = RecordingSink::default();

    let mut engine = GovernedRunEngine::new(control.clone(), provider.clone(), sink.clone());
    let req = make_request(
        "run-ap-1",
        "intent-ap-1",
        "corr-ap-1",
        "idem-ap-1",
        complete_custody(),
    );

    // Initial run blocks cleanly without calling provider.
    let blocked = engine.run(req).unwrap();
    assert!(matches!(blocked, RunOutcome::Blocked(_)));
    assert_eq!(provider.call_count(), 0);

    // Escalation outcome distinguishes actionable missing authority from terminal blocker (#2271).
    let esc = blocked.escalation_outcome();
    assert_eq!(esc.disposition, EscalationDisposition::HumanDecision);
    assert!(esc.actionable_missing_authority);
    assert!(!esc.terminal_blocker);
    assert!(esc.can_resume_independently);
    assert_eq!(
        esc.unresolved_decision_ref
            .as_ref()
            .map(ApprovalInterlockRef::as_str),
        Some("interlock-approval-1")
    );

    // Resume while Decapod STILL reports Pending -> stays Blocked, zero provider calls.
    let resume_req = ResumeRequest::from_snapshot(blocked.snapshot());
    let still_blocked = engine.resume(blocked, resume_req).unwrap();
    assert!(matches!(still_blocked, RunOutcome::Blocked(_)));
    assert_eq!(provider.call_count(), 0);

    // Now Decapod authoritatively grants approval; resume from a BRAND-NEW engine instance
    // simulating an independent later process invocation with zero resident daemon!
    *control.default_approval.lock().unwrap() = ApprovalStatus::Granted {
        evidence: ApprovalEvidence {
            reference: id("approval-evidence-1"),
        },
    };
    let sink2 = RecordingSink::default();
    let mut independent_engine =
        GovernedRunEngine::new(control.clone(), provider.clone(), sink2.clone());
    let mut resume_req2 = ResumeRequest::from_snapshot(still_blocked.snapshot());
    resume_req2.expected_approval_ref = Some(id("approval-evidence-1"));

    let ready = independent_engine
        .resume(still_blocked, resume_req2)
        .unwrap();
    assert!(matches!(ready, RunOutcome::Ready(_)));
    assert_eq!(provider.call_count(), 1);
    assert_eq!(
        ready
            .snapshot()
            .approval
            .as_ref()
            .map(|a| a.reference.as_str()),
        Some("approval-evidence-1")
    );
    assert!(ready.snapshot().blocked.is_none());
    assert_eq!(
        ready.snapshot().request.correlation_id.as_str(),
        "corr-ap-1"
    );
    assert_eq!(
        ready.snapshot().request.idempotency_key.as_str(),
        "idem-ap-1"
    );
    assert!(
        sink2
            .snapshot()
            .iter()
            .any(|e| e.kind.as_str() == "run.activity.approval_resumed")
    );
    let ready_esc = ready.escalation_outcome();
    assert_eq!(ready_esc.disposition, EscalationDisposition::Proceed);
    assert!(!ready_esc.actionable_missing_authority);
    assert!(!ready_esc.terminal_blocker);
}

#[test]
fn resume_rejects_stale_foreign_duplicate_and_denied_approvals() {
    let control = ScriptedControlPlane::new();
    *control.default_approval.lock().unwrap() = ApprovalStatus::Pending {
        reference: id("interlock-9"),
        remediation: Remediation::new("approve interlock-9"),
    };
    let provider = ScriptedProviderTurn::ok_default();
    let mut engine =
        GovernedRunEngine::new(control.clone(), provider.clone(), RecordingSink::default());
    let blocked = engine
        .run(make_request(
            "run-ap-2",
            "intent-ap-2",
            "corr-ap-2",
            "idem-ap-2",
            complete_custody(),
        ))
        .unwrap();

    // 1. Foreign / stale approval ref mismatch rejected fail-closed.
    *control.default_approval.lock().unwrap() = ApprovalStatus::Granted {
        evidence: ApprovalEvidence {
            reference: id("approval-foreign-999"),
        },
    };
    let mut foreign_req = ResumeRequest::from_snapshot(blocked.snapshot());
    foreign_req.expected_approval_ref = Some(id("approval-expected-1"));
    let foreign_out = engine.resume(blocked.clone(), foreign_req).unwrap();
    assert!(matches!(
        foreign_out.snapshot().failure,
        Some(RunFailure::InvalidRequest {
            reason: InvalidRequestReason::ApprovalMismatch { .. },
            ..
        })
    ));
    assert_eq!(provider.call_count(), 0);

    // 2. Duplicate / already-consumed approval ref rejected fail-closed.
    let mut dup_req = ResumeRequest::from_snapshot(blocked.snapshot());
    dup_req
        .consumed_approval_refs
        .push(id("approval-foreign-999"));
    let dup_out = engine.resume(blocked.clone(), dup_req).unwrap();
    assert!(matches!(
        dup_out.snapshot().failure,
        Some(RunFailure::InvalidRequest {
            reason: InvalidRequestReason::ApprovalMismatch { .. },
            ..
        })
    ));
    assert_eq!(provider.call_count(), 0);

    // 3. Denied approval maps to terminal blocker and refuses subsequent resume.
    *control.default_approval.lock().unwrap() = ApprovalStatus::Denied {
        reference: id("interlock-9"),
        remediation: Remediation::new("approval denied by operator"),
    };
    let denied_out = engine
        .resume(
            blocked.clone(),
            ResumeRequest::from_snapshot(blocked.snapshot()),
        )
        .unwrap();
    assert!(matches!(denied_out, RunOutcome::Blocked(_)));
    let denied_esc = denied_out.escalation_outcome();
    assert_eq!(denied_esc.disposition, EscalationDisposition::Blocked);
    assert!(!denied_esc.actionable_missing_authority);
    assert!(denied_esc.terminal_blocker);
    assert!(!denied_esc.can_resume_independently);

    let after_denied = engine
        .resume(
            denied_out.clone(),
            ResumeRequest::from_snapshot(denied_out.snapshot()),
        )
        .unwrap();
    assert!(matches!(
        after_denied.snapshot().failure,
        Some(RunFailure::InvalidRequest {
            reason: InvalidRequestReason::InvalidResume { .. },
            ..
        })
    ));
    assert_eq!(provider.call_count(), 0);
}

#[test]
fn resume_cannot_change_custody_or_scope_silently() {
    let control = ScriptedControlPlane::new();
    *control.default_approval.lock().unwrap() = ApprovalStatus::Pending {
        reference: id("interlock-scope"),
        remediation: Remediation::new("await approval"),
    };
    let provider = ScriptedProviderTurn::ok_default();
    let mut engine =
        GovernedRunEngine::new(control.clone(), provider.clone(), RecordingSink::default());
    let blocked = engine
        .run(make_request(
            "run-scope",
            "intent-scope",
            "corr-scope",
            "idem-scope",
            complete_custody(),
        ))
        .unwrap();

    // Table-driven check across every custody field + intent/correlation/idempotency drift.
    for field in [
        CustodyField::Session,
        CustodyField::Task,
        CustodyField::WorkUnit,
        CustodyField::Repository,
        CustodyField::Workspace,
    ] {
        let mut req = ResumeRequest::from_snapshot(blocked.snapshot());
        match field {
            CustodyField::Session => req.expected_custody.session = Some(id("session-other")),
            CustodyField::Task => req.expected_custody.task = Some(id("task-other")),
            CustodyField::WorkUnit => req.expected_custody.work_unit = Some(id("wu-other")),
            CustodyField::Repository => req.expected_custody.repository = Some(id("repo-other")),
            CustodyField::Workspace => req.expected_custody.workspace = Some(id("ws-other")),
        }
        let out = engine.resume(blocked.clone(), req).unwrap();
        assert!(
            matches!(
                out.snapshot().failure,
                Some(RunFailure::Custody {
                    reason: CustodyFailure::ScopeDrift { field: f, .. },
                    ..
                }) if f == field
            ),
            "expected ScopeDrift for {field:?}, got {:?}",
            out.snapshot().failure
        );
        assert_eq!(provider.call_count(), 0);
    }

    // Intent / correlation / idempotency drift also fail closed.
    let mut bad_intent = ResumeRequest::from_snapshot(blocked.snapshot());
    bad_intent.expected_intent_id = id("intent-hijacked");
    assert!(matches!(
        engine
            .resume(blocked.clone(), bad_intent)
            .unwrap()
            .snapshot()
            .failure,
        Some(RunFailure::InvalidRequest {
            reason: InvalidRequestReason::InvalidResume { .. },
            ..
        })
    ));

    let mut bad_corr = ResumeRequest::from_snapshot(blocked.snapshot());
    bad_corr.expected_correlation_id = id("corr-hijacked");
    assert!(matches!(
        engine
            .resume(blocked.clone(), bad_corr)
            .unwrap()
            .snapshot()
            .failure,
        Some(RunFailure::InvalidRequest {
            reason: InvalidRequestReason::InvalidResume { .. },
            ..
        })
    ));

    let mut bad_idem = ResumeRequest::from_snapshot(blocked.snapshot());
    bad_idem.expected_idempotency_key = id("idem-hijacked");
    assert!(matches!(
        engine
            .resume(blocked.clone(), bad_idem)
            .unwrap()
            .snapshot()
            .failure,
        Some(RunFailure::InvalidRequest {
            reason: InvalidRequestReason::InvalidResume { .. },
            ..
        })
    ));

    // Decapod returning drifted custody evidence on readback also fails closed!
    control
        .custody_results
        .lock()
        .unwrap()
        .push_back(Ok(CustodyEvidence {
            session: id("session-1"),
            task: id("task-1"),
            work_unit: id("work-unit-1"),
            repository: id("repo-1"),
            workspace: id("workspace-drifted-by-cp"),
            receipt: id("custody-drift"),
            workspace_allowed: true,
        }));
    let drift_out = engine
        .resume(
            blocked.clone(),
            ResumeRequest::from_snapshot(blocked.snapshot()),
        )
        .unwrap();
    assert!(matches!(
        drift_out.snapshot().failure,
        Some(RunFailure::Custody {
            reason: CustodyFailure::ScopeDrift {
                field: CustodyField::Workspace,
                ..
            },
            ..
        })
    ));
    assert_eq!(provider.call_count(), 0);
}

#[test]
fn resume_of_terminal_ready_or_handed_off_is_rejected() {
    let control = ScriptedControlPlane::new();
    let provider = ScriptedProviderTurn::ok_default();
    let mut engine = GovernedRunEngine::new(control, provider, RecordingSink::default());
    let ready = engine
        .run(make_request(
            "run-term",
            "intent-term",
            "corr-term",
            "idem-term",
            complete_custody(),
        ))
        .unwrap();
    let req = ResumeRequest::from_snapshot(ready.snapshot());
    assert!(matches!(
        engine.resume(ready.clone(), req.clone()),
        Err(RunError::IllegalTransition {
            from: RunState::Ready,
            to: RunState::Prepared
        })
    ));
    let handed_off = engine.handoff(ready).unwrap();
    assert!(matches!(
        engine.resume(handed_off, req),
        Err(RunError::IllegalTransition {
            from: RunState::HandedOff,
            to: RunState::Prepared
        })
    ));
}

// ---------------------------------------------------------------------------
// 2. Bounded Retry Policy by WorkClass & Permanent vs Transient Tests
// ---------------------------------------------------------------------------

#[test]
fn retry_policy_rejects_unbounded_or_unsafe_configurations() {
    let cases: Vec<(&str, RetryPolicy)> = vec![
        (
            "zero attempts",
            RetryPolicy {
                provider_inference: WorkClassRetryBudget {
                    max_attempts: 0,
                    initial_backoff_ms: 0,
                    max_backoff_ms: 0,
                    allow_uncertain_effect_retry: false,
                },
                ..RetryPolicy::bounded_default()
            },
        ),
        (
            "exceeds MAX_BOUNDED_RETRY_ATTEMPTS",
            RetryPolicy {
                control_plane_read: WorkClassRetryBudget {
                    max_attempts: MAX_BOUNDED_RETRY_ATTEMPTS + 1,
                    initial_backoff_ms: 10,
                    max_backoff_ms: 100,
                    allow_uncertain_effect_retry: false,
                },
                ..RetryPolicy::bounded_default()
            },
        ),
        (
            "initial backoff exceeds max backoff",
            RetryPolicy {
                validation: WorkClassRetryBudget {
                    max_attempts: 2,
                    initial_backoff_ms: 500,
                    max_backoff_ms: 100,
                    allow_uncertain_effect_retry: false,
                },
                ..RetryPolicy::bounded_default()
            },
        ),
        (
            "unsafe uncertain effect retry on side_effect_action",
            RetryPolicy {
                side_effect_action: WorkClassRetryBudget {
                    max_attempts: 1,
                    initial_backoff_ms: 0,
                    max_backoff_ms: 0,
                    allow_uncertain_effect_retry: true,
                },
                ..RetryPolicy::bounded_default()
            },
        ),
    ];

    for (label, policy) in cases {
        let control = ScriptedControlPlane::new();
        let provider = ScriptedProviderTurn::ok_default();
        let mut engine =
            GovernedRunEngine::new(control.clone(), provider.clone(), RecordingSink::default())
                .with_retry_policy(policy);
        let out = engine
            .run(make_request(
                "run-badpol",
                "intent-1",
                "corr-1",
                "idem-1",
                complete_custody(),
            ))
            .unwrap();
        assert!(
            matches!(
                out.snapshot().failure,
                Some(RunFailure::InvalidRequest {
                    reason: InvalidRequestReason::InvalidRetryPolicy { .. },
                    ..
                })
            ),
            "case `{label}` must fail closed with InvalidRetryPolicy"
        );
        assert!(control.calls().is_empty());
        assert_eq!(provider.call_count(), 0);
    }
}

#[test]
fn transient_failures_retry_boundedly_by_work_class_and_preserve_observability() {
    let control = ScriptedControlPlane::new();
    // ControlPlaneRead fails transiently once on custody, then succeeds.
    control
        .custody_results
        .lock()
        .unwrap()
        .push_back(Err(DecapodPortError::Transient {
            operation: "validate_custody".to_string(),
            reason: "sqlite busy".to_string(),
        }));
    // Validation fails transiently once, then succeeds.
    control
        .validation_results
        .lock()
        .unwrap()
        .push_back(Err(DecapodPortError::Transient {
            operation: "validate".to_string(),
            reason: "transient io".to_string(),
        }));
    // Provider fails transiently twice (RateLimited, Timeout), then succeeds on attempt 3.
    let provider = ScriptedProviderTurn::new(vec![
        Err(ProviderError::RateLimited {
            reason: "429 too many requests".to_string(),
        }),
        Err(ProviderError::Timeout {
            reason: "upstream timeout".to_string(),
        }),
        Ok(ProviderProposal {
            reference: id("proposal-after-retry"),
            output_digest: "sha256:ok".to_string(),
        }),
    ]);

    let sink = RecordingSink::default();
    let mut engine = GovernedRunEngine::new(control, provider.clone(), sink.clone())
        .with_retry_policy(RetryPolicy::bounded_default());

    let out = engine
        .run(make_request(
            "run-retry-ok",
            "intent-r",
            "corr-r",
            "idem-r",
            complete_custody(),
        ))
        .unwrap();
    assert!(matches!(out, RunOutcome::Ready(_)));
    assert_eq!(provider.call_count(), 3);

    let snap = out.snapshot();
    // 1 custody retry + 2 provider retries + 1 validation retry = 4 retry records.
    assert_eq!(snap.retry_history.len(), 4);
    assert_eq!(
        snap.retry_history[0].work_class,
        WorkClass::ControlPlaneRead
    );
    assert_eq!(
        snap.retry_history[1].work_class,
        WorkClass::ProviderInference
    );
    assert_eq!(
        snap.retry_history[2].work_class,
        WorkClass::ProviderInference
    );
    assert_eq!(snap.retry_history[3].work_class, WorkClass::Validation);
    // Exponential backoff increases deterministically between provider attempt 1 and 2.
    assert!(snap.retry_history[2].backoff_ms > snap.retry_history[1].backoff_ms);
    // Original failure cause is preserved even after eventual recovery!
    assert!(matches!(
        snap.original_failure,
        Some(RunFailure::Custody { .. })
    ));
    assert!(
        sink.snapshot()
            .iter()
            .filter(|e| e.kind.as_str() == "run.activity.retry_scheduled")
            .count()
            == 4
    );
}

#[test]
fn permanent_failures_never_retry() {
    let control = ScriptedControlPlane::new();
    let provider = ScriptedProviderTurn::new(vec![Err(ProviderError::Rejected {
        reason: "invalid schema".to_string(),
    })]);
    let mut engine = GovernedRunEngine::new(control, provider.clone(), RecordingSink::default());

    let out = engine
        .run(make_request(
            "run-perm",
            "intent-p",
            "corr-p",
            "idem-p",
            complete_custody(),
        ))
        .unwrap();
    assert!(matches!(out, RunOutcome::Failed(_)));
    assert_eq!(provider.call_count(), 1);
    assert!(out.snapshot().retry_history.is_empty());
    assert!(matches!(
        out.snapshot().original_failure,
        Some(RunFailure::Provider {
            reason: ProviderError::Rejected { .. },
            ..
        })
    ));
}

#[test]
fn resume_after_validation_transient_failure_reuses_proposal_without_duplicating_provider() {
    let control = ScriptedControlPlane::new();
    // Validation fails transiently on both attempts of its 2-attempt budget.
    control
        .validation_results
        .lock()
        .unwrap()
        .push_back(Err(DecapodPortError::Transient {
            operation: "validate".to_string(),
            reason: "ephemeral failure 1".to_string(),
        }));
    control
        .validation_results
        .lock()
        .unwrap()
        .push_back(Err(DecapodPortError::Transient {
            operation: "validate".to_string(),
            reason: "ephemeral failure 2".to_string(),
        }));
    let provider = ScriptedProviderTurn::ok_default();
    let sink = RecordingSink::default();

    let mut engine = GovernedRunEngine::new(control.clone(), provider.clone(), sink.clone());
    let failed = engine
        .run(make_request(
            "run-val-retry",
            "intent-v",
            "corr-v",
            "idem-v",
            complete_custody(),
        ))
        .unwrap();
    assert!(matches!(failed, RunOutcome::Failed(_)));
    assert_eq!(provider.call_count(), 1);
    assert!(failed.snapshot().proposal.is_some());
    assert!(failed.snapshot().poison.is_none()); // 2 failures < 3 consecutive poison threshold

    // Escalation outcome classifies transient failure as Reflect (resumable).
    let esc = failed.escalation_outcome();
    assert_eq!(esc.disposition, EscalationDisposition::Reflect);
    assert!(esc.can_resume_independently);

    // Resume from an independent invocation: validation now passes; provider MUST NOT be called again!
    let sink2 = RecordingSink::default();
    let mut engine2 = GovernedRunEngine::new(control, provider.clone(), sink2.clone());
    let resume_req = ResumeRequest::from_snapshot(failed.snapshot());
    let ready = engine2.resume(failed, resume_req).unwrap();
    assert!(matches!(ready, RunOutcome::Ready(_)));
    assert_eq!(
        provider.call_count(),
        1,
        "provider inference must NOT be duplicated on validation resume"
    );
    assert!(
        sink2
            .snapshot()
            .iter()
            .any(|e| e.kind.as_str() == "run.activity.proposal_reused")
    );
    // Original validation failure survives in history.
    assert!(matches!(
        ready.snapshot().original_failure,
        Some(RunFailure::Validation { .. })
    ));
}

// ---------------------------------------------------------------------------
// 3. Uncertain-Effect Reconciliation Tests
// ---------------------------------------------------------------------------

#[test]
fn uncertain_effect_fails_closed_without_reconciliation_and_adopts_verified_applied() {
    let control = ScriptedControlPlane::new();
    let provider = ScriptedProviderTurn::new(vec![Err(ProviderError::UncertainEffect {
        reason: "connection reset after request sent".to_string(),
    })]);
    let mut engine =
        GovernedRunEngine::new(control.clone(), provider.clone(), RecordingSink::default());

    let uncertain = engine
        .run(make_request(
            "run-unc",
            "intent-u",
            "corr-u",
            "idem-u",
            complete_custody(),
        ))
        .unwrap();
    assert!(matches!(
        uncertain.snapshot().failure,
        Some(RunFailure::UncertainEffect {
            work_class: WorkClass::ProviderInference,
            ..
        })
    ));
    // Must NEVER auto-retry an uncertain effect!
    assert_eq!(provider.call_count(), 1);
    assert!(uncertain.snapshot().retry_history.is_empty());

    // Resume with default FailClosedReconciler -> STILL fails closed, 0 extra provider calls!
    let still_uncertain = engine
        .resume(
            uncertain.clone(),
            ResumeRequest::from_snapshot(uncertain.snapshot()),
        )
        .unwrap();
    assert!(matches!(
        still_uncertain.snapshot().failure,
        Some(RunFailure::UncertainEffect { .. })
    ));
    assert_eq!(provider.call_count(), 1);

    // Resume with reconciler proving the effect WAS applied -> adopts proposal, 0 extra provider calls!
    let applied_reconciler = StubReconciler {
        status: ReconciliationStatus::VerifiedApplied {
            proposal: Some(ProviderProposal {
                reference: id("reconciled-proposal-1"),
                output_digest: "sha256:reconciled".to_string(),
            }),
            validation: None,
            proof: None,
        },
    };
    let cancel = CancellationToken::new();
    let ready = engine
        .resume_with_reconciler(
            uncertain.clone(),
            ResumeRequest::from_snapshot(uncertain.snapshot()),
            &cancel,
            &applied_reconciler,
        )
        .unwrap();
    assert!(matches!(ready, RunOutcome::Ready(_)));
    assert_eq!(provider.call_count(), 1);
    assert_eq!(
        ready
            .snapshot()
            .proposal
            .as_ref()
            .map(|p| p.reference.as_str()),
        Some("reconciled-proposal-1")
    );

    // Separate case: reconciler proves effect was NOT applied -> safe to invoke provider once!
    let control2 = ScriptedControlPlane::new();
    let provider2 = ScriptedProviderTurn::new(vec![
        Err(ProviderError::UncertainEffect {
            reason: "socket closed before response".to_string(),
        }),
        Ok(ProviderProposal {
            reference: id("proposal-after-not-applied"),
            output_digest: "sha256:fresh".to_string(),
        }),
    ]);
    let mut engine2 = GovernedRunEngine::new(control2, provider2.clone(), RecordingSink::default());
    let u2 = engine2
        .run(make_request(
            "run-unc2",
            "intent-u2",
            "corr-u2",
            "idem-u2",
            complete_custody(),
        ))
        .unwrap();
    let not_applied_reconciler = StubReconciler {
        status: ReconciliationStatus::VerifiedNotApplied,
    };
    let ready2 = engine2
        .resume_with_reconciler(
            u2.clone(),
            ResumeRequest::from_snapshot(u2.snapshot()),
            &cancel,
            &not_applied_reconciler,
        )
        .unwrap();
    assert!(matches!(ready2, RunOutcome::Ready(_)));
    assert_eq!(provider2.call_count(), 2);
}

// ---------------------------------------------------------------------------
// 4. Poison-Work Quarantine & Original Failure Preservation Tests
// ---------------------------------------------------------------------------

#[test]
fn poison_work_quarantines_after_threshold_and_preserves_original_failure() {
    let control = ScriptedControlPlane::new();
    let provider = ScriptedProviderTurn::new(vec![
        Err(ProviderError::RateLimited {
            reason: "initial root cause 429".to_string(),
        }),
        Err(ProviderError::Timeout {
            reason: "second failure timeout".to_string(),
        }),
        Err(ProviderError::Unavailable {
            reason: "third failure 503".to_string(),
        }),
    ]);
    let sink = RecordingSink::default();
    let mut engine = GovernedRunEngine::new(control.clone(), provider.clone(), sink.clone())
        .with_retry_policy(RetryPolicy::bounded_default())
        .with_poison_policy(PoisonPolicy::bounded_default());

    let req = make_request(
        "run-poison",
        "intent-psn",
        "corr-psn",
        "idem-psn",
        complete_custody(),
    );
    let failed = engine.run(req.clone()).unwrap();
    assert!(matches!(failed, RunOutcome::Failed(_)));
    assert_eq!(provider.call_count(), 3);
    assert!(failed.snapshot().poison.is_some());
    assert!(
        engine
            .idempotency_ledger()
            .is_poisoned(&req.idempotency_key)
    );

    // Original failure cause is preserved verbatim!
    assert!(matches!(
        failed.snapshot().original_failure,
        Some(RunFailure::Provider {
            reason: ProviderError::RateLimited { ref reason },
            ..
        }) if reason == "initial root cause 429"
    ));
    let esc = failed.escalation_outcome();
    assert_eq!(esc.disposition, EscalationDisposition::Poisoned);
    assert!(esc.terminal_blocker);
    assert!(!esc.can_resume_independently);

    // Subsequent resume fails closed immediately with Poisoned and zero provider/control calls.
    let calls_before = control.calls().len();
    let resume_out = engine
        .resume(
            failed.clone(),
            ResumeRequest::from_snapshot(failed.snapshot()),
        )
        .unwrap();
    assert!(matches!(
        resume_out.snapshot().failure,
        Some(RunFailure::Poisoned {
            original_code: FailureCode::Provider,
            ..
        })
    ));
    assert!(matches!(
        resume_out.snapshot().original_failure,
        Some(RunFailure::Provider {
            reason: ProviderError::RateLimited { .. },
            ..
        })
    ));
    assert_eq!(control.calls().len(), calls_before);
    assert_eq!(provider.call_count(), 3);
}

// ---------------------------------------------------------------------------
// 5. Cancellation & Cancellation Race Tests
// ---------------------------------------------------------------------------

#[test]
fn cancellation_before_start_and_before_effect_is_typed_and_provider_free() {
    let control = ScriptedControlPlane::new();
    let provider = ScriptedProviderTurn::ok_default();
    let mut engine =
        GovernedRunEngine::new(control.clone(), provider.clone(), RecordingSink::default());

    // Pre-cancelled before start.
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel("user cancelled before launch");
    let out1 = engine
        .run_with_cancellation(
            make_request(
                "run-c1",
                "intent-c1",
                "corr-c1",
                "idem-c1",
                complete_custody(),
            ),
            &pre_cancel,
        )
        .unwrap();
    assert!(matches!(out1, RunOutcome::Cancelled(_)));
    assert_eq!(out1.snapshot().state, RunState::Cancelled);
    assert_eq!(
        out1.snapshot()
            .cancellation
            .as_ref()
            .map(|c| c.race_outcome),
        Some(CancellationRaceOutcome::CancelledBeforeStart)
    );
    assert!(control.calls().is_empty());
    assert_eq!(provider.call_count(), 0);

    // Cancelled during context resolution -> stops before inference!
    let mid_cancel = CancellationToken::new();
    let mut control2 = ScriptedControlPlane::new();
    control2.cancel_on_stage = Some(("context", mid_cancel.clone(), "cancelled during context"));
    let provider2 = ScriptedProviderTurn::ok_default();
    let mut engine2 = GovernedRunEngine::new(control2, provider2.clone(), RecordingSink::default());
    let out2 = engine2
        .run_with_cancellation(
            make_request(
                "run-c2",
                "intent-c2",
                "corr-c2",
                "idem-c2",
                complete_custody(),
            ),
            &mid_cancel,
        )
        .unwrap();
    assert!(matches!(out2, RunOutcome::Cancelled(_)));
    assert_eq!(
        out2.snapshot().cancellation.as_ref().map(|c| c.stage),
        Some(CancellationStage::Context)
    );
    assert_eq!(
        out2.snapshot()
            .cancellation
            .as_ref()
            .map(|c| c.race_outcome),
        Some(CancellationRaceOutcome::CancelledBeforeEffect)
    );
    assert_eq!(provider2.call_count(), 0);
}

#[test]
fn cancellation_racing_after_provider_preserves_proposal_and_resumes_without_duplicate_inference() {
    let race_token = CancellationToken::new();
    let control = ScriptedControlPlane::new();
    let mut provider = ScriptedProviderTurn::ok_default();
    provider.cancel_after_infer = Some((race_token.clone(), "late cancel during inference"));

    let mut engine =
        GovernedRunEngine::new(control.clone(), provider.clone(), RecordingSink::default());
    let cancelled = engine
        .run_with_cancellation(
            make_request(
                "run-race",
                "intent-race",
                "corr-race",
                "idem-race",
                complete_custody(),
            ),
            &race_token,
        )
        .unwrap();
    assert!(matches!(cancelled, RunOutcome::Cancelled(_)));
    let rec = cancelled.snapshot().cancellation.as_ref().unwrap();
    assert_eq!(rec.stage, CancellationStage::Inference);
    assert_eq!(
        rec.race_outcome,
        CancellationRaceOutcome::RacedAfterEffectCommitted
    );
    assert_eq!(
        rec.preserved_proposal
            .as_ref()
            .map(ProviderProposalRef::as_str),
        Some("proposal-1")
    );
    assert_eq!(provider.call_count(), 1);

    // Independent resume with a fresh non-cancelled token reuses the preserved proposal!
    let mut provider_clean = provider.clone();
    provider_clean.cancel_after_infer = None;
    let mut engine2 =
        GovernedRunEngine::new(control, provider_clean.clone(), RecordingSink::default());
    let ready = engine2
        .resume(
            cancelled.clone(),
            ResumeRequest::from_snapshot(cancelled.snapshot()),
        )
        .unwrap();
    assert!(matches!(ready, RunOutcome::Ready(_)));
    assert_eq!(
        provider_clean.call_count(),
        1,
        "preserved proposal from raced cancellation must prevent duplicate inference on resume"
    );

    // Late cancel racing with terminal Ready preserves Ready authority!
    let (preserved, race) = engine2.cancel_outcome(ready, "too late").unwrap();
    assert!(matches!(preserved, RunOutcome::Ready(_)));
    assert_eq!(race, CancellationRaceOutcome::AlreadyTerminal);
}

// ---------------------------------------------------------------------------
// 6. Table-Driven Idempotency Tests
// ---------------------------------------------------------------------------

#[test]
fn table_driven_idempotency_replay_conflict_and_correlation_preservation() {
    let control = ScriptedControlPlane::new();
    let provider = ScriptedProviderTurn::ok_default();
    let mut engine =
        GovernedRunEngine::new(control.clone(), provider.clone(), RecordingSink::default());
    let cancel = CancellationToken::new();

    let base = make_request(
        "run-idem-1",
        "intent-1",
        "corr-stable",
        "idem-key-1",
        complete_custody(),
    );

    // 1. Initial execution.
    let first = engine.run_idempotent(base.clone(), &cancel).unwrap();
    assert_eq!(first.disposition, IdempotencyDisposition::Executed);
    assert!(matches!(first.outcome, RunOutcome::Ready(_)));
    assert_eq!(provider.call_count(), 1);

    // 2. Exact duplicate replay -> Replayed, zero additional control-plane or provider calls.
    let calls_after_first = control.calls().len();
    let replay = engine.run_idempotent(base.clone(), &cancel).unwrap();
    assert_eq!(replay.disposition, IdempotencyDisposition::Replayed);
    assert_eq!(
        replay.outcome.snapshot().request.correlation_id.as_str(),
        "corr-stable"
    );
    assert_eq!(
        replay.outcome.snapshot().request.idempotency_key.as_str(),
        "idem-key-1"
    );
    assert_eq!(control.calls().len(), calls_after_first);
    assert_eq!(provider.call_count(), 1);

    // 3. Table of conflicting reuses of the same idempotency_key -> all fail closed!
    let conflicting_requests = vec![
        (
            "different run_id",
            make_request(
                "run-idem-2",
                "intent-1",
                "corr-stable",
                "idem-key-1",
                complete_custody(),
            ),
        ),
        (
            "different intent_id",
            make_request(
                "run-idem-1",
                "intent-2",
                "corr-stable",
                "idem-key-1",
                complete_custody(),
            ),
        ),
        (
            "different correlation_id",
            make_request(
                "run-idem-1",
                "intent-1",
                "corr-other",
                "idem-key-1",
                complete_custody(),
            ),
        ),
        (
            "different custody workspace",
            make_request(
                "run-idem-1",
                "intent-1",
                "corr-stable",
                "idem-key-1",
                CustodyBinding::complete(
                    id("session-1"),
                    id("task-1"),
                    id("work-unit-1"),
                    id("repo-1"),
                    id("workspace-other"),
                ),
            ),
        ),
    ];

    for (case, req) in conflicting_requests {
        let res = engine.run_idempotent(req, &cancel).unwrap();
        assert!(
            matches!(
                res.outcome.snapshot().failure,
                Some(RunFailure::InvalidRequest {
                    reason: InvalidRequestReason::IdempotencyConflict { .. },
                    ..
                })
            ),
            "case `{case}` must fail closed with IdempotencyConflict"
        );
        assert_eq!(control.calls().len(), calls_after_first);
        assert_eq!(provider.call_count(), 1);
    }

    // 4. Distinct idempotency_key executes cleanly.
    let distinct = make_request(
        "run-idem-3",
        "intent-3",
        "corr-3",
        "idem-key-2",
        complete_custody(),
    );
    let second = engine.run_idempotent(distinct, &cancel).unwrap();
    assert_eq!(second.disposition, IdempotencyDisposition::Executed);
    assert!(matches!(second.outcome, RunOutcome::Ready(_)));
    assert_eq!(provider.call_count(), 2);
}

// ---------------------------------------------------------------------------
// 7. Live PincherRuntime Hardening Tests
// ---------------------------------------------------------------------------

fn init_temp_git_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let root = dir.path();
    let run_git = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("git");
        assert!(status.success(), "git {:?} failed", args);
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "pincher-test@example.com"]);
    run_git(&["config", "user.name", "Pincher Test"]);
    std::fs::write(root.join("README.md"), "# Test Repo\n").unwrap();
    std::fs::write(root.join("app.txt"), "value=initial\n").unwrap();
    let bootstrap = NativeDecapodAdapter::new("bootstrap-init");
    bootstrap
        .ensure_local_repo_initialized(root, true)
        .expect("bootstrap local decapod repo");
    std::fs::write(
        root.join(".decapod/config.toml"),
        r#"schema_version = "1.0.0"

[init]
specs = false
ci = false
diagram_style = "ascii"
entrypoints = ["AGENTS.md", "CLAUDE.md", "GEMINI.md", "CODEX.md"]

[repo]
product_name = "demo"
product_summary = "Demo repo for Pincher issue #8 verification"
architecture_direction = "Minimal test repository"
product_type = "service_or_library"
done_criteria = "Tests pass"
base_branch = "main"
container_workspaces = false
mode = "local"

[custody]
isolation = "worktree"

[security]
enforcement_profile = "host_mediated"
"#,
    )
    .unwrap();
    run_git(&["add", "-A"]);
    let _ = Command::new("git")
        .current_dir(root)
        .args(["reset", "-q", "HEAD", "--", ".decapod/data"])
        .status();
    run_git(&["commit", "-m", "initial commit"]);
    dir
}

fn native_adapter_with_worker(agent_id: &str) -> Arc<NativeDecapodAdapter> {
    Arc::new(NativeDecapodAdapter::new(agent_id).with_worker_binary(env!("CARGO_BIN_EXE_pincher")))
}

struct FlakyRuntimeProvider {
    attempts: AtomicUsize,
    failures_before_ok: usize,
    error_kind: ProviderErrorKind,
    retryable: bool,
}

impl ModelProvider for FlakyRuntimeProvider {
    fn status(&self) -> ProviderStatus {
        ProviderStatus {
            configured: true,
            provider_name: "flaky-test".to_string(),
            model: "flaky-model".to_string(),
            endpoint_host: "127.0.0.1".to_string(),
            key_source: "fixture".to_string(),
            is_fixture: true,
            reasoning_effort: None,
            egress_scope: EgressScope::LocalOnly,
            config_revision: "flaky-v1".to_string(),
        }
    }

    fn is_fixture(&self) -> bool {
        true
    }

    fn complete<'a>(
        &'a self,
        _messages: &'a [ChatMessage],
        _tools: &'a [ToolDefinition],
        _cancelled: &'a AtomicBool,
        _on_delta: Option<DeltaCallback>,
    ) -> ProviderFuture<'a> {
        Box::pin(async move {
            let n = self.attempts.fetch_add(1, Ordering::SeqCst);
            if n < self.failures_before_ok {
                return Err(ProviderCallError::new(
                    self.error_kind,
                    format!("transient failure attempt {}", n + 1),
                )
                .with_http_status(429)
                .with_retryable(self.retryable)
                .into());
            }
            Ok(ModelCompletion {
                content: "Recovered cleanly after transient error.".to_string(),
                tool_calls: Vec::new(),
                finish_reason: Some("stop".to_string()),
                model: "flaky-model".to_string(),
                usage: None,
            })
        })
    }
}

fn make_tool_call(id_str: &str, name: &str, args: serde_json::Value) -> ModelToolCall {
    ModelToolCall {
        id: id_str.to_string(),
        name: name.to_string(),
        arguments_json: args.to_string(),
    }
}

#[tokio::test]
async fn runtime_refuses_resume_while_approval_pending_and_deduplicates_mutating_tools() {
    let repo = init_temp_git_repo();
    let state_dir = TempDir::new().unwrap();
    let kernel = native_adapter_with_worker("pincher-i8-approval");

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: request human approval before mutating.
        ScriptedTurn::Response {
            deltas: vec!["Requesting approval".to_string()],
            tool_calls: vec![make_tool_call(
                "call_dec_1",
                "request_human_decision",
                serde_json::json!({
                    "title": "Approve file write",
                    "rationale": "Requires human sign-off"
                }),
            )],
        },
        // Turn 2 (after approval): emit the SAME write_file tool call ID twice in a row.
        ScriptedTurn::Response {
            deltas: vec!["Writing file".to_string()],
            tool_calls: vec![
                make_tool_call(
                    "call_write_dup",
                    "write_file",
                    serde_json::json!({"path": "note.txt", "content": "once\n"}),
                ),
                make_tool_call(
                    "call_write_dup",
                    "write_file",
                    serde_json::json!({"path": "note.txt", "content": "once\n"}),
                ),
            ],
        },
        // Turn 3: complete.
        ScriptedTurn::Response {
            deltas: vec!["Done".to_string()],
            tool_calls: vec![],
        },
    ]));

    let runtime = PincherRuntime::new(
        kernel,
        provider,
        RunEventStore::new(state_dir.path()),
        "pincher-i8-approval",
    );

    let mut opts = StartIntentOptions::new(repo.path(), "Write note after approval");
    opts.plan_approved = true;
    let paused = runtime.run_intent(opts).await.unwrap();
    assert_eq!(paused.summary.state, HostRunState::AwaitingApproval);
    let run_id = paused.summary.run_id.clone();
    let decision_id = paused.pending_decisions[0].decision_id.clone();

    // Attempting resume_run while approval is pending MUST fail closed with APPROVAL_REQUIRED (409)!
    let err = runtime
        .resume_run(repo.path(), &run_id, None)
        .await
        .expect_err("resume must fail closed while approval is pending");
    let action_err = err
        .downcast_ref::<RuntimeActionError>()
        .expect("typed RuntimeActionError");
    assert_eq!(action_err.kind, RuntimeActionErrorKind::Conflict);
    assert_eq!(action_err.code, "APPROVAL_REQUIRED");

    // Approving via apply_decision resumes and runs the turn; duplicate write_file replays idempotently!
    let after_approve = runtime
        .apply_decision(
            repo.path(),
            &run_id,
            &decision_id,
            "approve",
            Some("approved".to_string()),
            "human-reviewer",
        )
        .await
        .unwrap();
    let worktree = Path::new(after_approve.summary.worktree_path.as_deref().unwrap());
    assert_eq!(
        std::fs::read_to_string(worktree.join("note.txt")).unwrap(),
        "once\n"
    );

    let events = runtime.read_events(repo.path(), &run_id, None).unwrap();
    let replay_count = events
        .iter()
        .filter(|e| {
            e.event_type == event_types::TOOL_FINISHED
                && e.payload.get("idempotent_replay").and_then(|v| v.as_bool()) == Some(true)
        })
        .count();
    assert_eq!(
        replay_count, 1,
        "second identical mutating tool call must be served via idempotent_replay"
    );
}

#[tokio::test]
async fn runtime_bounded_provider_retry_poison_quarantine_and_cancel_preserves_failed() {
    let repo = init_temp_git_repo();
    let state_dir = TempDir::new().unwrap();
    let kernel = native_adapter_with_worker("pincher-i8-retry");

    let fast_retry = RetryPolicy {
        provider_inference: WorkClassRetryBudget {
            max_attempts: 3,
            initial_backoff_ms: 0,
            max_backoff_ms: 0,
            allow_uncertain_effect_retry: false,
        },
        ..RetryPolicy::bounded_default()
    };

    // 1. Transient failure clears on attempt 3 -> recovers cleanly!
    let recovering_provider = Arc::new(FlakyRuntimeProvider {
        attempts: AtomicUsize::new(0),
        failures_before_ok: 2,
        error_kind: ProviderErrorKind::RateLimited,
        retryable: true,
    });
    let runtime_ok = PincherRuntime::new(
        kernel.clone(),
        recovering_provider.clone(),
        RunEventStore::new(state_dir.path()),
        "pincher-i8-retry",
    )
    .with_retry_policy(fast_retry.clone());

    let mut opts_ok = StartIntentOptions::new(repo.path(), "Recover from transient 429");
    opts_ok.request_mode = pincher::host_contract::RequestMode::ReadOnly;
    let recovered = runtime_ok.run_intent(opts_ok).await.unwrap();
    assert_eq!(recovering_provider.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(
        recovered.last_assistant_message.as_deref(),
        Some("Recovered cleanly after transient error.")
    );

    // 2. Persistent failure exhausts bounded budget -> quarantines as poison work!
    let always_flaky = Arc::new(FlakyRuntimeProvider {
        attempts: AtomicUsize::new(0),
        failures_before_ok: 100,
        error_kind: ProviderErrorKind::RateLimited,
        retryable: true,
    });
    let runtime_poison = PincherRuntime::new(
        kernel,
        always_flaky.clone(),
        RunEventStore::new(state_dir.path()),
        "pincher-i8-retry",
    )
    .with_retry_policy(fast_retry)
    .with_poison_policy(PoisonPolicy::bounded_default());

    let mut opts_fail = StartIntentOptions::new(repo.path(), "Persistent 429 poison test");
    opts_fail.request_mode = pincher::host_contract::RequestMode::ReadOnly;
    let failed = runtime_poison.run_intent(opts_fail).await.unwrap();
    assert_eq!(failed.summary.state, HostRunState::Failed);
    assert_eq!(always_flaky.attempts.load(Ordering::SeqCst), 3);

    // Late cancel_run on Failed MUST preserve HostRunState::Failed (never downgrade to Interrupted)!
    let after_cancel = runtime_poison
        .cancel_run(repo.path(), &failed.summary.run_id)
        .unwrap();
    assert_eq!(after_cancel.summary.state, HostRunState::Failed);

    // Subsequent resume_run on quarantined poison run fails closed with RUN_POISONED (zero extra provider calls)!
    let err = runtime_poison
        .resume_run(repo.path(), &failed.summary.run_id, None)
        .await
        .expect_err("poisoned run must refuse resume");
    let action_err = err
        .downcast_ref::<RuntimeActionError>()
        .expect("typed RuntimeActionError");
    assert_eq!(action_err.kind, RuntimeActionErrorKind::Conflict);
    assert_eq!(action_err.code, "RUN_POISONED");
    assert_eq!(always_flaky.attempts.load(Ordering::SeqCst), 3);
}
