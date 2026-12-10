# Validation

## Proof Surfaces
1. `cargo fmt --check` — formatting gate.
2. `cargo clippy --all-targets -- -D warnings` — zero warnings with `unsafe_code = "forbid"`.
3. `cargo test` — full unit and integration suite across `src/`, `tests/governed_run_contract.rs`, `tests/runtime_mvp.rs`, `tests/authority_parity.rs`, `tests/provider_and_init.rs`, `tests/decision_recovery.rs`, `tests/resume_cancel_retry_idempotency.rs`, and `tests/native_decapod_control_plane_12.rs` (binary-free E2E governed lifecycle with `PATH` stripped of `decapod`, negative controls for denied custody / stale dirty & moved-HEAD evidence / competing claims / incompatible kernel version `=99.0.0` / cooperative cancellation / cold resume, `#2273` kernel-operation sequence & boundary checks, Native-vs-Process `DecapodControlPlane` parity against identical canonical `.decapod/` state, and compiled `pincher probe` binary smoke tests).
4. `decapod validate` — repository governance, living specs, and `repo.pr-readiness.v1` profile check.

## Promotion Gates
- All configured `[[proof.commands]]` (`cargo-clippy`, `cargo-fmt`, `cargo-test`) and `decapod validate` pass on the exact candidate commit before PR creation or merge.

## Regression Guardrails
- Secret redaction tests verify zero leakage of API keys or session tokens in `Debug`, `HostEvent`, HTTP responses, and error messages.
- Negative confinement tests prove path traversal, symlink escape, `.decapod/` mutation, and destructive commands are denied before side effects.
- Shared `fixtures/host_contract_v1/` files verify producer/consumer schema stability with Amnion.
- Binary-free subprocess tests (`tests/native_decapod_control_plane_12.rs`) strip `decapod` from `PATH` (verified via `command -v decapod`) and prove `NativeDecapodControlPlane` and `pincher probe --transport native` operate purely through compiled-in `decapod_kernel` (`=0.180.4`), while distinguishing `ProviderEvidenceKind::DeterministicFixture` from `RealProvider`.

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
- Integration test targets (7): `tests/authority_parity.rs`, `tests/decision_recovery.rs`, `tests/governed_run_contract.rs`, `tests/native_decapod_control_plane_12.rs`, `tests/provider_and_init.rs`, `tests/resume_cancel_retry_idempotency.rs`, `tests/runtime_mvp.rs`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `33f26476af56c6808b639cacdf68c0261d20796f3fb2d8e0f4ab339740063c0e`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (27 files), `tests/` (7 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
