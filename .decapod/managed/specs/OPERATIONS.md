# Operations

## Build, Packaging & Runtime Model
- Pincher `v0.3.1` builds reproducibly from a clean `git archive` with `cargo build --release --locked` on `aarch64-apple-darwin`, embedding `decapod_kernel` (crates.io `decapod = "=0.180.4"`, `default-features = false`) so no external `decapod` executable is required on `PATH`, while shipping SHA-256 verified release assets (`pincher`, `pincher-v0.3.1-darwin-arm64.sha256`) qualified against external `decapod v0.180.4` in `--transport process` mode.
- Runs strictly as a foreground CLI command or host-managed loopback server (`pincher serve`), cancelling active runs cleanly on `SIGINT`/`SIGTERM` with zero orphaned child processes.

## Service Level Objectives
- Prompt admission and local Decapod custody checks complete locally in-process; model requests enforce explicit HTTP timeouts and cooperative cancellation; tool commands enforce bounded timeouts and output caps.

## Monitoring
- `pincher probe --repo <path> [--transport native|process] [--expected-kernel-range <semver>]` (`src/main.rs`, `ControlPlaneProbeReport` in `src/decapod/control_plane.rs`) performs strictly read-only repository discovery (`discover_project_library`) and compatibility negotiation (`negotiate_library_compatibility` / `interop.manifest`), emitting JSON `AdapterProvenance` (`transport`, `pincher_version`, `decapod_kernel_version`, `interop_profile_version`, `provider_kind`) and exiting non-zero on incompatible kernel ranges without mutating the repository.
- `GET /v1/health` reports runtime version, embedded Decapod kernel version, protocol (`pincher.host.v1`), active transport (`native-library` | `process-cli-rpc`), and non-secret provider readiness.
- Structured `pincher.host.v1` SSE/JSONL events track every state transition, denied action, validation check, and proof receipt.

## Incident Response
- On interruption, crash, or host restart, `pincher resume` (`PincherRuntime::resume_run_with_options`) and `GovernedRunEngine::resume_with_reconciler` reconcile `~/.cache/pincher/runs/` observations against canonical Decapod state and worktree refs before continuing execution, deduplicating already-completed mutating tool calls (`completed_tool_calls`) and reusing committed `ProviderProposal` evidence so retries and restarts do not duplicate authorized side effects.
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

- Repository signal fingerprint: `95428242c807efa758dcc502a2f4295e90e163a04a76deab9659f35317c49ff3`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (27 files), `tests/` (7 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
