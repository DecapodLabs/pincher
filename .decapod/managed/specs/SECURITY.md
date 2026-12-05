# Security

## Threat Model
- **Prompt Injection:** Evaluated via `decapod_kernel::evaluate_prompt_library` before inference; blocked prompts never reach the provider or tools.
- **Workspace Escape & Protected State Mutation:** `src/kernel_adapter.rs` enforces canonical worktree confinement (`confine_path`) strictly as defense-in-depth, while every workspace file write (`write_file`, `edit_file`) executes through Decapod's authoritative 3-step mediated pipeline (`execute_mediated_workspace_write` / `decapod action write`) with live task lease & session verification, persisting `KernelExecutionWitness` and `ActionEffectReceipt` without raw-write fallback.
- **Host-Fabricated Proof Prevention:** Pincher never fabricates `val_*` / `prf_*` identifiers as authoritative proof and never filters failed required Decapod gates. `reconcile_run_authority` independently verifies cryptographic `ValidationReceipt` integrity (`receipt.validate_integrity()`), exact HEAD commit SHA, tree SHA, clean working tree, accepted base SHA, and active task lease custody.
- **Read-Only Inquiry Boundary:** `RequestMode::ReadOnly` refuses `write_file`, `edit_file`, mutating `run_command`, and `validate_and_commit` at admission (`READ_ONLY_INQUIRY_MUTATION_DENIED`), refuses silent escalation to `governed_change`, and treats `SelectionContext` strictly as untrusted orientation metadata.
- **Destructive Command Execution:** `run_command` denies high-risk commands (`rm -rf`, `sudo`, `git push --force`, `curl|sh`) and strips all provider/session secret environment variables before spawning child processes.
- **Credential Exposure:** Eliminated legacy `session.token` INFO logging and `Debug`/`Serialize` leaks across `src/decapod/{mod,session,agent}.rs`; `SecretString` redacts API keys and bearer tokens across `Debug`, `Display`, events, and sanitized HTTP errors.

## Authentication
- `pincher serve` reads its bearer token exclusively from stdin (`--auth-token-stdin`) and verifies `Authorization: Bearer` in constant time (`constant_time_eq`) on every request, rejecting unauthenticated calls with `401`.

## Authorization
- `--allowed-repo` enforces canonical repository allowlisting (`403` on unlisted paths).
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

- Repository signal fingerprint: `2c607b87c21ebe1975427119cfaf5bc03715fa863b24543ec779f612b8407342`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (3 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
