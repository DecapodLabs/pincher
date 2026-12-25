# Operations

## Build, Packaging & Runtime Model
- Pincher `v0.6.0` builds reproducibly from a clean detached worktree with `cargo build --release --locked` on `aarch64-apple-darwin` and packages cleanly with `cargo package --locked`, embedding `decapod_kernel` (crates.io `decapod = "=0.201.2"`, `default-features = false`) so no external `decapod` executable is required on `PATH`, while qualifying `--transport process` end-to-end against external `decapod` binaries (including Layer A monotonic contract adjudication, Layer B dual-root local verification, and `govern plan review-spec`). Tagged releases (`v*`) and manual `workflow_dispatch` runs publish the locked crate to crates.io via `.github/workflows/publish-crates.yml` (`permissions: contents: read`, `CARGO_REGISTRY_TOKEN`, `cargo publish --locked`), verified by permanent release-liveness regression tests in `tests/release_liveness_54.rs`. Note: `.github/workflows/` currently contains only `decapod-validate.yml` and `publish-crates.yml` (crates.io only; no automated GitHub Release binary tarball workflow on tag push).
- Runs strictly as a foreground CLI command or host-managed loopback server (`pincher serve`), cancelling active runs cleanly on `SIGINT`/`SIGTERM` with zero orphaned child processes.
- CI validation (`.github/workflows/decapod-validate.yml`) parses the exact `<!-- decapod-release: X.Y.Z -->` pin from `AGENTS.md`, fetches the matching `decapod-x86_64-unknown-linux-gnu.tar.xz` and `.sha256` from `DecapodLabs/decapod` GitHub Releases, verifies checksum integrity via `sha256sum -c` and version parity via `decapod system version`, and runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, and `decapod validate --refresh-specs`.

## Service Level Objectives
- Prompt admission and local Decapod custody checks complete locally in-process; model requests enforce explicit HTTP timeouts and cooperative cancellation; tool commands enforce bounded timeouts and output caps.

## Monitoring
- `pincher probe --repo <path> [--transport native|process] [--expected-kernel-range <semver>]` (`src/main.rs`, `ControlPlaneProbeReport` in `src/decapod/control_plane.rs`) performs strictly read-only repository discovery (`discover_project_library`) and compatibility negotiation (`negotiate_library_compatibility` / `interop.manifest`), emitting JSON `AdapterProvenance` (`transport`, `pincher_version`, `decapod_kernel_version`, `interop_profile_version`, `provider_kind`) and exiting non-zero on incompatible kernel ranges without mutating the repository.
- `GET /v1/health` reports runtime version, embedded Decapod kernel version, protocol (`pincher.host.v1`), active transport (`native-library` | `process-cli-rpc`), and non-secret provider readiness.
- Structured `pincher.host.v1` SSE/JSONL events track every state transition, denied action, validation check, and proof receipt.
- Bounded local-first session observation (`src/session_observation.rs`, `GET /v1/observations`) operates purely on demand with ZERO background polling loops, timers, daemons, or databases; persists bounded state atomically under `RunEventStore::session_observation_state_path` (`~/.cache/pincher/session_observations/`), tracks explicit `BackpressureAccounting` (`dropped_events`, `out_of_order_events`, `late_events`, `gap_events_missing`) and `SequenceGap`s, emits bounded (`<= 256 KiB`) `decapod.observation-ingest.v1` envelopes, and keeps OTLP export opt-in with zero network egress in local-only default.

