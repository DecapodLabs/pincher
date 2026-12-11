# Interfaces

## Inbound Contracts
- **CLI (`src/main.rs`):** `pincher version [--json]` (reporting package `v0.3.2` via `CARGO_PKG_VERSION` and embedded `decapod = "=0.185.0"`), `pincher run --repo <path> --intent "<prompt>" [--read-only] [--transport native|process] [--events-jsonl]`, `pincher resume --repo <path> --run-id <id> [--message "..."]`, `pincher decide --repo <path> --run-id <id> --decision-id <id> --action approve|deny|respond [--comment "..."]`, `pincher cancel --repo <path> --run-id <id>`, `pincher runs --repo <path> [--json]`, `pincher events --repo <path> --run-id <id> [--after-seq N]`, `pincher serve --listen 127.0.0.1:<port> --auth-token-stdin [--allowed-repo <path>...]`. Also dispatches `DECAPOD_VALIDATE_WORKER=1`, `DECAPOD_KERNEL_SUBCOMMAND=1`, and `__project-check-worker` directly to `decapod_kernel::run()`.
- **Authenticated Loopback HTTP + SSE (`src/server.rs`):** Constant-time `Authorization: Bearer <token>` on every route: `GET /v1/health`, `GET/POST /v1/provider` (with `reasoning_effort`, `egress_mode`), `GET /v1/models` (`pincher.models.v1` catalog with reasoning capabilities & Ollama loopback discovery), `POST /v1/init-repo` (`pincher.init_repo.v1` explicit confirmation & canonical local `decapod init` + readback), `GET /v1/runs`, `GET /v1/inbox` (portfolio-wide deduplicated attention & decision inbox across allowed repos), `GET /v1/runs/{run_id}`, `GET /v1/events` (alias `/v1/stream`), `POST /v1/intents` (`SubmitIntentBody.plan_approved` defaults to `true` for session-native unattended runs while preserving explicit `false` opt-in; optional `request_mode`, `selection_context`), `POST /v1/runs/{run_id}/{decisions,handoff,pause,message,cancel,resume}`. Typed `RuntimeActionError` codes map fail-closed rejections via `ApiError::from_runtime` to exact HTTP statuses (`409 Conflict` for `COMPETING_SESSION_CONFLICT`, `REQUEST_ID_CONFLICT`, `DECISION_ALREADY_RESOLVED`, `DECISION_EXPIRED`, `DECISION_STALE_REVISION`, `HANDOFF_STALE_REVISION`, `PAUSE_STALE_REVISION`, `RUN_NOT_PAUSABLE`, `APPROVAL_REQUIRED`, `RUN_POISONED`, `RUN_HANDED_OFF`; `403 Forbidden` for `CLOUD_AUTHORITY_UNVERIFIED`, `LOCAL_AUTHORITY_RECEIPT_REQUIRED`, `WEBAUTHN_CEREMONY_UNSUPPORTED`, `DECISION_FOREIGN_BINDING`; `404 Not Found` for `DECISION_NOT_FOUND`, `RUN_NOT_FOUND`). `POST /v1/runs/{run_id}/decisions` (`DecisionBody` in `src/server.rs`) accepts optional `policy_receipt_envelope` (aliases `receipt_envelope`, `signed_receipt`) for Ed25519 v1 transition receipts while rejecting removed WebAuthn v2 ceremonies fail-closed (`#28`).
- **Model Tool Surface (`src/tools.rs`, `src/runtime.rs`):** Exposes `read_file`, `list_files`, `search_files`, `write_file`, `edit_file`, `run_command`, `request_human_decision` (optional, never required), `review_spec` (`ReviewSpecArgs` -> `ProposedAction::ReviewSpec` -> `GovernanceKernel::record_spec_review` for `REVIEWABLE_LIVING_SPECS`), and `validate_and_commit`.
- **Governed Run Continuation, Retry, Cancellation, and Idempotency Contract (`src/governed_run.rs`, re-exported in `src/lib.rs`, `#8`):** `GovernedRunEngine` exposes `with_retry_policy`, `with_poison_policy`, `with_idempotency_ledger`, `run_with_cancellation`, `run_idempotent` (`IdempotentRunResult` / `IdempotencyDisposition::{Executed, Replayed}`), `resume`, `resume_with_cancellation`, `resume_with_reconciler` (`EffectReconciler`, `FailClosedReconciler`, `ReconciliationStatus`), and `cancel_outcome` (`CancellationRaceOutcome::AlreadyTerminal`). `RunOutcome::escalation_outcome` maps run states to typed non-blocking `EscalationOutcome` (`EscalationDisposition::{Proceed, Reflect, HumanDecision, Blocked, Cancelled, Poisoned}`). `RunSnapshot` retains backward-compatible `#[serde(default)]` fields (`proposal`, `original_failure`, `failure_history`, `retry_history`, `cancellation`, `poison`, `attempt_count`), and `RunState::Cancelled` / `RunOutcome::Cancelled` make cooperative stops typed and observable. `PincherRuntime` exposes `with_retry_policy` and `with_poison_policy`.
- **Host Event & Authority Contract (`pincher.host.v1` + `selection.context.v1`, `src/host_contract.rs`, re-exported in `src/lib.rs`):** `AutonomousOutcomeState` (`denied`, `pending`, `external_blocked`, `uncertain`, `autonomous_remediation`, `completed`, `#[serde(rename_all = "snake_case")]`) is carried backward-compatibly on `ValidationRecord::outcome_state` (`#[serde(default)]`), `RunSummary::outcome_state` (`Option<AutonomousOutcomeState>`, `skip_serializing_if = "Option::is_none"`, with `RunSummary::effective_outcome_state()`), and `AuthorityReconciliation::outcome_state`. `RunSummary`, `ValidationRecord`, and `ProofRecord` also expose `authority_status`, `proof_applicability`, `publication_ready`, `validation_scope`, `kernel_receipt_id`, `kernel_receipt_sha256`, `candidate_tree_sha`, `accepted_base_sha`, `request_mode`, and `selection_context`. `event_types` includes `run.paused`, `handoff.accepted`, and `handoff.rejected`. `PendingDecision` and `DecisionReceipt` retain backward-compatible fields including `canonical_ack_sha256` (exact 64-hex SHA-256 matching Amnion #6's `ActionReceiptAck::canonical_sha256` `v1|...` formula), `policy_receipt_envelope` (Ed25519 v1 receipt JSON or path), and `cloud_portal` deep-link metadata. Shared fixtures in `fixtures/host_contract_v1/` remain 100% backward-compatible.

## Outbound Dependencies
- **Compiled-in `decapod_kernel` (frozen crates.io `decapod = "=0.185.0"`, `src/kernel_adapter.rs`, `src/decapod/rpc.rs`):** Native in-process governance kernel (`evaluate_prompt_library`, `execute_mediated_workspace_write`, `governance_document`, `todo::capture_execution_custody`, `todo::check_authoring`, `validate::run_validation` / `ValidationReceipt`, `execute_library_rpc`, `command_contract_digest`, `discover_source_inventory`) plus `ProcessDecapodAdapter` (`decapod capabilities --format json`, `decapod eval --stdin`, `decapod rpc --stdin`, `decapod action write --from-file`, `decapod govern plan review-spec`, `decapod govern artifacts checkpoint`, `decapod validate --format json`). Both adapters implement `GovernanceKernel::current_task_lease_generation`, `GovernanceKernel::record_spec_review`, `reconcile_monotonic_contract_digests`, and `verify_validation_outcome_freshness`; negotiate minimum version (`>= 0.180.0`) and required capabilities before mutating operations (`PROCESS_KERNEL_INCOMPATIBLE` on mismatch); validate requested actors against the authenticated adapter principal (`validate_actor_principal`); never fall back to native on process failure; and enforce defense-in-depth `fmt::Debug` secret redaction plus `redact_secrets_with_extra`.
- **Concrete Decapod Control-Plane Envelope Surface (`decapod.adapter-envelopes.v1`, `src/adapter_envelopes.rs`, `src/kernel_adapter.rs`, `#7`):** Exposes `EnvelopeCompatibilityMatrix`, `EnvelopeAuditRecord`, `VersionedEnvelopeSuite`, `VersionedEnvelopeFixture`, typed CLI/RPC envelope codecs (`TodoGetCliEnvelope`, `EffectiveGrantEnvelope`, `GovernPlanStatusEnvelope`, `ValidateCliEnvelope`), `parse_rpc_envelope`, `is_unsupported_rpc_error`, and deterministic translators (`translate_custody_envelopes`, `translate_context_envelope`, `translate_interlock_envelope`, `translate_native_assurance_result`, `translate_approval_envelopes`, `translate_native_effective_grant`, `translate_validate_envelope`, `translate_proof_readback`, `translate_unsupported_or_error`). Both `NativeDecapodAdapter::envelope_audit_log()` and `ProcessDecapodAdapter::envelope_audit_log()` retain lossless `receipt`, `allowed_next_ops`, `blocked_by`, `interlock`, `advisory`, `attestation`, and `error` records across all six `DecapodControlPlane` methods, backed by versioned positive/negative fixture suites in `fixtures/decapod_envelopes_v0_180_4/` and conformance tests in `tests/adapter_envelope_conformance.rs`.
- **OpenAI-Compatible & Local Loopback Model Provider (`src/provider.rs`):** HTTPS SSE streaming `/chat/completions` + `/models` discovery with `tools`/`tool_calls`, local loopback Ollama `/api/tags` + `/api/show` thinking detection, per-provider reasoning wire translation (`think` / `chat_template_kwargs.enable_thinking` / `reasoning_effort`), `LocalOnly` egress guard, and 10-variant `ProviderErrorKind` redaction.
- **Release & Governance Projection Baseline (`#28`, `v0.3.2`):** Aligns compiled-in `decapod_kernel`, `ProcessDecapodAdapter`, `PincherRuntime`, `src/host_contract.rs`, `src/tools.rs`, repository governance entrypoints, and managed Dockerfile projections with released Decapod `v0.185.0` while preserving all backward-compatible `pincher.host.v1` envelopes.

## Data Ownership
- Authoritative governance state lives strictly in the repository's `.decapod/` managed by Decapod.
- Pincher retains only bounded non-authoritative run event logs (`~/.cache/pincher/runs/<repo-hash>/<run-id>.jsonl`) and optional 0600 user provider config (`~/.config/pincher/provider.json`).

## Failure Semantics
- Prompt safety blocks fail closed before any inference.
- Confined tool violations emit typed `action.denied` events without mutating the worktree.
- Unsupported, `unknown_op`, `unsupported_no_recovery`, incompatible-version, or malformed Decapod CLI/RPC envelopes fail closed with `DecapodPortError::Incomplete` (`UNSUPPORTED_OPERATION` / `CONTROL_PLANE_ERROR`), blocking `GovernedRunEngine` before provider inference (`provider_calls == 0`).
- Validation failures emit `validation.failed` with exact check excerpts and drive bounded autonomous correction; unrecoverable failures terminate cleanly as `Failed` with preserved evidence.

<!-- decapod:declared-capabilities:start -->

## Declared Capability Surfaces

These declarations select authoring and proof obligations; they do not attest implemented runtime guarantees.

- `agent-loop`
- `amnion-host-integration`
- `decapod-trigger-integration`
- `model-inference`
- `multi-agent-coordination`
- `prompt-actor`
- `prompt-context-construction`
- `tool-function-calling`
- `typed-event-emission`

<!-- decapod:declared-capabilities:end -->

<!-- decapod:codebase-contract:start -->

## Codebase Contract Snapshot

- CLI/RPC/protocol surfaces (5): `src/decapod/cli.rs`, `src/decapod/rpc.rs`, `src/lib.rs`, `src/main.rs`, `src/server.rs`
- Manifest authority path: `.decapod/managed/.manifest.json`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `cce86ae623df89a30b96b96cba9b2a35376a55c5b5b59769624a552e526a4861`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (25 files), `tests/` (8 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
