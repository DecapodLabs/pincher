# Interfaces

## Inbound Contracts
- **CLI (`src/main.rs`):** `pincher version [--json]`, `pincher probe --repo <path> [--transport native|process] [--agent-id <id>] [--expected-kernel-range <semver>]`, `pincher run --repo <path> --intent "<prompt>" [--transport native|process] [--events-jsonl]`, `pincher resume --repo <path> --run-id <id> [--message "..."]`, `pincher decide --repo <path> --run-id <id> --decision-id <id> --action approve|deny|respond [--comment "..."]`, `pincher cancel --repo <path> --run-id <id>`, `pincher runs --repo <path> [--json]`, `pincher events --repo <path> --run-id <id> [--after-seq N]`, `pincher serve --listen 127.0.0.1:<port> --auth-token-stdin [--allowed-repo <path>...]`.
- **Governed-Run Port & Transport Provenance (`src/governed_run.rs`, `src/decapod/{control_plane,native,process}.rs`):**
  - `DecapodTransport` (`NativeLibrary` / `ProcessCli`), `ProviderEvidenceKind` (`DeterministicFixture` / `RealProvider`), `AdapterProvenance` (`transport`, `pincher_version`, `decapod_kernel_version`, `interop_profile_version`, `provider_kind`), and `ControlPlaneProbeReport`.
  - `NativeDecapodControlPlane` and `ProcessDecapodControlPlane` both implement `DecapodControlPlane` (`validate_custody`, `resolve_context`, `evaluate_interlocks`, `approval_status`, `validate`, `obtain_proof`), while preserving `UnsupportedDecapodControlPlane` and `src/decapod/{cli,rpc}.rs`.
- **Authenticated Loopback HTTP + SSE (`src/server.rs`):** Constant-time `Authorization: Bearer <token>` on every route: `GET /v1/health`, `GET/POST /v1/provider`, `GET /v1/runs`, `GET /v1/runs/{run_id}`, `GET /v1/events` (alias `/v1/stream`), `POST /v1/intents`, `POST /v1/runs/{run_id}/{decisions,message,cancel,resume}`.
- **Host Event Contract (`pincher.host.v1`, `src/host_contract.rs`):** Typed JSON envelopes (`schema_version`, `event_id`, `sequence`, `event_type`, `source_timestamp`, `source_type`, `freshness`, `intent_id`, `run_id`, `correlation_id`, `decapod_session_id`, `agent_id`, `todo_id`, `work_unit_id`, `transport`, `payload`) with 11 versioned fixtures in `fixtures/host_contract_v1/`.

## Outbound Dependencies
- **Compiled-in `decapod_kernel` (`0.175.0`, `#2214` rev `9122ff9a7`):** Public `#2214` library seam (`src/decapod/native.rs`) plus `ProcessDecapodControlPlane` (`src/decapod/process.rs`) and runtime kernel bridge (`src/kernel_adapter.rs`).
- **OpenAI-Compatible Model Provider (`src/provider.rs`):** HTTPS SSE streaming `/chat/completions` with `tools`/`tool_calls` (NVIDIA NIM, OpenAI, OpenRouter, custom/Ollama).

## Data Ownership
- Authoritative governance state lives strictly in the repository's `.decapod/` managed by Decapod.
- Pincher retains only bounded non-authoritative run event logs (`~/.cache/pincher/runs/<repo-hash>/<run-id>.jsonl`) and optional 0600 user provider config (`~/.config/pincher/provider.json`).

## Failure Semantics
- Incompatible Decapod kernel/profile versions fail closed during `negotiate_compatibility` / `pincher probe` before any repository mutation or inference.
- Unqualified or unknown Decapod RPC operations return typed `DecapodPortError::Unsupported` (never fabricating success).
- Stale evidence (dirty tree or moved HEAD between `validate` and `obtain_proof`) fails closed with `STALE_EVIDENCE` (`RunFailure::Proof`).
- Prompt safety blocks fail closed before any inference.
- Confined tool violations emit typed `action.denied` events without mutating the worktree.
- Validation failures emit `validation.failed` with exact check excerpts and drive bounded autonomous correction; unrecoverable failures terminate cleanly as `Failed` with preserved evidence.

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

- CLI/RPC/protocol surfaces (5): `src/decapod/cli.rs`, `src/decapod/rpc.rs`, `src/lib.rs`, `src/main.rs`, `src/server.rs`
- Manifest authority path: `.decapod/managed/.manifest.json`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `7f2119c189b2f0f1e21d358b1bf9b90a0ba1937b6aebf130b7659f2bd65401db`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (27 files), `tests/` (3 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
