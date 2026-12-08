# Intent

## Project Purpose
Pincher (`v0.3.1`, carrying merged `#18` process RPC parity and `#19` independent human decision consumption, autonomous ordinary-blocker recovery, and Amnion `#6` route alignment) is the intrinsically governed Rust agent runtime bridging human intent (from Amnion or Darkmatter) and model providers (NVIDIA NIM, OpenAI, OpenRouter, or custom OpenAI-compatible endpoints) with the frozen crates.io Decapod governance kernel (`decapod = 0.180.4`, checksum `82de9af68058351fd5bf581fa9be4fa844fccd06c1b8076bf8e5450f0ed6e50b`) compiled directly into the binary.

## Product Outcome & Users
- **Primary users:** Engineers invoking Pincher directly via CLI (`pincher run`, `resume`, `decide`, `cancel`, `serve`) or indirectly through Amnion and Darkmatter's unified local experience.
- **Strict authority separation (`#14`):** Pincher drives the multi-turn loop and enforces local path confinement strictly as defense-in-depth, NEVER as governance authority. Decapod alone adjudicates prompt admission, session/task lease custody, mediated workspace writes (`execute_mediated_workspace_write`), workbranch plans, exact-candidate validation, and canonical cryptographic `ValidationReceipt` proof.
- **Read-only vs governed-change separation:** `RequestMode::ReadOnly` inquiries refuse all mutating tools at admission (`READ_ONLY_INQUIRY_MUTATION_DENIED`), while `SelectionContext` (`selection.context.v1`) supplies bounded read-only orientation without ever granting authorization.

## Scope
- Compiled-in crates.io `decapod_kernel` (`decapod = 0.180.4`, checksum `82de9af68058351fd5bf581fa9be4fa844fccd06c1b8076bf8e5450f0ed6e50b`) native adapter with supervised `DECAPOD_VALIDATE_WORKER=1` and `DECAPOD_KERNEL_SUBCOMMAND=1` dispatch (`src/main.rs`) and qualified `ProcessDecapodAdapter` parity adapter (`src/kernel_adapter.rs`). Upstream `0.180.4` now includes `#2232` (`LibraryRpcRequest::Debug` redaction) and `#2224` (`workspace::get_workspace_status_for_actor`), reinforced by Pincher's defense-in-depth custom `fmt::Debug` redaction on `NativeDecapodAdapter` / `ProcessDecapodAdapter`, `redact_secrets_with_extra` on RPC errors, and explicit actor-isolated `validate_custody` / `workspace.status` checks.
- Elimination of host-derived admission/proof authority and failure filtering: exact Decapod validation failures are preserved verbatim, classified honestly into `AuthorityStatus` (`verified_current`, `blocked`, `incomplete`, `failed`, `historical`, `unverified`) and `ProofApplicability` (`current`, `historical`, `stale`, `missing`, `denied`, `unavailable`), and verified on every readback via `reconcile_run_authority`.
- Model discovery, reasoning controls & provider recovery (`#15`, `src/provider.rs`, `src/server.rs`): `GET /v1/models` (`pincher.models.v1`) with OpenAI-compatible bounded pagination/dedup and local loopback Ollama `/api/tags` (cloud-filtered) + `/api/show` thinking discovery; per-provider reasoning wire translation (`ollama` `think`, `nvidia_nim` `chat_template_kwargs.enable_thinking`, `openai`/`openrouter`/`custom` `reasoning_effort`, stripping `message.thinking` on tool replay, typed `CapabilityMismatch`); run-bound `RunInferenceBinding` + `LocalOnly` egress guard; 10-variant `ProviderErrorKind` + strict `SecretString` redaction.
- Conversational local repository initialization & agent handoff (`#16`, `src/runtime.rs`, `src/server.rs`, `src/tools.rs`): `POST /v1/init-repo` (`pincher.init_repo.v1`) and natural-language `"initialize Decapod in ~/path/to/project"` handling in `GovernedChange` (refused in `ReadOnly`) invoking pinned `decapod init` with `backend = "local"` + canonical readback of `.decapod/config.toml`, 4 entrypoints, and specs + `ExternalAgentHandoff`, strict subprocess env allowlisting (`DISABLE_TELEMETRY=1`, `DO_NOT_TRACK=1`), and deterministic no-progress repair guard (`RUN_NO_PROGRESS`).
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
- [x] `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` (`57/57` across unit, `governed_run_contract`, `runtime_mvp`, `authority_parity`, `provider_and_init`, and `decision_recovery`, including `#18` external SHA-256 verified `decapod v0.180.4` process lifecycle and `#19` independent Local/Cloud decision consumption, fail-closed expiry/stale/foreign/idempotency checks, Amnion-aligned handoff/pause routes & `canonical_ack_sha256`, cold-restart continuation, and ordinary no-human-intervention Decapod recovery across both native and process transports) pass cleanly.
- [x] Independent human decisions & autonomous Decapod recovery (`#19`): irreducible human-authority gates emit typed `PendingDecision` payloads with ZERO terminal CLI handoffs or `operator` impersonation, Cloud gates reject bare UI clicks fail-closed (`CLOUD_AUTHORITY_UNVERIFIED`), ordinary maintenance blockers (`OUT_OF_SYNC_SPECS`, `SESSION_REQUIRED`, `EXECUTION_CUSTODY_STALE`) recover autonomously across native and process transports, and `POST /v1/runs/{run_id}/{decisions,handoff,pause}` enforce Amnion #6 compatibility.
- [x] Native embedded Decapod runs end-to-end with zero external `decapod` binary on `PATH`, and `ProcessDecapodAdapter` + `RpcClient` emit exact pinned `decapod = "=0.180.4"` typed RPC schemas (`TodoClaimParams` without legacy `agent`, `TodoAddParams`, `WorkspaceEnsureParams`, `WorkspaceStatusParams`, `ContextResolveParams`, `ContextCapsuleQueryParams`, `StoreUpsertParams`, `StoreQueryParams`, `ValidateRunParams`) with strict actor-principal validation, explicit capability negotiation, and zero native fallback (`#18`).
- [x] Zero failure filtering: unsupported profiles, unapproved plans, failed gates, forged/tampered/foreign receipts, dirty worktrees, moved HEAD, base drift, and expired/conflicting custody fail closed with exact `AuthorityStatus` and `ProofApplicability`.
- [x] `RequestMode::ReadOnly` refuses all mutating tools (`READ_ONLY_INQUIRY_MUTATION_DENIED`), `SelectionContext` injects read-only orientation only, `GET /v1/inbox` returns a deduplicated portfolio attention inbox, `GET /v1/models` discovers live/local models with honest reasoning capabilities (`#15`), and `POST /v1/init-repo` executes canonical local `decapod init` with verified readback (`#16`).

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

- Tracked significant codebase files: 34 across `.github/` (1), `Cargo.lock/` (1), `Cargo.toml/` (1), `README.md/` (1), `examples/` (1), `src/` (24), `tests/` (5)
- Core modules: 9 | Workflows: 1 | Integration targets: 5
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `9acda60da08e67c9ad75dba41c1cce7ec12da241c22ab39f1307e15182fdd600`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (24 files), `tests/` (5 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
