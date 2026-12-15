# Validation

## Proof Surfaces
1. `cargo fmt --check` — formatting gate.
2. `cargo clippy --all-targets -- -D warnings` — zero warnings with `unsafe_code = "forbid"`.
3. `cargo test` — full unit and integration suite across `src/`, `tests/governed_run_contract.rs`, `tests/runtime_mvp.rs`, `tests/authority_parity.rs`, `tests/provider_and_init.rs`, `tests/decision_recovery.rs`, `tests/resume_cancel_retry_idempotency.rs`, `tests/adapter_envelope_conformance.rs`, `tests/session_native_autonomy.rs`, and `tests/native_decapod_control_plane_12.rs` (binary-free E2E governed lifecycle with `PATH` stripped of `decapod`, negative controls for denied custody / stale dirty & moved-HEAD evidence / competing claims / incompatible kernel version `=99.0.0` / cooperative cancellation / cold resume, `#2273` kernel-operation sequence & boundary checks, Native-vs-Process `DecapodControlPlane` parity against identical canonical `.decapod/` state, and compiled `pincher probe` binary smoke tests).
4. `decapod validate` — repository governance, living specs, and `repo.pr-readiness.v1` profile check.

## Promotion Gates
- All configured `[[proof.commands]]` (`cargo-clippy`, `cargo-fmt`, `cargo-test`) and `decapod validate` pass on the exact candidate commit before PR creation or merge.

## Regression Guardrails
- Secret redaction tests verify zero leakage of API keys or session tokens in `Debug`, `HostEvent`, HTTP responses, and error messages.
- Negative confinement tests prove path traversal, symlink escape, `.decapod/` mutation, and destructive commands are denied before side effects.
- Shared `fixtures/host_contract_v1/` files verify producer/consumer schema stability with Amnion.
- Binary-free subprocess tests (`tests/native_decapod_control_plane_12.rs`) strip `decapod` from `PATH` (verified via `command -v decapod`) and prove `NativeDecapodControlPlane` and `pincher probe --transport native` operate purely through compiled-in `decapod_kernel` (`=0.185.0`), while distinguishing `ProviderEvidenceKind::DeterministicFixture` from `RealProvider`.

## Evidence Artifacts
- Governed plan, falsifiable claims, spec reviews, checkpoints, and proof references live in `.decapod/governance.json` and `.decapod/managed/.manifest.json`.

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

- CI workflows (1): `.github/workflows/decapod-validate.yml`
- Integration test targets (17): `tests/adapter_envelope_conformance.rs`, `tests/authority_parity.rs`, `tests/bounded_governed_intent_31.rs`, `tests/comparison_turn_30.rs`, `tests/decision_recovery.rs`, `tests/evidence_integrity_audit.rs`, `tests/evidence_progress_renewal_33.rs`, `tests/governed_run_contract.rs`, `tests/hosted_config_and_observation_32_33.rs`, `tests/inquisition_handoff_40.rs`, `tests/metering_and_data_guards_42.rs`, `tests/native_decapod_control_plane_12.rs`, `tests/provider_and_init.rs`, `tests/resume_cancel_retry_idempotency.rs`, `tests/runtime_mvp.rs`, `tests/session_native_autonomy.rs`, (+1 more)
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `453d9ab4dba669e679e3b84f15f710340488b8023eaf751f4538deb9885af30c`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (28 files), `tests/` (17 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
