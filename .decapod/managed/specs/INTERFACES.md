# Interfaces

## Inbound Contracts
- **CLI (`src/main.rs`):** `pincher version [--json]`, `pincher probe --repo <path> [--transport native|process] [--agent-id <id>] [--expected-kernel-range <semver>]` (emits JSON `ControlPlaneProbeReport` with explicit `AdapterProvenance` and exits non-zero when incompatible), `pincher run --repo <path> --intent "<prompt>" [--read-only] [--transport native|process] [--events-jsonl]`, `pincher resume --repo <path> --run-id <id> [--message "..."]`, `pincher decide --repo <path> --run-id <id> --decision-id <id> --action approve|deny|respond [--comment "..."]`, `pincher cancel --repo <path> --run-id <id>`, `pincher runs --repo <path> [--json]`, `pincher events --repo <path> --run-id <id> [--after-seq N]`, `pincher serve --listen 127.0.0.1:<port> --auth-token-stdin [--allowed-repo <path>...]`. Also dispatches `DECAPOD_VALIDATE_WORKER=1` / `__project-check-worker` directly to `decapod_kernel::run()`.
- **Authenticated Loopback HTTP + SSE (`src/server.rs`):** Constant-time `Authorization: Bearer <token>` on every route: `GET /v1/health`, `GET/POST /v1/provider` (with `reasoning_effort`, `egress_mode`), `GET /v1/models` (`pincher.models.v1` catalog with reasoning capabilities & Ollama loopback discovery), `POST /v1/init-repo` (`pincher.init_repo.v1` explicit confirmation & canonical local `decapod init` + readback), `GET /v1/runs`, `GET /v1/inbox` (portfolio-wide deduplicated attention & decision inbox across allowed repos), `GET /v1/runs/{run_id}`, `GET /v1/events` (alias `/v1/stream`), `POST /v1/intents` (optional `request_mode`, `selection_context`, `plan_approved`), `POST /v1/runs/{run_id}/{decisions,handoff,pause,message,cancel,resume}`. Typed `RuntimeActionError` codes map fail-closed rejections via `ApiError::from_runtime` across `decisions`, `handoff`, `pause`, `cancel`, and `resume` to exact HTTP statuses (`409 Conflict` for `REQUEST_ID_CONFLICT`, `DECISION_ALREADY_RESOLVED`, `DECISION_EXPIRED`, `DECISION_STALE_REVISION`, `HANDOFF_STALE_REVISION`, `PAUSE_STALE_REVISION`, `RUN_NOT_PAUSABLE`, `APPROVAL_REQUIRED`, `RUN_POISONED`, `RUN_HANDED_OFF`; `403 Forbidden` for `CLOUD_AUTHORITY_UNVERIFIED`, `LOCAL_AUTHORITY_RECEIPT_REQUIRED`, `DECISION_FOREIGN_BINDING`; `404 Not Found` for `DECISION_NOT_FOUND`, `RUN_NOT_FOUND`). `POST /v1/runs/{run_id}/decisions` (`DecisionBody` in `src/server.rs`) additionally accepts optional `policy_receipt_envelope` (aliases `receipt_envelope`, `signed_receipt`) wired into `ApplyDecisionOptions` for Ed25519 v1 and WebAuthn v2 transition receipts (`#2294`).
- **Governed Run Continuation, Retry, Cancellation, and Idempotency Contract (`src/governed_run.rs`, re-exported in `src/lib.rs`, `#8`):** `GovernedRunEngine` exposes `with_retry_policy`, `with_poison_policy`, `with_idempotency_ledger`, `run_with_cancellation`, `run_idempotent` (`IdempotentRunResult` / `IdempotencyDisposition::{Executed, Replayed}`), `resume`, `resume_with_cancellation`, `resume_with_reconciler` (`EffectReconciler`, `FailClosedReconciler`, `ReconciliationStatus`), and `cancel_outcome` (`CancellationRaceOutcome::AlreadyTerminal`). `RunOutcome::escalation_outcome` maps run states to typed non-blocking `EscalationOutcome` (`EscalationDisposition::{Proceed, Reflect, HumanDecision, Blocked, Cancelled, Poisoned}`). `RunSnapshot` retains backward-compatible `#[serde(default)]` fields (`proposal`, `original_failure`, `failure_history`, `retry_history`, `cancellation`, `poison`, `attempt_count`), and `RunState::Cancelled` / `RunOutcome::Cancelled` make cooperative stops typed and observable. `PincherRuntime` exposes `with_retry_policy` and `with_poison_policy`.
- **Native & Process `DecapodControlPlane` Port Surface (`src/decapod/{control_plane,native,process,mod}.rs`, re-exported in `src/lib.rs`, `#12`, `#2273`):** Exposes `DecapodTransport::{NativeLibrary, ProcessCli}`, `ProviderEvidenceKind::{DeterministicFixture, RealProvider}`, `AdapterProvenance`, `ControlPlaneProbeReport`, `TaskCreationOutcome`, `WorkspaceEnsureOutcome`, `KernelBoundaryScope::{PerRun, PerConsequentialAction, PerExactCandidate}`, `KernelOperationSpec`, `governed_run_operation_sequence()`, `default_required_ops()`, `default_host_contract()`, `NativeDecapodControlPlane` (strictly over `decapod_kernel::{discover_project_library, negotiate_library_compatibility, initialize_project_library, acquire_session_library, evaluate_prompt_library, execute_library_rpc, library_version}`), and `ProcessDecapodControlPlane` (standalone `decapod rpc --stdin`, `decapod eval --stdin`, `decapod session acquire` with scrubbed provider env). Both adapters implement `DecapodControlPlane` with cooperative `Arc<AtomicBool>` cancellation (`CANCELLED_PRE_EFFECT`), fail-closed `DecapodPortError::Unsupported` on unqualified/unknown RPC operations, and exact-candidate HEAD + tree + cleanliness + live `workspace.status` + canonical `ValidationReceipt` verification in `obtain_proof`.
- **Host Event & Authority Contract (`pincher.host.v1` + `selection.context.v1`, `src/host_contract.rs`):** `RunSummary`, `ValidationRecord`, and `ProofRecord` expose `authority_status`, `proof_applicability`, `publication_ready`, `validation_scope`, `kernel_receipt_id`, `kernel_receipt_sha256`, `candidate_tree_sha`, `accepted_base_sha`, `request_mode`, and `selection_context`. `event_types` includes `run.paused`, `handoff.accepted`, and `handoff.rejected`. `PendingDecision` carries typed irreducible-gate fields (`target_repo`, `scope`, `candidate_sha`, `base_sha`, `consequences`, `authority_required`, `expires_at`, `consent_channel` `"local"`|`cloud_portal`, `consent_url` formatted as `<portal_url>/?governance_request=<id>&project_id=<encoded_slug>` via `build_cloud_portal_consent_url`, `cloud_request_id`, `expected_revision`, `authority_generation`). `DecisionReceipt` exposes `receipt_id`, `receipt_sha256`, `canonical_ack_sha256` (exact 64-hex SHA-256 matching Amnion #6's `ActionReceiptAck::canonical_sha256` `v1|...` formula), `actor`, `subject_rev`, `operation`, `scope`, `custody_id`, `request_id`, `authority_basis` (including `local_webauthn`, `signed_policy_receipt`, `cloud_verified_decision`), `external_decision_id`, `policy_receipt_envelope` (inline Ed25519 v1 / WebAuthn v2 receipt JSON or regular file path), `authority_generation`, `expires_at`, `intent_id`, `session_id`, `work_unit_id`, and `freshness`. Updated shared fixtures live in `fixtures/host_contract_v1/`.

## Outbound Dependencies
- **Compiled-in `decapod_kernel` (frozen crates.io `decapod = 0.180.4`, checksum `82de9af68058351fd5bf581fa9be4fa844fccd06c1b8076bf8e5450f0ed6e50b`, `src/kernel_adapter.rs`, `src/decapod/rpc.rs`):** Native in-process governance kernel (`evaluate_prompt_library`, `execute_mediated_workspace_write`, `governance_document`, `todo::capture_execution_custody`, `todo::check_authoring`, `validate::run_validation` / `ValidationReceipt`, `execute_library_rpc`, upstream `#2232` `LibraryRpcRequest::Debug` redaction and `#2224` `workspace::get_workspace_status_for_actor`) plus `ProcessDecapodAdapter` (`decapod capabilities --format json`, `decapod eval --stdin`, `decapod rpc --stdin`, `decapod action write --from-file`, `decapod govern artifacts checkpoint`, `decapod validate --format json`). Both `ProcessDecapodAdapter` and `RpcClient` serialize directly against pinned `decapod_kernel::core::rpc` parameter structs (`RpcRequest`, `AgentInitParams`, `TodoAddParams`, `TodoClaimParams` strictly `{id, lease_seconds, intent_anchor}` with no legacy `agent` field, `TodoListParams`, `WorkspaceEnsureParams`, `WorkspaceStatusParams`, `ContextResolveParams` using `task_id`/`query`, `ContextCapsuleQueryParams` via `context.capsule.query`, `StoreUpsertParams`, `StoreQueryParams`, `ValidateRunParams`), negotiate minimum version (`>= 0.180.0`) and required capabilities before mutating operations (`PROCESS_KERNEL_INCOMPATIBLE` on mismatch), validate requested actors against the authenticated adapter principal (`validate_actor_principal`), and never fall back to native on process failure. Both adapters normalize mediated write outcomes through the canonical Decapod serde schema, invoke `decapod govern policy consume` (`consume_policy_transition_receipt`, `build_policy_consume_args`, `PolicyConsumeCarrier`, `PolicyConsumeOutcome`) under basic-trust agent identity for repository contract transitions before `checkpoint_and_validate` (`#2294`), and enforce defense-in-depth `fmt::Debug` secret redaction plus `redact_secrets_with_extra`.
- **OpenAI-Compatible & Local Loopback Model Provider (`src/provider.rs`):** HTTPS SSE streaming `/chat/completions` + `/models` discovery with `tools`/`tool_calls`, local loopback Ollama `/api/tags` + `/api/show` thinking detection, per-provider reasoning wire translation (`think` / `chat_template_kwargs.enable_thinking` / `reasoning_effort`), `LocalOnly` egress guard, and 10-variant `ProviderErrorKind` redaction.

## Data Ownership
- Authoritative governance state lives strictly in the repository's `.decapod/` managed by Decapod.
- Pincher retains only bounded non-authoritative run event logs (`~/.cache/pincher/runs/<repo-hash>/<run-id>.jsonl`) and optional 0600 user provider config (`~/.config/pincher/provider.json`).

## Failure Semantics
- Prompt safety blocks fail closed before any inference.
- Confined tool violations emit typed `action.denied` events without mutating the worktree.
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

- Repository signal fingerprint: `98e1d38d58544e5783fb50892f6c2b907cbd6d9a64072535d29a1d00cb4f0ece`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (27 files), `tests/` (7 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
