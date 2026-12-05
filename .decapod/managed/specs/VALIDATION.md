# Validation

## Proof Surfaces
1. `cargo fmt --check` — formatting gate.
2. `cargo clippy --all-targets -- -D warnings` — zero warnings with `unsafe_code = "forbid"` and `unused_qualifications = "deny"`.
3. `cargo test` — 37/37 tests across:
   - `src/governed_run.rs` (1 unit test),
   - `tests/governed_run_contract.rs` (19 contract tests),
   - `tests/runtime_mvp.rs` (11 runtime/HTTP/SSE tests),
   - `tests/native_decapod_control_plane_12.rs` (6 conformance tests covering `#12`: binary-free E2E governed lifecycle with real failed check -> repair -> fresh candidate-bound `repository_local_readiness` proof -> `RunOutcome::Ready`; negative controls for denied custody, stale evidence, competing claim, incompatible kernel version, cooperative cancellation, unqualified RPC op, and cold resume; Native vs. Process CLI/RPC parity; and separately compiled `CARGO_BIN_EXE_pincher` binary `probe` smoke test with `PATH` stripped of any `decapod` executable).
4. `decapod validate` — repository governance, living specs, and `repo.pr-readiness.v1` profile check.

## Promotion Gates
- All configured `[[proof.commands]]` (`cargo-clippy`, `cargo-fmt`, `cargo-test`) and `decapod validate` pass on the exact candidate commit before PR creation or merge.

## Regression Guardrails
- Binary-free conformance tests strip `decapod` from `PATH` (`command -v decapod` fails) and prove both `GovernedRunEngine<NativeDecapodControlPlane, ...>` and the compiled `pincher` binary execute end-to-end without any external `decapod` binary.
- Explicit provenance distinguishes `DecapodTransport::NativeLibrary` vs. `DecapodTransport::ProcessCli` and `ProviderEvidenceKind::DeterministicFixture` vs. `ProviderEvidenceKind::RealProvider`, with zero third-party vendor adoption claims.
- Secret redaction tests verify zero leakage of API keys or session tokens in `Debug`, `HostEvent`, `RunEvent`, HTTP responses, and error messages.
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
- Integration test targets (3): `tests/governed_run_contract.rs`, `tests/native_decapod_control_plane_12.rs`, `tests/runtime_mvp.rs`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `7f2119c189b2f0f1e21d358b1bf9b90a0ba1937b6aebf130b7659f2bd65401db`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (27 files), `tests/` (3 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
