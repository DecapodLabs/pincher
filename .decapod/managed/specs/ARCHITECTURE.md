# Architecture

## Direction
Pincher (`v0.3.2`, Rust edition 2024, `unsafe_code = "forbid"`) is a single-crate runtime library and executable compiling `decapod_kernel` (crates.io `decapod = "=0.185.0"`, `default-features = false`) directly in-process while qualifying `ProcessDecapodAdapter` against the exact same separately installed `decapod v0.185.0` binary for strict CLI/RPC transport parity (`#18`), session-native autonomous engineering without mandatory human approvals (`#28`), independent Cloud/signed-receipt decision consumption + autonomous Decapod recovery (`#19`, `#2294`), and authoritative approval resume / cooperative cancellation / bounded retry / poison quarantine / idempotency (`#8`, PR `#24`) with zero fallback to native, governed under the released Decapod `v0.185.0` baseline.

## Current Facts
- Compiles `decapod_kernel` `v0.185.0` natively via Cargo without requiring an external `decapod` executable on `PATH`, and dispatches supervised `DECAPOD_VALIDATE_WORKER=1` (forwarding `DECAPOD_VALIDATE_ACTOR`), `DECAPOD_KERNEL_SUBCOMMAND=1`, and `__project-check-worker` invocations in `src/main.rs` directly to `decapod_kernel::run()` for multi-actor validation and `govern plan review-spec` isolation without process-global env mutation.
- `ProcessDecapodAdapter` (`src/kernel_adapter.rs`) and `src/adapter_envelopes.rs` (`#7`, `#18`) negotiate external `decapod capabilities --format json` (`>= 0.180.0` and required RPC capability set), serialize pinned `decapod_kernel::core::rpc` typed request structs over `decapod rpc --stdin` (`TodoAddParams`, `TodoClaimParams`, `WorkspaceEnsureParams`, `WorkspaceStatusParams`, `ContextResolveParams`, `AssuranceEvaluateParams`, `PolicyGrantExplainParams`, `SpecsRefreshParams`), translate structured CLI/RPC responses (`TodoGetCliEnvelope`, `RpcResponse`, `EffectiveGrantEnvelope`, `GovernPlanStatusEnvelope`, `ValidateCliEnvelope`, and canonical `ValidationReceipt`) into `DecapodControlPlane` outcomes while retaining receipts, `allowed_next_ops`, `blocked_by`, `interlock`, `advisory`, `attestation`, and `error` records in secret-redacted `EnvelopeAuditRecord` logs, record governed spec reviews via `decapod govern plan review-spec`, record checkpoints via `decapod govern artifacts checkpoint` with `Decapod-Checkpoint` trailers, refresh managed specs on follow-up code/repair commits prior to checkpointing, validate custody and lease generation via `decapod todo get` + `workspace.status`, fail closed with `DecapodPortError::Incomplete` on unsupported or malformed responses without native fallback, and persist canonical `ValidationReceipt` from verified zero-failure `decapod validate --format json` `ValidationReport` outputs. `NativeDecapodAdapter` invokes the matching compiled-in `AssuranceEngine::evaluate`, `evaluate_effective_grant`, and `governance_document` APIs through the exact same translator functions so both transports share identical interlock, approval, and proof semantics.
- Exposes both a foreground CLI (`pincher probe|run [--read-only]|resume|decide|cancel|runs|events|version`) and an authenticated loopback HTTP/SSE runtime server (`pincher serve --listen 127.0.0.1:<port> --auth-token-stdin`) with portfolio-wide `GET /v1/inbox` owned by local hosts such as Darkmatter and Amnion.
- Implements `NativeDecapodControlPlane` (`src/decapod/native.rs`, `DecapodTransport::NativeLibrary`) strictly over Decapod's `#2214` library seam (`discover_project_library`, `negotiate_library_compatibility`, `initialize_project_library`, `acquire_session_library`, `evaluate_prompt_library`, `execute_library_rpc`, `library_version`) alongside `ProcessDecapodControlPlane` (`src/decapod/process.rs`, `DecapodTransport::ProcessCli`, `decapod rpc --stdin`, `decapod eval --stdin`, `decapod session acquire`) and shared provenance/freshness/sequence primitives (`src/decapod/control_plane.rs`). Neither adapter reads or writes `.decapod/data/*.db` directly, forwards provider credentials, or duplicates policy evaluation.

