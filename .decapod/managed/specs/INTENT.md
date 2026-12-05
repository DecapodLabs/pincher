# Intent

## Project Purpose
Pincher (`v0.2.0`) is the intrinsically governed Rust agent runtime bridging human intent (from Amnion or Darkmatter) and model providers (NVIDIA NIM, OpenAI, OpenRouter, or custom OpenAI-compatible endpoints) with the Decapod governance kernel compiled directly into the binary.

## Product Outcome & Users
- **Primary users:** Engineers invoking Pincher directly via CLI (`pincher run`, `resume`, `decide`, `cancel`, `serve`) or indirectly through Amnion and Darkmatter's unified local experience.
- **Intrinsic governance:** Neither the human nor the model needs to manually orchestrate Decapod CLI commands. Prompt admission, session/task custody, isolated worktree creation, bounded context resolution, confined action admission/reconciliation, validation, autonomous repair, and completion evidence occur automatically inside Pincher's execution loop through the embedded `decapod_kernel` Rust crate (with a process CLI/RPC adapter preserved for interoperability and parity testing).

## Scope
- Compiled-in `decapod_kernel` (`v0.174.3`) native adapter and `ProcessDecapodAdapter` parity adapter (`src/kernel_adapter.rs`).
- Real OpenAI-compatible SSE streaming + tool-calling provider with strict `SecretString` redaction (`src/provider.rs`).
- Confined worktree tool/patch/command executor and autonomous multi-turn execution/repair/recovery loop (`src/tools.rs`, `src/runtime.rs`).
- Canonical versioned `pincher.host.v1` event/state contract and 11 shared compatibility fixtures (`src/host_contract.rs`, `fixtures/host_contract_v1/`).
- Authenticated loopback HTTP + SSE runtime server (`src/server.rs`, `pincher serve`) and CLI (`src/main.rs`), alongside preserved `governed_run.rs` v1 state machine contracts.

## Constraints
- Zero `unsafe` code (`unsafe_code = "forbid"`), zero Clippy warnings, zero secret leakage across logs/events/errors/snapshots/child commands.
- Never mutates `main`/`master` or machine-owned `.decapod/` state directly; all edits execute inside isolated Decapod worktrees.
- Persisted JSONL run logs (`~/.cache/pincher/runs/`) are non-authoritative runtime observations only, always reconciled against canonical Decapod state.

## Non-Goals (Falsifiable)
| Non-goal | How to falsify |
|---|---|
| Creating a second governance policy engine or database | Pincher marks a run `Ready` without Decapod validation/proof readback or writes `.decapod/` state directly |
| Allowing unmediated model-to-shell or path-escape execution | Any `write_file`/`edit_file`/`run_command` executes outside the isolated worktree or bypasses `action_admit` |
| Exposing API keys or session secrets | Any secret appears in `HostEvent`, `RunDetail`, HTTP responses, `Debug` output, or child command environments |

## Acceptance Criteria
- [x] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` (31/31) pass cleanly.
- [x] Native embedded Decapod path runs end-to-end with zero external `decapod` binary on `PATH`.
- [x] Real provider SSE streaming, denied action handling, failed validation -> correction, interruption -> safe continuation, and authenticated `pincher serve` pass integration tests.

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

- Tracked significant codebase files: 31 across `.github/` (1), `Cargo.lock/` (1), `Cargo.toml/` (1), `README.md/` (1), `examples/` (1), `src/` (24), `tests/` (2)
- Core modules: 9 | Workflows: 1 | Integration targets: 2
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `78dd054b60db5425c3b401b0da389c858c2c032b374d2c7e36c613d6f90b36eb`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (2 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
