# Security

## Threat Model
- **Prompt Injection:** Evaluated via `decapod_kernel::evaluate_prompt_library` before inference; blocked prompts never reach the provider or tools.
- **Workspace Escape & Protected State Mutation:** `src/tools.rs` canonicalizes every path inside the isolated Decapod worktree, denying `..`, symlink escapes, and direct writes to machine-owned `.decapod/` state. For explicitly bounded governed intents (`#31`), `validate_and_canonicalize_path_scope` and `verify_admitted_boundary` (`src/kernel_adapter.rs`, `src/runtime.rs`) additionally reject absolute paths, `..` traversal, `.git`/`.decapod` targets, symlink escapes, stale base commits (`BASE_MISMATCH`), and unconfirmed intents (`INTENT_CONFIRMATION_REQUIRED`) before task admission or inference, and deny out-of-scope writes (`SCOPE_ESCAPE`) during execution. `verify_effective_backend_parity` (`#32`) prevents silent local fallback on hosted repositories across initialization, governed runs, linked worktrees, and resumed sessions. For caller-supplied `todo_id` binding (`#37`), `validate_decapod_todo_id` rejects flag-like (`-...`), whitespace, control-character, and path-traversal IDs fail-closed (`INVALID_TODO_ID`) prior to any CLI/kernel lookup, `verify_existing_task`/`bind_existing_task` enforce elected backend parity and refuse closed (`TODO_NOT_OPEN`) or foreign-claimed (`TODO_ALREADY_CLAIMED`) tasks without creating duplicate todos or touching local SQLite on remote-configured repositories, and `RequestMode::ReadOnly` runs with a bound `todo_id` still forbid silent escalation to `RequestMode::GovernedChange` (`READ_ONLY_ESCALATION_DENIED`) when no isolated worktree custody exists.
- **Destructive Command Execution:** `run_command` denies high-risk commands (`rm -rf`, `sudo`, `git push --force`, `curl|sh`) and strips all provider/session secret environment variables before spawning child processes.
- **Credential Exposure:** Eliminated legacy `session.token` INFO logging and `Debug`/`Serialize` leaks across `src/decapod/{mod,session,agent}.rs`; `SecretString` redacts API keys and bearer tokens across `Debug`, `Display`, events, and sanitized HTTP errors.

## Authentication
- `pincher serve` reads its bearer token exclusively from stdin (`--auth-token-stdin`) and verifies `Authorization: Bearer` in constant time (`constant_time_eq`) on every request, rejecting unauthenticated calls with `401`.

