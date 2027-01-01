# Validation

## Publication orientation

Exercise the process publication adapter with a recording controller. Reject denied, missing and mismatched orientation responses before any publication request. Verify the successful read precedes a single publication request for the same actor and checkout.

## Reviewed Studio publication

The publication regressions in `src/server/publication.rs` round-trip real kernel-encoded fixture receipts with and without prior validation. They compare exact document bytes during the operation and after success and refusal. Negative cases cover changed policy, unrelated epochs, extra receipt fields, stale identity and concurrent replacement.

## Proof Surfaces
1. `cargo fmt --check` — formatting gate.
2. `cargo clippy --all-targets -- -D warnings` — zero warnings with `unsafe_code = "forbid"`.
3. `cargo test` — full unit and integration suite across `src/`, `tests/governed_run_contract.rs`, `tests/runtime_mvp.rs`, `tests/authority_parity.rs`, `tests/provider_and_init.rs`, `tests/decision_recovery.rs`, `tests/resume_cancel_retry_idempotency.rs`, `tests/adapter_envelope_conformance.rs`, `tests/session_native_autonomy.rs`, `tests/native_decapod_control_plane_12.rs` (binary-free E2E governed lifecycle with `PATH` stripped of `decapod`, negative controls, `#2273` kernel-operation sequence & boundary checks, Native-vs-Process `DecapodControlPlane` parity, and compiled `pincher probe` binary smoke tests), `tests/evidence_progress_renewal_33.rs` (including `v0.193.0` capability negotiation, duplicate observation idempotency, workspace-retirement fail-closed resume, and backward-compatible unknown-event fixtures), `tests/inquisition_handoff_40.rs`, `tests/metering_and_data_guards_42.rs`, `tests/delivery_remediation_sidecar_41.rs` (tri-mode delivery, non-shell confined executors with readback, incident remediation over `GovernedRunEngine`, and real scrubbed stdio JSON-RPC + WASM Component extension sidecars), `tests/maintenance_fleet_43.rs` (CVE, flaky-test, IaC-drift & PQ-migration loops, circuit breakers, simulation gates, and zero-transcript handoffs), `tests/formal_benchmark_44.rs` (CEGIS prover counterexample synthesis, timeout/unavailable honesty, guarded-file proof invalidation, and exact-integer multi-harness comparative benchmarking), and `tests/concurrent_tool_identity_48.rs` (disjoint concurrent read/write execution vs overlapping kernel-policy serialization, fault-injected reorder/loss/duplicate/pre-and-post-effect-cancellation/late-turn/stale-lease/replacement attribution with live-vs-reconstructed replay parity and synthetic canary redaction, bounded deferred discovery + post-discovery revocation + timeout/partial reconciliation + non-cached validation proofs, working-state check invalidation across staged/unstaged/unrelated/restored/requirement changes + cross-session resume + investigation/tool-count non-conflation, and real external `decapod` process-transport qualification), `tests/orchestration_routing_51.rs`, `tests/estate_routing_53.rs`, `tests/release_liveness_54.rs`, `tests/active_dispatch_target_58.rs` (identical-name/path repos with identical task titles, multi-agent single repo, changed model/harness with strict pin vs explicit failover, concurrent worktrees without guessed cwd, stale selection, tab switch & cancelled redirect draft preservation, cold-resume & interrupted-ack exactly-once replay, wrong-target negative controls, and displayed-binding vs independent `DispatchReceipt` verification), and `tests/session_observation_60.rs` (multi-harness normalization including externally launched harnesses with zero manual lifecycle commands, host restart and account-switch deduplication plus in-place usage corrections, unknown-vs-zero and estimated-vs-observed exact-integer metering, strict `BillingBasis` separation across bundled/metered/illustrative/unknown, out-of-order/late/duplicate/oversized/dropped ring backpressure and gap detection, unrelated repository/tenant isolation and cache invalidation, explicit consent gate, expiry, and immediate withdrawal receipts across restarts, opt-in GenAI OTel/OTLP source redaction, malformed/authority-injected span denial, denied/local-only destination refusal, consumer interoperability without double-counting, zero local network during local-only operation, existing Amnion/Darkmatter `/v1/observations` and `decapod.observation-ingest.v1` consumption, and bounded whole-process overhead benchmark), plus `src/cli_fmt.rs` unit tests and `tests/cli_human_surface.rs` (verifying curated `--help`, TTY/`NO_COLOR`-aware plain vs styled Celestial Atelier rendering, empty and populated `pincher runs` presentation, token-free `pincher serve` stderr readiness card, clean `pincher:` error diagnostics with secret redaction, and strict preservation of `--json` / JSONL / exit-code machine contracts).
4. `decapod validate` — repository governance, living specs, and `repo.pr-readiness.v1` profile check.

