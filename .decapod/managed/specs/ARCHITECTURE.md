# Architecture

## Direction
Pincher (`v0.3.1`, Rust edition 2024, `unsafe_code = "forbid"`) is a single-crate runtime library and executable compiling `decapod_kernel` (crates.io `decapod = "=0.180.4"`, `default-features = false`) directly in-process while qualifying `ProcessDecapodAdapter` against the exact same separately installed `decapod v0.180.4` binary for strict CLI/RPC transport parity (`#18`) and independent Local/Cloud decision consumption + autonomous Decapod recovery (`#19`) with zero fallback to native.

## Current Facts
- Compiles `decapod_kernel` `v0.180.4` natively via Cargo without requiring an external `decapod` executable on `PATH`, and dispatches supervised `DECAPOD_VALIDATE_WORKER=1` / `__project-check-worker` invocations in `src/main.rs` directly to `decapod_kernel::run()` for multi-actor validation isolation without process-global env mutation.
- `ProcessDecapodAdapter` (`src/kernel_adapter.rs`) negotiates external `decapod capabilities --format json` (`>= 0.180.0` and required RPC capability set), serializes pinned `decapod_kernel::core::rpc` typed request structs over `decapod rpc --stdin` (`TodoAddParams`, `TodoClaimParams`, `WorkspaceEnsureParams`, `WorkspaceStatusParams`, `ContextResolveParams`, `SpecsRefreshParams`), records checkpoints via `decapod govern artifacts checkpoint` with `Decapod-Checkpoint` trailers, validates custody via `decapod todo get` + `workspace.status` without native fallback, and persists canonical `ValidationReceipt` from verified zero-failure `decapod validate --format json` `ValidationReport` outputs.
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
2. **Custody & Isolation (`GovernedChange`):** Initializes Local `.decapod/` if authorized (surfacing all store/governance errors truthfully), creates & exclusively claims a Decapod todo, and ensures an isolated Git worktree branch via `decapod_kernel::core::{todo, workspace}`.
3. **Bounded Context, Selection Orientation & Streaming Inference:** Resolves Decapod context + repo inventory, appends any `SelectionContext` (`selection.context.v1`) explicitly marked as read-only orientation (never authorization), and calls `OpenAiCompatibleProvider`.
4. **Mediated Writes, Policy Receipt Consumption & Decisions (`#19`, `#2294`):** Local path confinement runs as defense-in-depth; `write_file` and `edit_file` execute through Decapod's authoritative 3-step mediated write pipeline (`execute_mediated_workspace_write` in native mode / `decapod action write --from-file` in process mode), persisting `KernelExecutionWitness` and `ActionEffectReceipt` without raw-write fallback. `request_human_decision`, action admission, and irreducible validation gates (`extract_irreducible_gate` in `src/runtime.rs` for `ACCEPTED_REPOSITORY_CONTRACT_CHANGED`, `NEEDS_PLAN_APPROVAL`, `CLOUD_APPROVAL_REQUIRED`, `POLICY_TRANSITION_REQUIRED`) emit rich typed `PendingDecision` objects (never `DECAPOD_AGENT_ID=operator` instructions or manual Ed25519 keygen) and pause cleanly in `AwaitingApproval`. For `cloud_portal` contract transitions, `build_cloud_portal_consent_url` builds Propodus Portal deep links (`<portal_url>/?governance_request=<id>&project_id=<encoded_slug>` matching `propodus/portal/app/admin/admin.js`); for `local` contract transitions, Pincher surfaces `local_webauthn` guidance pointing to `decapod govern policy request`. `PincherRuntime::apply_decision_with_options`, `apply_handoff`, and `pause_run` enforce idempotent `request_id` replay, 409 conflict detection, expiry, exact `subject_rev`/repo/run binding, independent Cloud verification (`GovernanceKernel::verify_cloud_decision`), fail-closed rejection of bare unverified approvals (`CLOUD_AUTHORITY_UNVERIFIED` / `LOCAL_AUTHORITY_RECEIPT_REQUIRED`), and canonical execution + readback (`GovernanceKernel::consume_decision_and_execute`) across both `NativeDecapodAdapter` and `ProcessDecapodAdapter`. For `repository_contract_transition` / `repo.pr-readiness.v1` gates, `consume_policy_transition_receipt` (`build_policy_consume_args` + `execute_policy_consume_cli` in `src/kernel_adapter.rs`) invokes `decapod govern policy consume` under the basic-trust agent identity (`--receipt` for Ed25519 v1 / WebAuthn v2 envelopes, or `--cloud-decision-id` / `--cloud-lookup` for verified Cloud decisions, returning `PolicyConsumeOutcome`) BEFORE calling `checkpoint_and_validate`.
5. **Exact-Candidate Validation, Autonomous Recovery & Canonical Receipts (`#19`):** `validate_and_commit` stages authored material (including governance-only updates like plan approvals so `.decapod/governance.json` is cleanly checkpointed and committed), refreshes living-spec manifests (`specs.refresh`) when specs changed, records a Decapod checkpoint with `Decapod-Checkpoint` trailer (in-process for native, `decapod govern artifacts checkpoint` for process), commits in the isolated worktree, and runs Decapod validation with ZERO failure filtering. When validation reports an ordinary agent-recoverable blocker (`detect_recoverable_blocker`: `OUT_OF_SYNC_SPECS`, `SPECS_OUT_OF_SYNC`, `STALE_SPECS_FINGERPRINT`, `SESSION_REQUIRED`/`MISSING`/`EXPIRED`, `EXECUTION_CUSTODY_STALE`, `VALIDATION_HISTORY_TASK_STALE`, `LEASE_EXPIRED`), Pincher runs `GovernanceKernel::recover_ordinary_blocker` (bounded 1-retry execution of `specs.refresh`, basic-trust `session.acquire`, or `todo.renew_lease` across both native and process transports without human CLI handoffs) before re-validating. Canonical `ValidationReceipt` integrity (`validate_integrity()`) and `receipt_hash` are built from verified zero-failure `ValidationReport` outputs and persisted in `.decapod/governance.json` across both native and process transports; unsupported profiles (`READINESS_PROFILE_REQUIRED` / `READINESS_BLOCKED`), unapproved plans, and failed checks remain honestly classified (`Blocked` / `Failed` / `Incomplete`) with `kernel_receipt_sha256: None`.
6. **Independent Authority Reconciliation & Recovery:** `reconcile_run_authority` independently re-reads live Git HEAD, tree SHA, dirty source files, accepted base SHA, live task lease custody (`todo::capture_execution_custody`), and cryptographic `ValidationReceipt` integrity from `.decapod/governance.json`, rejecting missing, forged, tampered, foreign, stale, historical, wrong-base, or expired-custody claims on load/restart and feeding `GET /v1/inbox`.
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
- Ships both as a standalone Rust binary/crate and as a version-pinned, SHA-256-verified executable embedded inside Darkmatter (`internal/bundle/`).

## Data and Contracts
- `pincher.host.v1` JSONL/SSE envelopes (`src/host_contract.rs`), `pincher.governed-run` v1.0.0 engine (`src/governed_run.rs`), 11 shared fixtures (`fixtures/host_contract_v1/`), and 0600 user-scoped `~/.config/pincher/provider.json`.

## Delivery Plan
- Preserve native-embedded and process-CLI/RPC adapter parity while tracking upstream `decapod#2214` library seam additions seamlessly.

## Risks and Mitigations
- **Secret leakage:** Mitigated by `SecretString`, `redact_secrets`, child-process env scrubbing, and stdin-only bearer tokens.
- **Unbounded loops or runaway commands:** Mitigated by `max_turns` cap, command timeout/output caps, and cooperative cancellation.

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

- Core modules (9): `governed_run`, `host_contract`, `kernel_adapter`, `lib`, `main`, `provider`, `runtime`, `server`, `tools`
- Plugin/extension modules (0): none detected
- Build manifests (1): `Cargo.toml`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `33f26476af56c6808b639cacdf68c0261d20796f3fb2d8e0f4ab339740063c0e`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (27 files), `tests/` (7 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
