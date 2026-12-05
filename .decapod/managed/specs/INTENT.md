# Intent

## Project Purpose
Pincher (`v0.3.0`) is the intrinsically governed Rust agent runtime bridging human intent (from Amnion or Darkmatter) and model providers (NVIDIA NIM, OpenAI, OpenRouter, or custom OpenAI-compatible endpoints) with the Decapod governance kernel (`v0.174.4`) compiled directly into the binary.

## Product Outcome & Users
- **Primary users:** Engineers invoking Pincher directly via CLI (`pincher run`, `resume`, `decide`, `cancel`, `serve`) or indirectly through Amnion and Darkmatter's unified local experience.
- **Strict authority separation (`#14`):** Pincher drives the multi-turn loop and enforces local path confinement strictly as defense-in-depth, NEVER as governance authority. Decapod alone adjudicates prompt admission, session/task lease custody, mediated workspace writes (`execute_mediated_workspace_write`), workbranch plans, exact-candidate validation, and canonical cryptographic `ValidationReceipt` proof.
- **Read-only vs governed-change separation:** `RequestMode::ReadOnly` inquiries refuse all mutating tools at admission (`READ_ONLY_INQUIRY_MUTATION_DENIED`), while `SelectionContext` (`selection.context.v1`) supplies bounded read-only orientation without ever granting authorization.

## Scope
- Compiled-in `decapod_kernel` (`v0.174.4`) native adapter with supervised `DECAPOD_VALIDATE_WORKER=1` dispatch (`src/main.rs`) and qualified `ProcessDecapodAdapter` parity adapter (`src/kernel_adapter.rs`).
- Elimination of host-derived admission/proof authority and failure filtering: exact Decapod validation failures are preserved verbatim, classified honestly into `AuthorityStatus` (`verified_current`, `blocked`, `incomplete`, `failed`, `historical`, `unverified`) and `ProofApplicability` (`current`, `historical`, `stale`, `missing`, `denied`, `unavailable`), and verified on every readback via `reconcile_run_authority`.
- Real OpenAI-compatible SSE streaming + tool-calling provider with strict `SecretString` redaction (`src/provider.rs`).
- Mediated workspace write execution (`write_file`, `edit_file` -> Decapod `execute_mediated_workspace_write` / `decapod action write`) and autonomous multi-turn execution/repair/recovery loop (`src/tools.rs`, `src/runtime.rs`).
- Canonical versioned `pincher.host.v1` event/state contract, `selection.context.v1`, receipt-backed decision acknowledgements, portfolio-wide deduplicated `GET /v1/inbox`, and shared compatibility fixtures (`src/host_contract.rs`, `src/server.rs`, `fixtures/host_contract_v1/`).

## Constraints
- Zero `unsafe` code (`unsafe_code = "forbid"`), zero Clippy warnings, zero secret leakage across logs/events/errors/snapshots/child commands.
- Never mutates `main`/`master` or machine-owned `.decapod/` state directly; all edits execute inside isolated Decapod worktrees.
- Persisted JSONL run logs (`~/.cache/pincher/runs/`) are non-authoritative runtime observations only, always reconciled against canonical Decapod state.

## Non-Goals (Falsifiable)
| Non-goal | How to falsify |
|---|---|
| Creating a second governance policy engine or database | Pincher marks a run `Ready` without Decapod validation/proof readback or writes `.decapod/` state directly |
| Allowing unmediated model-to-shell or path-escape execution | Any `write_file`/`edit_file`/`run_command` executes outside the isolated worktree or bypasses `action_admit` |
| Exposing API keys or session secrets | Any secret appears in `HostEvent`, `RunDetail`, HTTP responses, `Debug` output, or child command environments |

## Acceptance Criteria
- [x] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` (37/37 across unit, `governed_run_contract`, `runtime_mvp`, and `authority_parity`) pass cleanly.
- [x] Native embedded Decapod (`v0.174.4`) runs end-to-end with zero external `decapod` binary on `PATH` and matches `ProcessDecapodAdapter` semantics across real disposable repos.
- [x] Zero failure filtering: unsupported profiles, unapproved plans, failed gates, forged/tampered/foreign receipts, dirty worktrees, moved HEAD, base drift, and expired/conflicting custody fail closed with exact `AuthorityStatus` and `ProofApplicability`.
- [x] `RequestMode::ReadOnly` refuses all mutating tools (`READ_ONLY_INQUIRY_MUTATION_DENIED`), `SelectionContext` injects read-only orientation only, and `GET /v1/inbox` returns a deduplicated portfolio attention inbox.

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

- Tracked significant codebase files: 32 across `.github/` (1), `Cargo.lock/` (1), `Cargo.toml/` (1), `README.md/` (1), `examples/` (1), `src/` (24), `tests/` (3)
- Core modules: 9 | Workflows: 1 | Integration targets: 3
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `2c607b87c21ebe1975427119cfaf5bc03715fa863b24543ec779f612b8407342`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (3 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