## Topology
```text
Amnion TUI / Darkmatter Bridge
        |  pincher.host.v1 (CLI / Authenticated Loopback HTTP+SSE)
        v
+-----------------------------------------------------------------------+
| Pincher Runtime (src/runtime.rs, src/server.rs, src/host_contract.rs) |
|  Prompt Admission -> Task Custody -> Worktree Isolation               |
|  -> Bounded Context -> OpenAI-Compat Provider (src/provider.rs)       |
|  -> Confined Tools & Patches (src/tools.rs)                           |
|  -> Decapod Checkpoint + Validation + Autonomous Correction Loop      |
+------------------------+------------------------+---------------------+
                         |                        |
                         v                        v
        Compiled-in Decapod Kernel       OpenAI-Compatible LLM API
        (src/kernel_adapter.rs)          (NVIDIA NIM / OpenAI / Custom)
```

## Execution Path
1. **Prompt Safety Gate & Mode Selection:** `NativeDecapodAdapter::evaluate_prompt` calls `decapod_kernel::evaluate_prompt_library` before any inference or state mutation; blocked prompts terminate immediately as `Blocked` (`AuthorityStatus::Blocked`, `ProofApplicability::Denied`). `RequestMode::ReadOnly` runs skip task/worktree creation and refuse all mutating tools at admission (`READ_ONLY_INQUIRY_MUTATION_DENIED`).
2. **Custody & Isolation (`GovernedChange`):** When an optional existing `todo_id` is supplied (`#37`), validates format via `validate_decapod_todo_id` and verifies task existence in the repository's elected Decapod backend via `GovernanceKernel::verify_existing_task` before creating a run or emitting events (enforcing backend parity on `NativeDecapodAdapter` and delegating to `decapod todo get --format json --headless --id <id>` on `ProcessDecapodAdapter` with zero silent local SQLite fallback), then claims the existing task via `GovernanceKernel::bind_existing_task` instead of creating a duplicate todo. When `todo_id` is omitted, preserves unchanged default behavior: initializes Local `.decapod/` if authorized (surfacing all store/governance errors truthfully) and creates & exclusively claims a fresh Decapod todo before ensuring an isolated Git worktree branch via `decapod_kernel::core::{todo, workspace}`.
3. **Bounded Context, Selection Orientation & Streaming Inference:** Resolves Decapod context + repo inventory, appends any `SelectionContext` (`selection.context.v1`) explicitly marked as read-only orientation (never authorization), and calls `OpenAiCompatibleProvider`.
4. **Mediated Writes, Governed Spec Reviews & Session-Native Admission (`#28`, `#19`, `#2294`):** Local path confinement runs as defense-in-depth; `write_file` and `edit_file` execute through Decapod's authoritative 3-step mediated write pipeline (`execute_mediated_workspace_write` in native mode / `decapod action write --from-file` in process mode), persisting `KernelExecutionWitness` and `ActionEffectReceipt` without raw-write fallback. The `review_spec` tool (`src/tools.rs`, `src/runtime.rs`, `GovernanceKernel::record_spec_review` in `src/kernel_adapter.rs`) records content-bound living-spec reviews for `REVIEWABLE_LIVING_SPECS` (`ARCHITECTURE.md`, `INTERFACES.md`, `OPERATIONS.md`, `SECURITY.md`) via Decapod's `govern plan review-spec` without bypassing `SPEC_REVIEW_DECISION_REQUIRED` or `SPEC_REVIEW_REASON_INSUFFICIENT`. Ordinary local repository-contract transitions are adjudicated deterministically by Decapod `v0.185.0` Layer A (monotonic non-weakening) and Layer B (dual-root local verification); `extract_irreducible_gate` does NOT emit human passkey/WebAuthn `PendingDecision` gates for ordinary local `ACCEPTED_REPOSITORY_CONTRACT_CHANGED` transitions, and `build_policy_consume_args` / `apply_decision_with_options` reject removed WebAuthn v2 ceremonies fail-closed (`WEBAUTHN_CEREMONY_UNSUPPORTED`). Explicit `cloud_portal` gates (`build_cloud_portal_consent_url` -> `<portal_url>/?governance_request=<id>&project_id=<encoded_slug>`), explicit `POLICY_TRANSITION_REQUIRED` / `HUMAN_AUTHORIZATION_REQUIRED`, and opted-in `NEEDS_PLAN_APPROVAL` (`plan_approved = false`) remain supported with fail-closed receipt verification (`CLOUD_AUTHORITY_UNVERIFIED`, `LOCAL_AUTHORITY_RECEIPT_REQUIRED`, `consume_policy_transition_receipt`).
5. **Exact-Candidate Validation, 6-Way Outcome Classification, Monotonic Recovery & Freshness Fencing (`#28`, `#19`):** `validate_and_commit` stages authored material (refreshing managed living-spec projections via `specs.refresh` whenever `.decapod/managed/specs` exists and staged material changed, preventing `OUT_OF_SYNC_SPECS` and `UNCOMMITTED_PUBLICATION_CONTENT` on follow-up repair commits), records a Decapod checkpoint with `Decapod-Checkpoint` trailer, commits in the isolated worktree, and runs Decapod validation with ZERO failure filtering. `classify_autonomous_outcome` (`src/kernel_adapter.rs`) strictly separates `AutonomousOutcomeState::{Denied, Pending, ExternalBlocked, Uncertain, AutonomousRemediation, Completed}`:
   - `ExternalBlocked` (`is_external_permission_blocker`: `AUTHORIZATION_DENIED`, `REPO_ACCESS_DENIED`, `GRANT_REVOKED`, `CONTROLLER_CONTRACT_UNSUPPORTED`, `CLOUD_APPROVAL_REQUIRED`, `MFA_REQUIRED`, `EXTERNAL_PERMISSION_DENIED`, etc.) halts fail-closed immediately with ZERO retries and ZERO fabricated approval.
   - `Uncertain` (`COMPETING_SESSION_CONFLICT`, `LEASE_FENCING_CONFLICT`, `STALE_RESULT_REPLAY`, `PUBLICATION_MATERIAL_BASE_CHANGED`, `UNCERTAIN_POST_SEND_EFFECT`) halts fail-closed until fresh reconciliation; `verify_validation_outcome_freshness` verifies live HEAD, tree SHA, clean worktree, accepted base SHA, live task owner & lease generation (`GovernanceKernel::current_task_lease_generation` / `PersistedLoopState::bound_lease_generation`), and canonical on-disk `ValidationReceipt` integrity before admitting `Completed`.
   - `AutonomousRemediation` keeps the run `Active` for bounded root-cause repair (including failed proof checks and `ACCEPTED_BASE_VERIFIER_FAILED` dual-root rejections) and bounded 1-retry `recover_ordinary_blocker` (`specs.refresh`, `session.acquire`, `todo.renew_lease`, and `reconcile_monotonic_contract_digests` for `SOURCE_CONTRACT_CHANGED` / `STALE_COMMAND_CONTRACT` which fails closed with `CONTRACT_WEAKENING_DENIED` on any accepted obligation weakening).
