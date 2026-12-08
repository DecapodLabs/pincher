# Operations

## Build, Packaging & Runtime Model
- Pincher `v0.3.1` builds reproducibly from a clean `git archive` with `cargo build --release --locked` on `aarch64-apple-darwin`, embedding `decapod_kernel` (crates.io `decapod = "=0.180.4"`, `default-features = false`) so no external `decapod` executable is required on `PATH`, while shipping SHA-256 verified release assets (`pincher`, `pincher-v0.3.1-darwin-arm64.sha256`) qualified against external `decapod v0.180.4` in `--transport process` mode.
- Runs strictly as a foreground CLI command or host-managed loopback server (`pincher serve`), cancelling active runs cleanly on `SIGINT`/`SIGTERM` with zero orphaned child processes.

## Service Level Objectives
- Prompt admission and local Decapod custody checks complete locally in-process; model requests enforce explicit HTTP timeouts and cooperative cancellation; tool commands enforce bounded timeouts and output caps.

## Monitoring
- `GET /v1/health` reports runtime version, embedded Decapod kernel version, protocol (`pincher.host.v1`), active transport (`native-library` | `process-cli-rpc`), and non-secret provider readiness.
- Structured `pincher.host.v1` SSE/JSONL events track every state transition, denied action, validation check, and proof receipt.

## Incident Response
- On interruption, crash, or host restart, `pincher resume` reconciles `~/.cache/pincher/runs/` observations against canonical Decapod state and worktree refs before continuing execution.
- If a provider endpoint fails or rate-limits, typed failure events preserve custody so the user can reconfigure provider settings or resume safely.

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

- Repository signal fingerprint: `9acda60da08e67c9ad75dba41c1cce7ec12da241c22ab39f1307e15182fdd600`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (5 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
