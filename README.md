# Pincher

[![🦀 Decapod](https://img.shields.io/badge/🦀%20Decapod-v0.206.0-dc2626)](https://github.com/DecapodLabs/decapod)

**Run Decapod-governed coding agent loops safely inside explicitly allowed repositories.**

Pincher turns a user's engineering intent into an auditable execution loop. It builds bounded context, drives OpenAI-compatible or local loopback model inference, mediates file edits and repo-scoped shell tools inside isolated Git worktrees, and routes model calls and workspace mutations through Decapod's authoritative custody, validation, and proof gates (OS and container confinement remains enforced by the host and Decapod security policy).

Pincher (`v0.6.8`) is a Rust library and standalone executable (`pincher`) designed to sit cleanly between a user-facing host and the governance kernel. The Rust crate pins `decapod = "=0.205.0"` in `Cargo.toml` for its compiled-in `decapod_kernel` seam (aligned with released Decapod `v0.205.0`; process mode negotiates compatible host `decapod` binaries at runtime). It is not a TUI, chat application, or parallel governance database.

| System | Owns |
| --- | --- |
| **Amnion** / **Darkmatter** | User-facing terminal or spatial observatory UI and host presentation |
| **Pincher** | Governed agent loop, model provider orchestration, confined tools, typed state, and `pincher.host.v1` events |
| **Decapod** | Authoritative custody, context, approvals, validation, proofs, and promotion |

## What Pincher Enables

- **Unattended governed execution in allowed repos:** Submit an intent from the CLI (`pincher run`), an authenticated loopback HTTP+SSE server (`pincher serve`), Amnion, or Darkmatter. Pincher evaluates prompt safety, establishes Decapod task custody and worktree isolation, runs multi-turn inference and mediated tool calls, checkpoints edits, and validates candidates before reporting readiness.
- **Native compiled-in and process CLI/RPC Decapod adapters:** Embeds `decapod_kernel` (pinned to `decapod = "=0.205.0"` in `Cargo.toml`) directly via `NativeDecapodControlPlane` / `NativeDecapodAdapter` so governed runs work with zero `decapod` binary on `PATH`, while shipping `ProcessDecapodControlPlane` / `ProcessDecapodAdapter` with structured CLI/RPC envelope codecs (`src/adapter_envelopes.rs`) for standalone `decapod` binary parity.
- **Fail-closed safety and custody boundaries:** Read-only inquiries refuse all mutating tools; path-scope and expected-base constraints block stale or out-of-scope edits before inference; egress allowlists and PII/secret guards audit every tool call; and no provider output, exit code, or host event can fabricate approval, validation, or proof readiness.
- **Deterministic host integration (`pincher.host.v1`):** Streams versioned, secret-redacted events and typed outcomes (`denied`, `pending`, `external_blocked`, `uncertain`, `autonomous_remediation`, `completed`) with idempotent retries, cooperative cancellation, active dispatch target bindings, and zero-transcript handoff packets.

## Quick Start

```bash
# Build from source (or install onto PATH)
cargo build --release
# or: cargo install --path .

# Inspect version and embedded Decapod kernel pin (decapod = "=0.205.0")
pincher version --json

# Discover installed local harnesses offline (without reading credentials or signing in)
pincher harnesses

# Probe native or process Decapod control-plane compatibility for a repo
pincher probe --repo /path/to/repo --transport native

# Run a single governed intent (or read-only inquiry)
pincher run --repo /path/to/repo --intent "Summarize the validation gates" --read-only --json

# Start the authenticated loopback HTTP + SSE host server
printf '%s' "$PINCHER_AUTH_TOKEN" | pincher serve \
  --listen 127.0.0.1:7700 \
  --auth-token-stdin \
  --allowed-repo /path/to/repo
```

### The right to leave: Switching Harness & Account for the Next Run (`v0.6.8`)

Pincher implements [The right to leave](https://decapodlabs.ai/#right-to-leave): an operator can switch AI providers or harnesses between runs without losing project state or governance history.

1. **Inspect installed harnesses offline** (no credentials read, no sign-in triggered):
   ```bash
   pincher harnesses
   # Optional explicit exit-status-only login probe (still reads no credential values):
   pincher harnesses --check-login
   ```
   Each entry in `available_harnesses` reports `id` (`antigravity`, `claude`, `codex`, `pincher`), `available`, and `unavailable_reason` (for example `"CLI not found on PATH"` when absent).

2. **Choose a different supported harness and authorized account for the next run, then confirm the binding:**
   - Select the next harness/model route in `.decapod/config.toml` under `[agent.routing]` (`primary`, `secondary`, `tertiary`) and select an explicit authorized account profile via `PINCHER_PROVIDER` + `PINCHER_PROVIDER_CONFIG=/abs/path/to/profile.json` (or `POST /v1/provider` on `pincher serve`).
   - Confirm the resolved route and active binding via `GET /v1/routing?repo=/path/to/repo` and the run's `inference_binding` (`provider`, `model`, `egress_scope`, `config_revision`) before dispatch.

3. **Recognize an unavailable or unsupported choice (denied cleanly, no silent fallback):**
   - A missing CLI reports `"available": false` with `"unavailable_reason": "CLI not found on PATH"`.
   - An unsupported harness fails closed with `UnsupportedHarness`; a missing, relative, or provider-mismatched `PINCHER_PROVIDER_CONFIG` is refused rather than silently falling back to ambient environment keys; and an unavailable route fails closed (`ALL_ROUTES_UNAVAILABLE` / non-zero exit) with zero dispatch.

4. **What stays in the project vs. what requires a new sign-in:**
   - **Remains in the project:** committed code, Decapod governance state, recorded decisions, and validation/proof evidence (managed autonomously by agents through Decapod under the hood — humans operate `pincher` or `amnion`, never typing `decapod` CLI commands directly).
   - **Requires a new sign-in:** the new provider's session, credentials, and account authorization. Pincher never moves an in-flight provider session or credentials across providers.

## Governed-Run Engine (`pincher.governed-run` v1.0.0)

At the core of Pincher's execution model, a host submits a serializable `RunRequest` carrying stable run, intent, correlation, idempotency, and explicit Decapod custody references (never credentials or raw resolved context). `GovernedRunEngine<C, P, S>` admits a provider turn only after the `DecapodControlPlane` port confirms every prerequisite:

```text
Prepared
  -> Decapod custody
  -> Decapod context resolution
  -> interlock and approval decision
  -> ContextResolved
  -> Executing / provider proposal
  -> Verifying
  -> authoritative validation
  -> authoritative proof evidence
  -> Ready
```

`Ready` requires both a successful Decapod validation evidence reference and a successful Decapod proof evidence reference bound to the exact candidate commit and tree. Interlocks and pending/denied approvals produce a typed `Blocked` outcome; custody, provider, validation, and proof failures produce a typed `Failed` outcome with remediation detail. Terminal outcomes can be handed off without erasing evidence.

### Minimal host request

```rust
use pincher::governed_run::{
    CorrelationId, CustodyBinding, IdempotencyKey, IntentId, RepositoryRef, RunId,
    RunRequest, SessionRef, TaskRef, WorkUnitRef, WorkspaceRef,
};

let request = RunRequest::v1(
    RunId::new("run-1")?,
    IntentId::new("intent-1")?,
    CorrelationId::new("correlation-1")?,
    IdempotencyKey::new("idempotency-1")?,
    CustodyBinding::complete(
        SessionRef::new("session-1")?,
        TaskRef::new("task-1")?,
        WorkUnitRef::new("work-unit-1")?,
        RepositoryRef::new("repository-1")?,
        WorkspaceRef::new("workspace-1")?,
    ),
);
```

`GovernedRunEngine<C, P, S>` composes three explicit ports:

- **`DecapodControlPlane`**: Implemented by both compiled-in `NativeDecapodControlPlane` (`src/decapod/native.rs`) and standalone CLI/RPC `ProcessDecapodControlPlane` (`src/decapod/process.rs`), backed by fail-closed structured envelope codecs in `src/adapter_envelopes.rs` (`EnvelopeCompatibilityMatrix`, `EnvelopeAuditRecord`).
- **`ProviderTurn`**: Receives only `GovernedInferenceRequest` after custody, context, and interlock checks pass.
- **`EventSink`**: Receives versioned envelopes with monotonic sequence numbers (`InMemoryEventSink` for deterministic tests, persisted JSONL + SSE fan-out in `PincherRuntime`).

Conformance is verified offline across `tests/governed_run_contract.rs`, `tests/adapter_envelope_conformance.rs`, and `tests/native_decapod_control_plane_12.rs` covering happy, blocked, failed, cancelled, and native-vs-process parity paths without live credentials.

### v1 Scope Boundaries

Within the current `pincher.governed-run` v1 contract:

- **Governance authority stays in Decapod:** Pincher mediates context, provider calls, and workspace tools inside isolated Git worktrees, and never acts as an independent approval engine, proof authority, or governance database.
- **Single-repository custody per run:** Each `CustodyBinding` binds one repository, workspace, session, and task; cross-repository preconditions are verified read-only before execution rather than merging custody across repositories.
- **Host and OS confinement remain external:** Library-level path scoping, egress allowlists, and secret guards are defense-in-depth; OS, container, and network isolation remain enforced by the host environment and Decapod security policy.
- **Headless runtime boundary:** Pincher ships as a Rust library, CLI, and loopback HTTP+SSE server rather than an interactive TUI or chat client.

## Development

```bash
cargo fmt --check
cargo test
cargo clippy --all-targets -- -D warnings
```

The repository is Decapod-managed: coding agents operate the Decapod governance kernel autonomously under the hood (workspace isolation, spec attestation refresh, and validation) while humans run `cargo` and `pincher` directly.

## License

MIT