6. **Independent Authority Reconciliation & Competing-Session Detection:** `reconcile_run_authority` independently re-reads live Git HEAD, tree SHA, dirty source files, accepted base SHA, live task lease custody and actor ownership (`todo::capture_execution_custody`, flagging foreign takeover as `COMPETING_SESSION_CONFLICT` -> `Uncertain`), and cryptographic `ValidationReceipt` integrity from `.decapod/governance.json`, rejecting missing, forged, tampered, foreign, stale, historical, wrong-base, or displaced-custody claims on load/restart and feeding `GET /v1/inbox`.
7. **Governed Continuation, Cancellation Races, Bounded Retries, Poison Quarantine, and Idempotency (`#8`):** `GovernedRunEngine` (`src/governed_run.rs`) executes each work class (`WorkClass::{ControlPlaneRead, ProviderInference, Validation, Proof, SideEffectAction}`) under explicit bounded `RetryPolicy` and `PoisonPolicy` rules, classifies errors into `ErrorDisposition` (`Transient`, `Permanent`, `UncertainEffect`, `Cancelled`, `ApprovalRequired`, `TerminalBlocker`), preserves `original_failure` and `failure_history`, quarantines repeated/exhausted failures into `PoisonRecord`, and enforces exact-fingerprint replay / conflict rejection via its bounded non-authoritative `IdempotencyLedger`. `resume_with_reconciler` verifies immutable custody/scope (`verify_resume_scope`, `verify_custody_evidence_matches_binding`), reconciles uncertain effects via `EffectReconciler` (default `FailClosedReconciler`), rejects stale/foreign/duplicate/denied approvals, re-runs fresh authoritative Decapod readback, and reuses already-committed `ProviderProposal` evidence without duplicating inference. `CancellationToken` and `cancel_outcome` classify pre-start, pre-effect, post-effect-committed, and post-terminal cancellation races (`CancellationRaceOutcome`) while preserving committed evidence. `PincherRuntime` (`src/runtime.rs`) mirrors these invariants with `RetryPolicy`/`PoisonPolicy` provider retries, `APPROVAL_REQUIRED` / `RUN_POISONED` / `RUN_HANDED_OFF` fail-closed `resume_run_with_options` guards, late-cancel preservation of terminal `Failed`/`Ready`/`HandedOff` states, and `completed_tool_calls` SHA-256 idempotency deduplication across mutating tools.

