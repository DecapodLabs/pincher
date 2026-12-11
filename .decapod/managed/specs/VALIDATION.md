# Validation

## Proof Surfaces
1. `cargo fmt --check` — formatting gate.
2. `cargo clippy --all-targets -- -D warnings` — zero warnings with `unsafe_code = "forbid"`.
3. `cargo test` — 31/31 tests across `src/governed_run.rs`, `tests/governed_run_contract.rs` (19 contract tests), and `tests/runtime_mvp.rs` (11 end-to-end tests covering zero-`decapod`-on-`PATH` native execution, SSE streaming + secret redaction, native/process parity, confined tool denials, failed validation -> correction -> pass, human decision pause/approve/resume, cancellation -> restart -> safe resume, and authenticated HTTP/SSE `pincher serve`).
4. `decapod validate` — repository governance, living specs, and `repo.pr-readiness.v1` profile check.

## Promotion Gates
- All configured `[[proof.commands]]` (`cargo-clippy`, `cargo-fmt`, `cargo-test`) and `decapod validate` pass on the exact candidate commit before PR creation or merge.

## Regression Guardrails
- Secret redaction tests verify zero leakage of API keys or session tokens in `Debug`, `HostEvent`, HTTP responses, and error messages.
- Negative confinement tests prove path traversal, symlink escape, `.decapod/` mutation, and destructive commands are denied before side effects.
- Shared `fixtures/host_contract_v1/` files verify producer/consumer schema stability with Amnion.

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
- Integration test targets (8): `tests/adapter_envelope_conformance.rs`, `tests/authority_parity.rs`, `tests/decision_recovery.rs`, `tests/governed_run_contract.rs`, `tests/provider_and_init.rs`, `tests/resume_cancel_retry_idempotency.rs`, `tests/runtime_mvp.rs`, `tests/session_native_autonomy.rs`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `cce86ae623df89a30b96b96cba9b2a35376a55c5b5b59769624a552e526a4861`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (25 files), `tests/` (8 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
