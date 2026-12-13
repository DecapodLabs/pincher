# Semantics

## State Machines
- **Governed Run Engine (`src/governed_run.rs`):** `Prepared -> ContextResolved -> [AwaitingApproval -> Blocked] | Executing -> Verifying -> Ready | Failed -> HandedOff`.
- **Runtime Host States (`HostRunState` in `src/host_contract.rs`):** `Prepared`, `ContextResolved`, `Executing`, `AwaitingApproval`, `Blocked`, `Verifying`, `Interrupted`, `Ready`, `Failed`, `HandedOff`.

## Invariants
- **Pre-Inference Governance Invariant:** Prompt admission, task custody, isolated worktree creation, and context resolution MUST succeed before any provider call.
- **Confinement Invariant:** Every mutating file/command action is confined to the isolated worktree and gated by admission policy before execution.
- **Authoritative Readiness Invariant:** `Ready` requires actual Decapod validation + proof evidence matching the exact current worktree `HEAD` SHA; runtime events alone never grant readiness.
- **Secret Isolation Invariant:** No provider API key or Decapod session secret ever enters `HostEvent`, `RunDetail`, HTTP responses, or child tool environments.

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

- State/schema/migration modules (2): `src/decapod/broker.rs`, `src/decapod/workunit.rs`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `789cc1b8d06e6eb23b608e74c911a9074ae65a7628a582905da99845a68c85c8`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (28 files), `tests/` (10 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
