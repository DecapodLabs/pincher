# Security

## Threat Model
- **Prompt Injection:** Evaluated via `decapod_kernel::evaluate_prompt_library` before inference; blocked prompts never reach the provider or tools.
- **Workspace Escape & Protected State Mutation:** `src/tools.rs` canonicalizes every path inside the isolated Decapod worktree, denying `..`, symlink escapes, and direct writes to machine-owned `.decapod/` state.
- **Destructive Command Execution:** `run_command` denies high-risk commands (`rm -rf`, `sudo`, `git push --force`, `curl|sh`) and strips all provider/session secret environment variables before spawning child processes.
- **Credential Exposure:** Eliminated legacy `session.token` INFO logging and `Debug`/`Serialize` leaks across `src/decapod/{mod,session,agent}.rs`; `SecretString` redacts API keys and bearer tokens across `Debug`, `Display`, events, and sanitized HTTP errors.

## Authentication
- `pincher serve` reads its bearer token exclusively from stdin (`--auth-token-stdin`) and verifies `Authorization: Bearer` in constant time (`constant_time_eq`) on every request, rejecting unauthenticated calls with `401`.

## Authorization
- `--allowed-repo` enforces canonical repository allowlisting (`403` on unlisted paths).
- `validate_actor_principal` (`src/kernel_adapter.rs`) enforces that every mutating and context-resolution request on both `NativeDecapodAdapter` and `ProcessDecapodAdapter` specifies an explicit non-`unknown` actor matching the adapter's authenticated principal (`ACTOR_PRINCIPAL_MISMATCH` on mismatch); `ProcessDecapodAdapter` never overrides child `DECAPOD_AGENT_ID` from unauthenticated labels, strips inherited `DECAPOD_SESSION_PASSWORD`/`DECAPOD_SESSION_TOKEN` when no session password is bound, and rejects competing task custody via Decapod's `TASK_CLAIM_CONFLICT` and `decapod action write` enforcement.
- `ProcessDecapodAdapter::negotiate_capabilities` fails closed (`PROCESS_KERNEL_INCOMPATIBLE`) on external `decapod` binaries older than `0.180.0` or missing required RPC capabilities, with zero fallback to `NativeDecapodAdapter`.
- Decapod remains the sole authority for custody, action admission, approvals, validation, and proof readiness; Pincher never self-attests completion.

## Data Classification
- API keys and session secrets exist only in `SecretString` memory or 0600 user-level `~/.config/pincher/provider.json` and are never written to repositories, logs, `HostEvent`, or `GET /v1/provider` responses.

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

- Security/policy/auth surfaces (1): `tests/authority_parity.rs`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `cad382945dd667a2a9f11660a14ce3bfd2c6d1785c39d603ec8b6968dcb09c15`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (4 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
