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
- Decapod remains the sole authority for custody, action admission, approvals, validation, and proof readiness; Pincher never self-attests completion.
- `NativeDecapodControlPlane` (`src/decapod/native.rs`) calls only the qualified `#2214` public library seam with fail-closed version negotiation, zero direct `.decapod/data/*.db` access, zero provider credential forwarding, redacted `Debug` output, and fresh candidate HEAD/tree verification before `obtain_proof`.
- `ProcessDecapodControlPlane` (`src/decapod/process.rs`) scrubs all provider credentials (`SCRUBBED_PROVIDER_ENV_VARS`) and passes session secrets strictly via child environment variables (never `argv`).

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

- Security/policy/auth surfaces (0): none detected
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `7f2119c189b2f0f1e21d358b1bf9b90a0ba1937b6aebf130b7659f2bd65401db`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (27 files), `tests/` (3 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
