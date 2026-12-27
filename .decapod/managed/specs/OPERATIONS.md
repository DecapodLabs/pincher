# Operations

## Build, Packaging & Runtime Model
- Pincher `v0.6.0` builds reproducibly from a clean detached worktree with `cargo build --release --locked` on `aarch64-apple-darwin` and packages cleanly with `cargo package --locked`, embedding `decapod_kernel` (crates.io `decapod = "=0.203.0"`, `default-features = false`) so no external `decapod` executable is required on `PATH`, while qualifying `--transport process` end-to-end against external `decapod` binaries (including Layer A monotonic contract adjudication, Layer B dual-root local verification, and `govern plan review-spec`).
- Automated release cuts and cross-repo cascades are orchestrated by `.github/release.toml`, `.github/workflows/release.yml`, `.github/workflows/cascade-upgrade.yml`, and `scripts/cascade-upgrade-deps.py` (retiring bare `.github/workflows/publish-crates.yml`):
  - On `push` to `main` (and `workflow_dispatch`), `release-plz` runs `release-plz/action@v0.5` with `CASCADE_APP_* -> GH_APP_* -> github.token` auth fallback and `CARGO_REGISTRY_TOKEN` to maintain `CHANGELOG.md`, open/update `release-plz-*` PRs labeled `release`, publish crates.io releases, and create `vX.Y.Z` tags/GitHub Releases.
  - On `v*` tag pushes, `release: published` webhooks, `release-plz` release creation, or manual `workflow_dispatch` with `tag`, `release-assets` runs on `macos-15` (`timeout-minutes: 60`, serialized via tag-scoped job concurrency, caching compiled Rust dependencies via `Swatinem/rust-cache@v2` with `shared-key: "pincher-release-darwin-arm64"`), builds `cargo build --release --locked --bin pincher`, verifies `./target/release/pincher --version` and `version --json`, computes `pincher-v${VERSION}-darwin-arm64.sha256` with `shasum -a 256`, and uploads both assets via `gh release upload --clobber` (creating the release first if missing).
  - After `release-assets` uploads assets, `emit-release-cascade` mints an org GitHub App token (`CASCADE_APP_* -> GH_APP_*`, cleanly reporting `skipped_unconfigured` without failing the release when neither secret pair is set) and dispatches `upstream-release-published` (`decapodlabs.release_cascade.v1`) to `DecapodLabs/darkmatter` and `DecapodLabs/homebrew-tap`.
  - Upstream `DecapodLabs/decapod` upgrades are received by `.github/workflows/cascade-upgrade.yml` (`repository_dispatch: [upstream-release-published]`, `schedule: '17 */2 * * *'`, and `workflow_dispatch`), invoking `scripts/cascade-upgrade-deps.py` to independently verify `crates.io` + GitHub Release parity, update `Cargo.toml` + `Cargo.lock` (`cargo update -p decapod`), run `python3 -m unittest`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --locked`, maintain the single idempotent `cascade/deps-upgrade` PR, and attempt `gh pr merge --auto --squash`.
  - Release and cascade invariants are permanently verified locally via `tests/release_liveness_54.rs` (including verifying `.gitignore` does not ignore tracked `Cargo.lock`, which `release-plz` requires on `main`), `scripts/test_cascade_upgrade_deps.py`, and `.decapod/config.toml` `source_coverage` covering `.github/workflows/{decapod-validate,release,cascade-upgrade}.yml`.
- Runs strictly as a foreground CLI command or host-managed loopback server (`pincher serve`), registering its Unix `SIGTERM` signal handler before emitting the readiness banner (`src/main.rs`) and cancelling active runs cleanly on `SIGINT`/`SIGTERM` with zero orphaned child processes.
- CI validation (`.github/workflows/decapod-validate.yml`) runs step `classify_release` strictly from the immutable `CHANGE_BASE..CHANGE_HEAD` git diff (`release_only=true` ONLY when either: (a) `github.head_ref == 'cascade/deps-upgrade'` and the non-empty `git diff --raw --no-renames` contains strictly `100644 M` modifications in `{Cargo.toml, Cargo.lock}`, or (b) a PR branch starts with `release-plz-` or `release-please--`, or carries the `release` label, AND every changed file is strictly in `{Cargo.toml, Cargo.lock, CHANGELOG.md}`), runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` unconditionally on every PR and push, verifies `.decapod/` and agent entrypoint immutability vs `CHANGE_BASE` when `steps.classify_release.outputs.release_only == 'true'`, and otherwise parses the exact `<!-- decapod-release: X.Y.Z -->` pin from `AGENTS.md`, fetches and SHA-256-verifies the matching Linux release binary from `DecapodLabs/decapod`, and executes `decapod validate --refresh-specs` with true `CHANGE_EVENT: ${{ github.event_name }}` (never spoofing `CHANGE_EVENT=push` on `pull_request` events).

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
- Autonomous maintenance fleet waves (`pincher.maintenance-runner.v1`, `src/maintenance_fleet.rs`) bound concurrent worktrees, blast radius, retries, and exact resource budgets across CVE, flake, IaC-drift, and PQ-migration loops, automatically tripping circuit breakers on stale repository baselines or consecutive validation failures and emitting zero-transcript `HandoffEnvelopeV2` packets on every escalation. Local extension sidecars (`src/plugin_admission.rs`, `src/tools.rs`, `DeliveryActionCoordinator::execute_plugin_observation`, `PincherRuntime::invoke_admitted_plugin`) resolve exclusively from Decapod's authorized plugin manager directory outside the project repository and `.decapod/` sidecar, verify dual-Ed25519 Marketplace admission before startup across both `StdioJsonRpc` and `WasmComponent` carriers, execute stdio binaries from TOCTOU-free `0o500` snapshots inside ephemeral isolated `HOME` directories with `PATH` scrubbed and strict wall-clock, output, memory, cancellation, and WASM-fuel bounds, and return typed `RestoreRequired` / `IncompatibleTarget` / `UnsupportedCarrier` / `AdmissionDenied` / `AdmissionUnavailable` recovery diagnostics without interrupting unrelated local work when a plugin is unavailable or revoked.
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

- Operational/deployment/workflow surfaces (3): `.github/workflows/cascade-upgrade.yml`, `.github/workflows/decapod-validate.yml`, `.github/workflows/release.yml`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `ad9987c808153ace08c09f9470e8e6acc1376204ff095228a7c876955435e3a6`
- Significant implementation surfaces: `.github/` (3 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `scripts/` (2 files), `src/` (35 files), `tests/` (28 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
