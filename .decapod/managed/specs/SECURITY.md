# Security

## Threat Model
- **Prompt Injection:** Evaluated via `decapod_kernel::evaluate_prompt_library` before inference; blocked prompts never reach the provider or tools.
- **Workspace Escape & Protected State Mutation:** `src/tools.rs` canonicalizes every path inside the isolated Decapod worktree, denying `..`, symlink escapes, and direct writes to machine-owned `.decapod/` state.
- **Destructive Command Execution:** `run_command` denies high-risk commands (`rm -rf`, `sudo`, `git push --force`, `curl|sh`) and strips all provider/session secret environment variables before spawning child processes.
- **Credential Exposure:** Eliminated legacy `session.token` INFO logging and `Debug`/`Serialize` leaks across `src/decapod/{mod,session,agent}.rs`; `SecretString` redacts API keys and bearer tokens across `Debug`, `Display`, events, and sanitized HTTP errors.

## Authentication
- `pincher serve` reads its bearer token exclusively from stdin (`--auth-token-stdin`) and verifies `Authorization: Bearer` in constant time (`constant_time_eq`) on every request, rejecting unauthenticated calls with `401`.

## Authorization
- `--allowed-repo` enforces canonical repository allowlisting (`403` on unlisted paths).
- `validate_actor_principal` (`src/kernel_adapter.rs`) enforces that every mutating and context-resolution request on both `NativeDecapodAdapter` and `ProcessDecapodAdapter` specifies an explicit non-`unknown` actor matching the adapter's authenticated principal (`ACTOR_PRINCIPAL_MISMATCH` on mismatch); `ProcessDecapodAdapter` never overrides child `DECAPOD_AGENT_ID` from unauthenticated labels, strips inherited `DECAPOD_SESSION_PASSWORD`/`DECAPOD_SESSION_TOKEN` when no session password is bound, and rejects competing task custody via Decapod's `TASK_CLAIM_CONFLICT` and `decapod action write` enforcement.
- `ProcessDecapodAdapter::negotiate_capabilities` fails closed (`PROCESS_KERNEL_INCOMPATIBLE` / `DecapodPortError::Incomplete`) on external `decapod` binaries older than `0.180.0` or missing required RPC capabilities, with zero fallback to `NativeDecapodAdapter`.
- **Fail-closed control-plane envelope translation (`#7`, `src/adapter_envelopes.rs`, `src/kernel_adapter.rs`):** `DecapodControlPlane::{validate_custody, resolve_context, evaluate_interlocks, approval_status, validate, obtain_proof}` never manufacture `Allow`, `NotRequired`, or `passed` without structured Decapod kernel evidence. `validate_custody` rejects wrong actors, closed tasks, expired leases, and protected branches; `evaluate_interlocks` enforces live `assurance.evaluate` / `AssuranceEngine` interlocks (`workspace_required`, `store_boundary_violation`, `verification_required`, `decision_required`) and `blocked_by`; `approval_status` enforces live `policy.grant.explain` / `evaluate_effective_grant` (`denied` / `unproven` / `stale` / unmatched `approval_required`) and workbranch `DRAFT` plan gating; `unknown_op`, `unsupported_no_recovery`, and unparseable/non-JSON responses fail closed with `DecapodPortError::Incomplete`, guaranteeing `provider_calls == 0` when any custody, context, interlock, or approval gate fails. Every `EnvelopeAuditRecord` runs `redact_secrets_with_extra` against bound session credentials so secrets never enter audit logs, snapshots, or host events.
- Independent human decision, local WebAuthn & Cloud authority enforcement (`#19`, `#2294`, `src/kernel_adapter.rs`, `src/runtime.rs`, `src/server.rs`): Pincher is strictly an execution host, never an approval authority. `reject_operator_impersonation` forbids impersonating `operator`, `is_irreducible_human_blocker` prevents autonomous recovery from self-approving repository-contract transitions or workbranch plans, and `verify_cloud_decision_strict` fails closed (`CLOUD_AUTHORITY_UNVERIFIED`, HTTP `403`) on any bare client `"approve"` click for a `cloud_portal` gate without an independently verified Cloud decision receipt matching exact `candidate_sha`, `base_sha`, `scope`, `current_generation_matches == true`, and unexpired `expires_at`. Local `repository_contract_transition` gates likewise fail closed (`LOCAL_AUTHORITY_RECEIPT_REQUIRED`, HTTP `403`) when no signed receipt envelope is attached, surfacing `local_webauthn` guidance pointing to `decapod govern policy request` without manual Ed25519 keygen. `consume_policy_transition_receipt` (`build_policy_consume_args` + `execute_policy_consume_cli`) executes `decapod govern policy consume` strictly under the basic-trust agent identity (`DECAPOD_AGENT_ID`, never `operator`; session credentials via env only, never argv) before re-running `checkpoint_and_validate`. `apply_decision_with_options`, `apply_handoff`, and `pause_run` emit `action.denied` and fail closed on expired, stale-revision, foreign-binding, already-resolved, or conflicting-`request_id` submissions.
- Decapod remains the sole authority for custody, action admission, approvals, validation, and proof readiness; Pincher never self-attests completion.
- **Resume Custody/Scope Immutability, Approval Anti-Replay, and Poison Quarantine (`#8`, `src/governed_run.rs`, `src/runtime.rs`):** `GovernedRunEngine::resume_with_reconciler` enforces exact field-by-field immutability across `intent_id`, `correlation_id`, `idempotency_key`, and all five `CustodyBinding` fields (`session`, `task`, `work_unit`, `repository`, `workspace`) both against the caller's `ResumeRequest` and fresh Decapod `CustodyEvidence` readback (`CustodyFailure::ScopeDrift`). Blocked approvals cannot be bypassed by `PincherRuntime::resume_run_with_options` (`APPROVAL_REQUIRED`, HTTP `409`), stale/foreign/duplicate approvals fail closed (`InvalidRequestReason::ApprovalMismatch`), denied approvals remain terminal blockers (`InvalidRequestReason::InvalidResume`), uncertain effects fail closed under `FailClosedReconciler` without auto-retry, conflicting `idempotency_key` reuse fails closed (`InvalidRequestReason::IdempotencyConflict`), and quarantined poison work (`PoisonRecord` / `RUN_POISONED`) refuses continuation before invoking control-plane mutations or model inference.

## Data Classification
- API keys and session secrets exist only in `SecretString` memory or 0600 user-level `~/.config/pincher/provider.json` and are never written to repositories, logs, `HostEvent`, or `GET /v1/provider` responses.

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

- Security/policy/auth surfaces (1): `tests/authority_parity.rs`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `6466a3e1098343c92060b0a0df3eb58c3a9f4d4b4c387e04b195ac76ddfbb4bc`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (6 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