## Governed-Run Port Kernel Operation Sequence & Boundaries (`#12`, `#2273`)
`governed_run_operation_sequence()` (`src/decapod/control_plane.rs`) codifies the exact dependency order and boundary scope behind `DecapodControlPlane`, removing model-mediated governance ceremony while preserving identical repository-owned state across `NativeDecapodControlPlane` and `ProcessDecapodControlPlane`:

| Step | Port Method | Authoritative Decapod Operation | Boundary Scope | Depends On |
|---|---|---|---|---|
| 1 | `negotiate_compatibility` | `negotiate_library_compatibility` / `interop.manifest` | `per_run` | — |
| 2 | `discover_project` | `discover_project_library` | `per_run` | Step 1 |
| 3 | `initialize_project_authorized` | `initialize_project_library` | `per_run` | Step 2 |
| 4 | `acquire_session` | `acquire_session_library` / `session acquire` | `per_run` | Step 1 |
| 5 | `evaluate_prompt` | `evaluate_prompt_library` / `eval --stdin` | `per_run` | — |
| 6 | `create_and_claim_task` | `todo.add` -> `todo.claim` | `per_run` | Step 4 |
| 7 | `ensure_isolated_workspace` | `workspace.ensure` | `per_run` | Step 6 |
| 8 | `DecapodControlPlane::validate_custody` | `workspace.status` -> `agent.init` -> `todo.list` | `per_consequential_action` | Step 7 |
| 9 | `DecapodControlPlane::resolve_context` | `context.resolve` | `per_consequential_action` | Step 8 |
| 10 | `DecapodControlPlane::evaluate_interlocks` | `workspace.status` + RPC `blocked_by`/`interlock`/`advisory` | `per_consequential_action` | Step 9 |
| 11 | `DecapodControlPlane::approval_status` | RPC `approval` / `decision_gate` blockers | `per_consequential_action` | Step 10 |
| 12 | `DecapodControlPlane::validate` | Pre/post Git candidate snapshot + `validate.run` | `per_exact_candidate` | Step 11 |
| 13 | `DecapodControlPlane::obtain_proof` | Candidate freshness + `workspace.status` + canonical `ValidationReceipt` readback | `per_exact_candidate` | Step 12 |

Independent non-native harnesses consume the exact same Decapod process CLI/RPC surfaces without embedding Pincher; native linkage proves zero-binary execution and transport parity but never establishes authority equivalence or replaces mandatory mediation.

