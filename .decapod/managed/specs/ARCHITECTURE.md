# Architecture

## Direction
Pincher (`v0.2.0`, Rust edition 2024, `unsafe_code = "forbid"`) is a single-crate runtime library and executable compiling `decapod_kernel` (`DecapodLabs/decapod` `v0.174.3`, `default-features = false`) directly in-process while retaining `ProcessDecapodAdapter` for process-based CLI/RPC interoperability.

## Current Facts
- Compiles `decapod_kernel` natively via Cargo without requiring an external `decapod` executable on `PATH`.
- Exposes both a foreground CLI (`pincher run|resume|decide|cancel|runs|events|version`) and an authenticated loopback HTTP/SSE runtime server (`pincher serve --listen 127.0.0.1:<port> --auth-token-stdin`) owned by local hosts such as Darkmatter and Amnion.

## Topology
```text
Amnion TUI / Darkmatter Bridge
        |  pincher.host.v1 (CLI / Authenticated Loopback HTTP+SSE)
        v
+-----------------------------------------------------------------------+
| Pincher Runtime (src/runtime.rs, src/server.rs, src/host_contract.rs) |
|  Prompt Admission -> Task Custody -> Worktree Isolation               |
|  -> Bounded Context -> OpenAI-Compat Provider (src/provider.rs)       |
|  -> Confined Tools & Patches (src/tools.rs)                           |
|  -> Decapod Checkpoint + Validation + Autonomous Correction Loop      |
+------------------------+------------------------+---------------------+
                         |                        |
                         v                        v
        Compiled-in Decapod Kernel       OpenAI-Compatible LLM API
        (src/kernel_adapter.rs)          (NVIDIA NIM / OpenAI / Custom)
```

## Execution Path
1. **Prompt Safety Gate:** `NativeDecapodAdapter::evaluate_prompt` calls `decapod_kernel::evaluate_prompt_library` before any inference or state mutation; blocked prompts terminate immediately with typed denial.
2. **Custody & Isolation:** Auto-discovers/initializes Local `.decapod/` if authorized, creates & exclusively claims a Decapod todo, and ensures an isolated Git worktree branch via `decapod_kernel::core::{todo, workspace}`.
3. **Bounded Context & Streaming Inference:** Resolves Decapod context + repo inventory and calls `OpenAiCompatibleProvider` (SSE streaming + OpenAI `tools`/`tool_calls`, cooperative cancellation, timeout, secret redaction).
4. **Confined Execution & Decisions:** Every mutating tool (`write_file`, `edit_file`, `run_command`) passes worktree canonical-path confinement, `.decapod/` guard, and command policy admission; denied actions emit `action.denied`, and `request_human_decision` pauses cleanly in `AwaitingApproval` until receipt-backed resolution (`decide`).
5. **Validation, Correction & Proof:** `validate_and_commit` stages, commits in the worktree, runs `decapod_kernel::core::{governance_document::checkpoint, validate::run_validation}` plus project proof checks; failures return exact diagnostics to the model for autonomous repair until verified `Ready`.
6. **Recovery:** Reconstructs interrupted runs from canonical Decapod state + bounded `~/.cache/pincher/runs/<repo-hash>/<run-id>.jsonl` observations and safely resumes worktree execution.

## Concurrency and Runtime Model
- Tokio async runtime managing concurrent per-repo runs with per-run `AtomicBool` cooperative cancellation, broadcast SSE fan-out, and graceful `SIGINT`/`SIGTERM` shutdown cancelling active runs cleanly.

## Deployment Topology
- Ships both as a standalone Rust binary/crate and as a version-pinned, SHA-256-verified executable embedded inside Darkmatter (`internal/bundle/`).

## Data and Contracts
- `pincher.host.v1` JSONL/SSE envelopes (`src/host_contract.rs`), `pincher.governed-run` v1.0.0 engine (`src/governed_run.rs`), 11 shared fixtures (`fixtures/host_contract_v1/`), and 0600 user-scoped `~/.config/pincher/provider.json`.

## Delivery Plan
- Preserve native-embedded and process-CLI/RPC adapter parity while tracking upstream `decapod#2214` library seam additions seamlessly.

## Risks and Mitigations
- **Secret leakage:** Mitigated by `SecretString`, `redact_secrets`, child-process env scrubbing, and stdin-only bearer tokens.
- **Unbounded loops or runaway commands:** Mitigated by `max_turns` cap, command timeout/output caps, and cooperative cancellation.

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

- Core modules (9): `governed_run`, `host_contract`, `kernel_adapter`, `lib`, `main`, `provider`, `runtime`, `server`, `tools`
- Plugin/extension modules (0): none detected
- Build manifests (1): `Cargo.toml`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `78dd054b60db5425c3b401b0da389c858c2c032b374d2c7e36c613d6f90b36eb`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (2 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
