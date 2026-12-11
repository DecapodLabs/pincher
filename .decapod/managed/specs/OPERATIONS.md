# Operations

## Build, Packaging & Runtime Model
- Pincher `v0.3.2` builds reproducibly from a clean detached worktree with `cargo build --release --locked` on `aarch64-apple-darwin`, embedding `decapod_kernel` (crates.io `decapod = "=0.185.0"`, `default-features = false`) so no external `decapod` executable is required on `PATH`, while qualifying `--transport process` end-to-end against external `decapod v0.185.0` (including Layer A monotonic contract adjudication, Layer B dual-root local verification, and `govern plan review-spec`).
- Runs strictly as a foreground CLI command or host-managed loopback server (`pincher serve`), cancelling active runs cleanly on `SIGINT`/`SIGTERM` with zero orphaned child processes.

## Service Level Objectives
- Prompt admission and local Decapod custody checks complete locally in-process; model requests enforce explicit HTTP timeouts and cooperative cancellation; tool commands enforce bounded timeouts and output caps.

## Monitoring
- `GET /v1/health` reports runtime version, embedded Decapod kernel version, protocol (`pincher.host.v1`), active transport (`native-library` | `process-cli-rpc`), and non-secret provider readiness.
- Structured `pincher.host.v1` SSE/JSONL events track every state transition, denied action, validation check, and proof receipt.

## Incident Response
- On interruption, crash, or host restart, `pincher resume` (`PincherRuntime::resume_run_with_options`) and `GovernedRunEngine::resume_with_reconciler` reconcile `~/.cache/pincher/runs/` observations against canonical Decapod state, worktree refs, and live task lease generation (`PersistedLoopState::bound_lease_generation` vs `GovernanceKernel::current_task_lease_generation`) before continuing execution, deduplicating already-completed mutating tool calls (`completed_tool_calls`) and reusing committed `ProviderProposal` evidence so retries and restarts do not duplicate authorized side effects. If a competing session displaced task ownership or advanced the lease generation, resume fails closed (`COMPETING_SESSION_CONFLICT`, HTTP `409`, `AutonomousOutcomeState::Uncertain`).
- Genuine external permission denials (`is_external_permission_blocker`) halt immediately in `AutonomousOutcomeState::ExternalBlocked` (`no_progress: true`) with zero retries; ordinary check failures and `ACCEPTED_BASE_VERIFIER_FAILED` remain `Active` in `AutonomousOutcomeState::AutonomousRemediation` with automatic `specs.refresh` before follow-up repair commits.
- If a provider endpoint fails transiently (`RateLimited`, `Timeout`, `Unavailable`, `StreamIncomplete`), bounded `RetryPolicy` budgets by `WorkClass` (`MAX_BOUNDED_RETRY_ATTEMPTS = 8`) execute deterministic retries while preserving `original_failure` / `original_error` and remediation guidance. Permanent errors and `UncertainEffect` failures never auto-retry without authoritative reconciliation (`EffectReconciler`).
- Repeated failures crossing `PoisonPolicy` thresholds quarantine the run (`PoisonRecord`, `RUN_POISONED`) fail-closed until an operator inspects the preserved root cause and initiates a fresh work unit. Late cancellations racing terminal `Ready`, `Failed`, or `HandedOff` outcomes preserve terminal authority (`CancellationRaceOutcome::AlreadyTerminal`).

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

- Operational/deployment/workflow surfaces (1): `.github/workflows/decapod-validate.yml`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `898823eb7b3988c01ea1a861dd26356cff2ebf9052ac33daf8776dc26ac70cf6`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (7 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
