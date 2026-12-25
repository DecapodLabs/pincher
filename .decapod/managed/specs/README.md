# Pincher Living Specifications

Pincher (`v0.2.0`) is the intrinsically governed Rust agent runtime compiling Decapod natively for automatic prompt admission, custody, worktree isolation, confined tool/patch execution, streaming inference, and `pincher.host.v1` host events.

- [INTENT.md](./INTENT.md): Product purpose, boundaries, non-goals, and acceptance criteria.
- [ARCHITECTURE.md](./ARCHITECTURE.md): Embedded Decapod architecture, runtime loop, and deployment topology.
- [INTERFACES.md](./INTERFACES.md): CLI, authenticated `pincher serve` HTTP/SSE API, and `pincher.host.v1` contract.
- [SEMANTICS.md](./SEMANTICS.md): Governed state machines and execution invariants.
- [SECURITY.md](./SECURITY.md): Prompt safety, worktree confinement, secret redaction, and auth boundaries.
- [OPERATIONS.md](./OPERATIONS.md): Native single-binary operation, observability, and interruption recovery.
- [VALIDATION.md](./VALIDATION.md): Cargo gates, end-to-end runtime proof tests, and Decapod readiness profile.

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

- Tracked significant codebase files: 68 across `.github/` (3), `Cargo.lock/` (1), `Cargo.toml/` (1), `README.md/` (1), `examples/` (1), `scripts/` (2), `src/` (33), `tests/` (26)
- Core modules: 15 | Workflows: 3 | Integration targets: 26
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `995ac0d3af88d44d4047603012c93abf1aa4425e805b61c2c639bbe5d268bb14`
- Significant implementation surfaces: `.github/` (3 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `scripts/` (2 files), `src/` (33 files), `tests/` (26 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