## Authorization
- `--allowed-repo` enforces canonical repository allowlisting (`403` on unlisted paths).
- `validate_actor_principal` (`src/kernel_adapter.rs`) enforces that every mutating and context-resolution request on both `NativeDecapodAdapter` and `ProcessDecapodAdapter` specifies an explicit non-`unknown` actor matching the adapter's authenticated principal (`ACTOR_PRINCIPAL_MISMATCH` on mismatch); `ProcessDecapodAdapter` never overrides child `DECAPOD_AGENT_ID` from unauthenticated labels, strips inherited `DECAPOD_SESSION_PASSWORD`/`DECAPOD_SESSION_TOKEN` when no session password is bound, and rejects competing task custody via Decapod's `TASK_CLAIM_CONFLICT` and `decapod action write` enforcement.
- `ProcessDecapodAdapter::negotiate_capabilities` fails closed (`PROCESS_KERNEL_INCOMPATIBLE` / `DecapodPortError::Incomplete`) on external `decapod` binaries older than `0.180.0` or missing required RPC capabilities, with zero fallback to `NativeDecapodAdapter`.
- **Fail-closed control-plane envelope translation (`#7`, `src/adapter_envelopes.rs`, `src/kernel_adapter.rs`):** `DecapodControlPlane::{validate_custody, resolve_context, evaluate_interlocks, approval_status, validate, obtain_proof}` never manufacture `Allow`, `NotRequired`, or `passed` without structured Decapod kernel evidence. `validate_custody` rejects wrong actors, closed tasks, expired leases, and protected branches; `evaluate_interlocks` enforces live `assurance.evaluate` / `AssuranceEngine` interlocks (`workspace_required`, `store_boundary_violation`, `verification_required`, `decision_required`) and `blocked_by`; `approval_status` enforces live `policy.grant.explain` / `evaluate_effective_grant` (`denied` / `unproven` / `stale` / unmatched `approval_required`) and workbranch `DRAFT` plan gating; `unknown_op`, `unsupported_no_recovery`, and unparseable/non-JSON responses fail closed with `DecapodPortError::Incomplete`, guaranteeing `provider_calls == 0` when any custody, context, interlock, or approval gate fails. Every `EnvelopeAuditRecord` runs `redact_secrets_with_extra` against bound session credentials so secrets never enter audit logs, snapshots, or host events.
- Session-native authority invariants, non-weakening contract enforcement & Cloud/receipt verification (`#28`, `#19`, `#2294`, `src/kernel_adapter.rs`, `src/runtime.rs`, `src/server.rs`): Pincher is strictly an execution host, never an approval or privilege-escalation authority.
  - `reject_operator_impersonation` forbids impersonating `operator`; `is_external_permission_blocker` ensures genuine external permission denials (`AUTHORIZATION_DENIED`, `REPO_ACCESS_DENIED`, `GRANT_REVOKED`, `CONTROLLER_CONTRACT_UNSUPPORTED`, `MFA_REQUIRED`, `CLOUD_APPROVAL_REQUIRED`, `EXTERNAL_PERMISSION_DENIED`) always classify as `AutonomousOutcomeState::ExternalBlocked` and can NEVER be retried, self-recovered, or fabricated into approval.
  - `reconcile_monotonic_contract_digests` + `verify_strict_monotonic_non_weakening` refuse digest reconciliation fail-closed (`CONTRACT_WEAKENING_DENIED`) whenever a candidate removes or weakens any accepted required command, execution, timeout, platform, non-`ci_only` coverage, strict profile, `canonical_local_target`, or `non_verification_paths`. Decapod `v0.185.0` Layer B dual-root verification rejects circular verifier sabotage (`ACCEPTED_BASE_VERIFIER_FAILED`), and `check_protected_write_path` + Decapod `action_admission` deny direct mutations to `.git/*` and machine-owned `.decapod/*` state.
  - `verify_validation_outcome_freshness` and `reconcile_canonical_authority` verify live HEAD, tree SHA, clean worktree, accepted base SHA, live task ownership & lease generation (`COMPETING_SESSION_CONFLICT`, `LEASE_FENCING_CONFLICT`, `STALE_RESULT_REPLAY` -> `AutonomousOutcomeState::Uncertain`), and canonical on-disk `ValidationReceipt` integrity before admitting `Completed`.
  - Removed local WebAuthn v2 / passkey ceremonies fail closed (`WEBAUTHN_CEREMONY_UNSUPPORTED`), ordinary local repository-contract transitions never route to human passkey/WebAuthn prompts, and `review_spec` (`GovernanceKernel::record_spec_review`) delegates strictly to Decapod's `govern plan review-spec` (refusing non-canonical spec paths with `INVALID_SPEC_REVIEW_PATH` and preserving Decapod's `SPEC_REVIEW_DECISION_REQUIRED` / `SPEC_REVIEW_REASON_INSUFFICIENT` invariants).
  - Explicit `cloud_portal` gates (`verify_cloud_decision_strict`) still fail closed (`CLOUD_AUTHORITY_UNVERIFIED`, HTTP `403`) on any bare client `"approve"` click without independently verified Cloud proof matching exact `candidate_sha`, `base_sha`, `scope`, `current_generation_matches == true`, and unexpired `expires_at`; explicit `POLICY_TRANSITION_REQUIRED` gates still fail closed (`LOCAL_AUTHORITY_RECEIPT_REQUIRED`, HTTP `403`) without a signed Ed25519 v1 receipt envelope. `consume_policy_transition_receipt` executes `decapod govern policy consume` strictly under the basic-trust agent identity (`DECAPOD_AGENT_ID`, never `operator`; credentials via env only). `apply_decision_with_options`, `apply_handoff`, and `pause_run` emit `action.denied` and fail closed on expired, stale-revision, foreign-binding, already-resolved, or conflicting-`request_id` submissions.