## Promotion Gates
- All configured `[[proof.commands]]` (`cargo-clippy`, `cargo-fmt`, `cargo-test`) and `decapod validate` pass on the exact candidate commit before PR creation or merge.

## Regression Guardrails
- Worker isolation uses real task leases and worktrees in separate processes with absent, conflicting and matching host identities. Missing workers and Unix files without execute permission must report both launch and project proof failures when isolation is required. Check the owner, lease generation, expiry, host identity, canonical receipt and publication state before and after each refusal. The matching actor authenticates only inside the disposable fixture and can inspect status in process with an absent or unconfigured worker. Each child must report one passing test.
- Secret redaction tests verify zero leakage of API keys or session tokens in `Debug`, `HostEvent`, HTTP responses, and error messages.
- Negative confinement tests prove path traversal, symlink escape, `.decapod/` mutation, and destructive commands are denied before side effects.
- Shared `fixtures/host_contract_v1/` files verify producer/consumer schema stability with Amnion.
- Binary-free subprocess tests (`tests/native_decapod_control_plane_12.rs`) strip `decapod` from `PATH` (verified via `command -v decapod`) and prove `NativeDecapodControlPlane` and `pincher probe --transport native` operate purely through compiled-in `decapod_kernel` (`=0.185.0`), while distinguishing `ProviderEvidenceKind::DeterministicFixture` from `RealProvider`.

## Evidence Artifacts
- Governed plan, falsifiable claims, spec reviews, checkpoints, and proof references live in `.decapod/governance.json` and `.decapod/managed/.manifest.json`.

## Corrections during an active turn

`tests/runtime_mvp.rs` holds a scripted provider open and submits a correction and resume over authenticated HTTP. It checks rejection without events or dispatch receipts, explicit pause, same-key correction, replay without another inference, unchanged task custody and contiguous event sequences. A duplicate record then exercises the read-only recovery boundary. Unit tests in `src/runtime/run_writer.rs` check independent runtimes, unrelated runs, deferred interruption and stale worker cleanup. The same test resumes with an optional message, accepts a handoff and verifies that new messages and resumptions cannot change the retired run or start another inference.

## Existing task recovery

`tests/todo_id_binding_37.rs` exercises native lookup before sidecar initialization, then creates one task and rebinds it under the same principal on a new adapter. It rejects a second principal and verifies that the original task is still unique and no legacy database was created.

The native sidecar test checks the renewed authoring lease against the actual task generation. `tests/authority_parity.rs` checks process renewal and plan admission with a qualified external controller. Both regressions verify that draft contents, branch, worktree and revision remain intact.

`src/kernel_adapter.rs` tests the Decapod 0.208.0 sidecar projection with local and remote authority, stale expiry, missing generation and foreign-actor cases. `src/runtime/run_writer.rs` verifies refusal on a superseded or unavailable generation. External parity coverage compares the two claims on the same task and the live generation after reattachment.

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

- CI workflows (3): `.github/workflows/cascade-upgrade.yml`, `.github/workflows/decapod-validate.yml`, `.github/workflows/release.yml`
- Integration test targets (29): `tests/active_dispatch_target_58.rs`, `tests/adapter_envelope_conformance.rs`, `tests/authority_parity.rs`, `tests/bounded_governed_intent_31.rs`, `tests/cli_human_surface.rs`, `tests/comparison_turn_30.rs`, `tests/concurrent_tool_identity_48.rs`, `tests/decision_recovery.rs`, `tests/delivery_remediation_sidecar_41.rs`, `tests/estate_routing_53.rs`, `tests/evidence_integrity_audit.rs`, `tests/evidence_progress_renewal_33.rs`, `tests/formal_benchmark_44.rs`, `tests/governed_run_contract.rs`, `tests/harness_selection_88.rs`, `tests/hosted_config_and_observation_32_33.rs`, (+13 more)
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `5eb114f7a3598336fc31b9ff4ffaa5281eb79bb955ff6ddf19fb9baa68ab468b`
- Significant implementation surfaces: `.github/` (3 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `scripts/` (2 files), `src/` (36 files), `tests/` (29 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