## Concurrency and Runtime Model
- Tokio async runtime managing concurrent per-repo runs with per-run `AtomicBool` cooperative cancellation, broadcast SSE fan-out, deterministic `CancellationToken` race handling in `src/governed_run.rs`, and graceful `SIGINT`/`SIGTERM` shutdown cancelling active runs cleanly without downgrading terminal `Ready`/`Failed`/`HandedOff` authority.

## Deployment Topology
- Ships `v0.3.2` both as a standalone Rust binary/crate (`cargo build --release --locked`, `aarch64-apple-darwin` release asset `pincher` + `pincher-v0.3.2-darwin-arm64.sha256`) and as a version-pinned, SHA-256-verified executable embedded inside Darkmatter (`internal/bundle/`), with repository governance entrypoints and managed Dockerfile pinned to released Decapod `v0.185.0`.

## Data and Contracts
- `pincher.host.v1` JSONL/SSE envelopes (`src/host_contract.rs`), `pincher.governed-run` v1.0.0 engine (`src/governed_run.rs`), `decapod.adapter-envelopes.v1` codecs & compatibility matrix (`src/adapter_envelopes.rs`), 11 shared host fixtures (`fixtures/host_contract_v1/`), 7 versioned Decapod control-plane envelope fixture suites (`fixtures/decapod_envelopes_v0_180_4/`), and 0600 user-scoped `~/.config/pincher/provider.json`.

## Delivery Plan
- Preserve native-embedded and process-CLI/RPC adapter parity while tracking upstream `decapod#2214` library seam additions seamlessly.

