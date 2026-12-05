# Interfaces

## Inbound Contracts
- **CLI (`src/main.rs`):** `pincher version [--json]`, `pincher run --repo <path> --intent "<prompt>" [--read-only] [--transport native|process] [--events-jsonl]`, `pincher resume --repo <path> --run-id <id> [--message "..."]`, `pincher decide --repo <path> --run-id <id> --decision-id <id> --action approve|deny|respond [--comment "..."]`, `pincher cancel --repo <path> --run-id <id>`, `pincher runs --repo <path> [--json]`, `pincher events --repo <path> --run-id <id> [--after-seq N]`, `pincher serve --listen 127.0.0.1:<port> --auth-token-stdin [--allowed-repo <path>...]`. Also dispatches `DECAPOD_VALIDATE_WORKER=1` / `__project-check-worker` directly to `decapod_kernel::run()`.
- **Authenticated Loopback HTTP + SSE (`src/server.rs`):** Constant-time `Authorization: Bearer <token>` on every route: `GET /v1/health`, `GET/POST /v1/provider`, `GET /v1/runs`, `GET /v1/inbox` (portfolio-wide deduplicated attention & decision inbox across allowed repos), `GET /v1/runs/{run_id}`, `GET /v1/events` (alias `/v1/stream`), `POST /v1/intents` (optional `request_mode`, `selection_context`, `plan_approved`), `POST /v1/runs/{run_id}/{decisions,message,cancel,resume}`.
- **Host Event & Authority Contract (`pincher.host.v1` + `selection.context.v1`, `src/host_contract.rs`):** `RunSummary`, `ValidationRecord`, and `ProofRecord` expose `authority_status`, `proof_applicability`, `publication_ready`, `validation_scope`, `kernel_receipt_id`, `kernel_receipt_sha256`, `candidate_tree_sha`, `accepted_base_sha`, `request_mode`, and `selection_context`. `DecisionReceipt` exposes `receipt_id`, `receipt_sha256`, `actor`, `subject_rev`, `operation`, `scope`, `custody_id`, `request_id`, and `freshness`. Updated shared fixtures live in `fixtures/host_contract_v1/`.

## Outbound Dependencies
- **Compiled-in `decapod_kernel` (`v0.174.4`, `src/kernel_adapter.rs`):** Native in-process governance kernel (`evaluate_prompt_library`, `execute_mediated_workspace_write`, `governance_document`, `todo::capture_execution_custody`, `validate::run_validation` / `ValidationReceipt`, `execute_library_rpc`) plus `ProcessDecapodAdapter` (`decapod eval --stdin`, `decapod rpc --stdin`, `decapod action write --from-file`, `decapod validate --format json`).
- **OpenAI-Compatible Model Provider (`src/provider.rs`):** HTTPS SSE streaming `/chat/completions` with `tools`/`tool_calls` (NVIDIA NIM, OpenAI, OpenRouter, custom/Ollama).

## Data Ownership
- Authoritative governance state lives strictly in the repository's `.decapod/` managed by Decapod.
- Pincher retains only bounded non-authoritative run event logs (`~/.cache/pincher/runs/<repo-hash>/<run-id>.jsonl`) and optional 0600 user provider config (`~/.config/pincher/provider.json`).

## Failure Semantics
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

- Repository signal fingerprint: `2c607b87c21ebe1975427119cfaf5bc03715fa863b24543ec779f612b8407342`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (3 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