- Decapod remains the sole authority for custody, action admission, approvals, validation, and proof readiness; Pincher never self-attests completion. Structured `SelectionContext` and `ComparisonContext` scope objects fail closed on `grants_authority = true` or `include_raw_source = true`, comparison turns are strictly confined to `RequestMode::ReadOnly` (`COMPARISON_READ_ONLY_REQUIRED`) and reject `comparison_id` collisions across distinct `pair_fingerprint`s (`COMPARISON_ID_CONFLICT`), observational `progress.observed` and `assessment.observed` records reject `grants_readiness = true` at deserialization and enforce `ASSESSMENT_IDENTITY_CONFLICT` / `ASSESSMENT_CONTRADICTORY_VERDICT` / `ASSESSMENT_SELF_SUPERSESSION`, and external worktree HEAD drift or missing live SHAs fail closed on resume (`STALE_CONTEXT_REJECTED`) regardless of whether a follow-up message is supplied.
- **Resume Custody/Scope Immutability, Approval Anti-Replay, and Poison Quarantine (`#8`, `src/governed_run.rs`, `src/runtime.rs`):** `GovernedRunEngine::resume_with_reconciler` enforces exact field-by-field immutability across `intent_id`, `correlation_id`, `idempotency_key`, and all five `CustodyBinding` fields (`session`, `task`, `work_unit`, `repository`, `workspace`) both against the caller's `ResumeRequest` and fresh Decapod `CustodyEvidence` readback (`CustodyFailure::ScopeDrift`). Blocked approvals cannot be bypassed by `PincherRuntime::resume_run_with_options` (`APPROVAL_REQUIRED`, HTTP `409`), stale/foreign/duplicate approvals fail closed (`InvalidRequestReason::ApprovalMismatch`), denied approvals remain terminal blockers (`InvalidRequestReason::InvalidResume`), uncertain effects fail closed under `FailClosedReconciler` without auto-retry, conflicting `idempotency_key` reuse fails closed (`InvalidRequestReason::IdempotencyConflict`), and quarantined poison work (`PoisonRecord` / `RUN_POISONED`) refuses continuation before invoking control-plane mutations or model inference.
- **Native `#2214` Library Seam & Process Control-Plane Isolation (`#12`, `src/decapod/{control_plane,native,process}.rs`):** `NativeDecapodControlPlane` interacts strictly through Decapod's qualified in-process library seam with ZERO direct `.decapod/data/*.db` access, ZERO spawned `decapod` binaries, fail-closed version/profile compatibility negotiation (`negotiate_library_compatibility`), fail-closed `DecapodPortError::Unsupported` on unqualified/unknown RPC operations, and `STALE_EVIDENCE` rejection in `obtain_proof` on uncommitted modifications, moved HEAD, or mismatched canonical `ValidationReceipt`. `ProcessDecapodControlPlane` passes RPC requests exclusively over `decapod rpc --stdin` (zero JSON/secret payloads on `argv`), scrubs `SCRUBBED_PROVIDER_ENV_VARS` before every child command, and never delegates to the native library seam. Both adapters redact `session_password` and `session_token` in custom `fmt::Debug` implementations and enforce cooperative `Arc<AtomicBool>` pre-effect cancellation (`CANCELLED_PRE_EFFECT`) before inference or mutation.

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

- Repository signal fingerprint: `1de3cb3d1df78615c5fba7f4a8a35df474d642d8c67a8af3727ec5a363b3067d`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (28 files), `tests/` (15 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