## Risks and Mitigations
- **Secret leakage:** Mitigated by `SecretString`, `redact_secrets`, child-process env scrubbing, and stdin-only bearer tokens.
- **Unbounded loops or runaway commands:** Mitigated by `max_turns` cap, command timeout/output caps, and cooperative cancellation.
- **Silent hosted-to-local misrouting (#32):** Mitigated by strict `toml::Table` parsing in `classify_repo_config_toml` and pre-mutation `verify_effective_backend_parity` (`src/kernel_adapter.rs`, `src/runtime.rs`) across initialization, governed intent admission, linked git worktrees, and resumed sessions, failing closed on hosted/local mismatches or malformed/conflicting backend declarations without mutating `.decapod/config.toml`.
- **Stale-base or out-of-scope governed mutations (#31):** Mitigated by pre-admission `validate_and_canonicalize_path_scope` and `verify_expected_base_matches`, scoped task/worktree creation (`create_and_claim_task_with_scope`, `ensure_isolated_worktree_with_scope`), post-admission `verify_admitted_boundary` readback before inference across both `NativeDecapodAdapter` and `ProcessDecapodAdapter`, resume-time boundary re-verification, and per-write `path_within_scope` confinement (`SCOPE_ESCAPE`).
- **Duplicate or stale observation publication replay (#33):** Mitigated by `reconcile_observation_publication_receipt`, `reconcile_context_renewal`, `PincherRuntime::record_independent_assessment`, and `PersistedLoopState::last_known_head_sha` (`src/host_contract.rs`, `src/runtime.rs`), checking commit staleness and complete coverage before `SkipAlreadyVerified`, bounding `PublishedUnverified` readback retries, persisting `IndependentAssessment` records (including silent abstentions without free-form limitations) on `RunDetail::assessments` with strict identity/supersession checks and `grants_readiness = false`, preventing `qualify_progress_delta` from fabricating `NewVerifiedFact`, and rejecting external worktree HEAD drift (`STALE_CONTEXT_REJECTED`) on both `resume_run(..., None)` and `resume_run(..., Some(msg))`.
- **Comparison context drift or partial-summary overclaiming (#30):** Mitigated by snapshotting immutable `ComparisonContext` (`pair_fingerprint`) on read-only runs, rejecting mutating comparison attempts (`COMPARISON_READ_ONLY_REQUIRED`) and `comparison_id` collisions across distinct `pair_fingerprint`s (`COMPARISON_ID_CONFLICT`), scoping `citation_id` with `pair_fingerprint`, refusing empty/whitespace `source_refs` and JSON `null` -> `Fresh` coercion, keeping side-bound citations anchored to originating `(side, repo_id, revision)`, and clamping verdict completeness whenever either side is stale, unavailable, unsupported, or crosses bounded prompt summary limits (`MAX_COMPARISON_SOURCE_REFS_SUMMARY` / `MAX_COMPARISON_ORIENTATION_CHARS`).
- **Duplicate todo creation or silent SQLite fallback when binding external todo IDs (#37):** Mitigated by pre-run `validate_decapod_todo_id` and `GovernanceKernel::verify_existing_task` checks before creating a run or emitting events, enforcing `verify_effective_backend_parity` before any local SQLite lookup on `NativeDecapodAdapter`, surfacing preserved `operation_id` diagnostics (`503 Service Unavailable`, `TODO_BACKEND_UNAVAILABLE`) on unreachable remote backends via `ProcessDecapodAdapter`, rejecting closed (`TODO_NOT_OPEN`) or peer-claimed (`TODO_ALREADY_CLAIMED`) tasks fail-closed with `409 Conflict`, and requiring `worktree_path.is_some()` in addition to `todo_id.is_some()` before allowing mode transitions from `RequestMode::ReadOnly`.
- **Stale SDLC orientation, fabricated Inquisition readiness, cross-repo authority widening, or bloated handoff transcripts (#40):** Mitigated by hydrating read-only `InquisitionContextCapsule` (`src/host_contract.rs`, `src/adapter_envelopes.rs`, `src/decapod/{native,process}.rs`, `src/runtime.rs`) with `deserialize_non_readiness_flag` rejecting `grants_readiness = true` fail-closed at every boundary, reconciling every observation against live `(repo_id, commit_sha, hash_alg)` and TTL via `verify_sdlc_freshness` and `reconcile_context_renewal_with_sdlc` (tagging stale/unlinked observations `[STALE / ORIENTATION ONLY]`), evaluating optional `CrossRepoPrecondition`s fail-closed before inference (`evaluate_cross_repo_preconditions`, preserving intra-request `Conflict`, `Abstained`, and `CROSS_REPO_AUTHORITY_SPOOFING_DENIED` while keeping `CustodyBinding` strictly single-repository), and emitting `< 256 KiB` SHA-256-digested `HandoffEnvelopeV2` (`decapod.handoff-envelope.v2`) packets on `Blocked`/`Failed`/`Interrupted` runs that reject embedded raw chat transcript keys (`TRANSCRIPT_BLOAT_DENIED`).
- **Floating-point metering drift, silent zero-coercion on missing telemetry, unauthorized tool egress, or worktree policy tampering (#42):** Mitigated by `ResourceMeterAccumulator` / `ResourceMeterReceipt` (`src/governed_run.rs`, `src/provider.rs`, `src/runtime.rs`) using strictly checked `u64`/`u128` integer counters (`MeteredValue::{Observed, Incomplete, Unobserved, Overflow}`) and `ExactMicroCost` anchored to `CustodyBinding` + `(commit_sha, branch, git_exact_tag)` with optional local `ResourceBudgetCap` escalation (`EscalateHumanDecision` / `HaltBlocked`), combined with `ToolExecutionGuard::from_repo(repo_root)` (`src/tools.rs`, `src/runtime.rs`) loading `[data_governance]` strictly from the accepted repository root (never the untrusted worktree) to enforce deny-by-default egress allowlists (hosts, safe subdomain wildcards, exact IPv4/IPv6 CIDRs, schemes, userinfo-spoofing & opaque shell-variable denial) and deterministic linear-time PII/PCI(Luhn)/PHI/secret input/output guards emitting secret-free `ToolGuardAuditReceipt`s for every decision.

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

- Core modules (10): `adapter_envelopes`, `governed_run`, `host_contract`, `kernel_adapter`, `lib`, `main`, `provider`, `runtime`, `server`, `tools`
- Plugin/extension modules (0): none detected
- Build manifests (1): `Cargo.toml`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `2151a9809ae1feec3c1d44500bc20f765edd6c3b8d5878f90375c63a016d9a40`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (28 files), `tests/` (17 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