## Incident Response
- On interruption, crash, or host restart, `pincher resume` (`PincherRuntime::resume_run_with_options`) and `GovernedRunEngine::resume_with_reconciler` reconcile `~/.cache/pincher/runs/` observations against canonical Decapod state, worktree refs, and live task lease generation (`PersistedLoopState::bound_lease_generation` vs `GovernanceKernel::current_task_lease_generation`) before continuing execution, deduplicating already-completed mutating tool calls (`completed_tool_calls`) and reusing committed `ProviderProposal` evidence so retries and restarts do not duplicate authorized side effects. If a competing session displaced task ownership or advanced the lease generation, resume fails closed (`COMPETING_SESSION_CONFLICT`, HTTP `409`, `AutonomousOutcomeState::Uncertain`).
- Genuine external permission denials (`is_external_permission_blocker`) halt immediately in `AutonomousOutcomeState::ExternalBlocked` (`no_progress: true`) with zero retries; ordinary check failures and `ACCEPTED_BASE_VERIFIER_FAILED` remain `Active` in `AutonomousOutcomeState::AutonomousRemediation` with automatic `specs.refresh` before follow-up repair commits.
- If a provider endpoint fails transiently (`RateLimited`, `Timeout`, `Unavailable`, `StreamIncomplete`), bounded `RetryPolicy` budgets by `WorkClass` (`MAX_BOUNDED_RETRY_ATTEMPTS = 8`) execute deterministic retries while preserving `original_failure` / `original_error` and remediation guidance. Permanent errors and `UncertainEffect` failures never auto-retry without authoritative reconciliation (`EffectReconciler`).
- Repeated failures crossing `PoisonPolicy` thresholds quarantine the run (`PoisonRecord`, `RUN_POISONED`) fail-closed until an operator inspects the preserved root cause and initiates a fresh work unit. Late cancellations racing terminal `Ready`, `Failed`, or `HandedOff` outcomes preserve terminal authority (`CancellationRaceOutcome::AlreadyTerminal`).
- Governed incident-remediation runs (`pincher.remediation-run.v1`, `src/delivery_remediation.rs`) hydrate Inquisition context and `inquisition.root_cause` attribution, escalate cleanly on `CauseUnknown` or budget exhaustion with zero-transcript `HandoffEnvelopeV2` packets, emit closed-loop `InstitutionalLessonProposal` + `RegressionTaskProposal` artifacts, and never self-approve rollbacks or completion. Tri-mode delivery execution defaults to `ObserveOnly` (`DELIVERY_EXECUTION_DISABLED`) and requires commit-anchored unexpired `decapod validate` proofs plus independent post-action readback before emitting `proof.verified`.
- Autonomous maintenance fleet waves (`pincher.maintenance-runner.v1`, `src/maintenance_fleet.rs`) bound concurrent worktrees, blast radius, retries, and exact resource budgets across CVE, flake, IaC-drift, and PQ-migration loops, automatically tripping circuit breakers on stale repository baselines or consecutive validation failures and emitting zero-transcript `HandoffEnvelopeV2` packets on every escalation. Local extension sidecars (`src/tools.rs`) execute inside ephemeral isolated `HOME` directories with strict wall-clock, output, memory, and WASM-fuel bounds.
- Concurrent disjoint read/write tool waves (`PincherRuntime::execute_turn_tool_calls`, bounded by `MAX_CONCURRENT_TOOL_CALLS = 8`) dispatch independently admitted disjoint reads and writes concurrently while synchronizing each repository's shared `.decapod/data` SQLite `admit -> execute -> reconcile` critical section (`with_mediated_store_lock` in `src/kernel_adapter.rs`, with zero blind retry of mediated writes) so concurrent waves never strand orphaned `SECURITY_UNRECONCILED_EXECUTION` claims, and while serializing overlapping path scopes, duplicate `tool_call_id`s, and shared-workspace commands. On lost acknowledgments, timeouts, or partial outputs, operators or resuming sessions reconcile actual on-disk/Decapod state via `PincherRuntime::reconcile_uncertain_tool_effect` and offline event replay via `PincherRuntime::reconstruct_tool_state` (requiring zero prior session credentials or raw chat transcripts) before authorizing any fresh retry attempt.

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

- Operational/deployment/workflow surfaces (2): `.github/workflows/decapod-validate.yml`, `.github/workflows/publish-crates.yml`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `e92c99897d72d09d776cb49241b263077b3dc1cfd3362d643f82145db55e9af6`
- Significant implementation surfaces: `.github/` (2 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (33 files), `tests/` (26 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
