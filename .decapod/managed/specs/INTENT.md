# Intent

## Project Purpose
Pincher (`v0.3.2`, implementing `#28` session-native autonomous engineering without mandatory human approvals on top of `#23`/`#2294` receipt-consumption alignment, `#24`/`#8` authoritative approval resume, cooperative cancellation/race, bounded retry, poison quarantine, and idempotency, `#18` process RPC parity, and `#19` autonomous ordinary-blocker recovery + Amnion `#6` alignment, validated under the released Decapod `v0.185.0` governance baseline) is the intrinsically governed Rust agent runtime bridging human intent (from Amnion or Darkmatter) and model providers (NVIDIA NIM, OpenAI, OpenRouter, or custom OpenAI-compatible endpoints) with the frozen crates.io Decapod governance kernel (`decapod = "=0.185.0"`) compiled directly into the binary.

## Product Outcome & Users
- **Primary users:** Engineers invoking Pincher directly via CLI (`pincher run`, `resume`, `decide`, `cancel`, `serve`) or indirectly through Amnion and Darkmatter's unified local experience.
- **Strict authority separation (`#14`, `#28`):** Pincher drives the multi-turn loop and enforces local path confinement strictly as defense-in-depth, NEVER as governance authority. Decapod alone adjudicates prompt admission, session/task lease custody, mediated workspace writes (`execute_mediated_workspace_write`), workbranch plans, exact-candidate validation, and canonical cryptographic `ValidationReceipt` proof.
- **Session-native autonomous engineering without mandatory human approvals (`#28`, Decapod `v0.185.0`):** Ordinary in-scope engineering — including proof-relevant contract evolution under Decapod `v0.185.0` Layer A monotonic non-weakening adjudication and Layer B dual-root local verification — runs unattended from one prompt (`StartIntentOptions::new` and `SubmitIntentBody` default `plan_approved = true`) to canonical `ValidationReceipt` readback with ZERO mandatory human passkey, WebAuthn, consent, approval, or manual receipt workflows. Outcomes remain strictly separated across six typed states (`AutonomousOutcomeState`: `denied`, `pending`, `external_blocked`, `uncertain`, `autonomous_remediation`, `completed`). Genuine external permission denials (`is_external_permission_blocker`) stay `external_blocked` and are never retried or fabricated into approval; competing sessions, lease-generation takeover (`COMPETING_SESSION_CONFLICT`), and stale/replayed validation outcomes (`verify_validation_outcome_freshness`) fail closed as `uncertain`; and removed WebAuthn v2 ceremonies fail closed (`WEBAUTHN_CEREMONY_UNSUPPORTED`). Explicit Cloud policy gates (`cloud_portal` with Propodus Portal deep links) and opted-in draft-plan approval (`plan_approved = false`) remain supported without acting as prerequisites for ordinary in-scope runs.
- **Authoritative approval resume, cancellation, bounded retries, poison quarantine, and idempotency (`#8`):** Blocked, cancelled, or transiently failed runs resume strictly from fresh authoritative Decapod state without silently altering custody or scope (`GovernedRunEngine::resume_with_reconciler`, `ResumeRequest`, `CustodyFailure::ScopeDrift`). Bounded `WorkClass`-partitioned retry budgets (`RetryPolicy`, `MAX_BOUNDED_RETRY_ATTEMPTS`), explicit uncertain-effect reconciliation (`EffectReconciler`, `FailClosedReconciler`, `ReconciliationStatus`), explicit poison-work quarantine (`PoisonPolicy`, `PoisonRecord`), cooperative cancellation race tracking (`CancellationToken`, `CancellationRaceOutcome`, `RunState::Cancelled`), non-authoritative runtime idempotency deduplication (`IdempotencyLedger`, `PincherRuntime` mutating tool-call dedup), and canonical headless escalation mapping (`EscalationDisposition`, `EscalationOutcome`) ensure safe continuation with preserved original failure causes and zero duplicate authorized side effects.
- **Concrete Decapod adapter envelope conformance (`#7`):** Both `ProcessDecapodAdapter` and `NativeDecapodAdapter` translate real Decapod v0.180.4+ / v0.185.0 CLI/RPC envelopes (`src/adapter_envelopes.rs`, `fixtures/decapod_envelopes_v0_180_4/`) for all six `DecapodControlPlane` methods (`validate_custody`, `resolve_context`, `evaluate_interlocks`, `approval_status`, `validate`, `obtain_proof`), preserving receipts, `allowed_next_ops`, `blocked_by`, `interlock`, `advisory`, `attestation`, and `error` fields in secret-redacted `EnvelopeAuditRecord` logs and failing closed with `DecapodPortError::Incomplete` on unsupported or malformed responses.
- **Read-only vs governed-change separation:** `RequestMode::ReadOnly` inquiries refuse all mutating tools at admission (`READ_ONLY_INQUIRY_MUTATION_DENIED`), while `SelectionContext` (`selection.context.v1`) supplies bounded read-only orientation without ever granting authorization.

## Scope
- Compiled-in crates.io `decapod_kernel` (`decapod = "=0.185.0"`) native adapter with supervised `DECAPOD_VALIDATE_WORKER=1` (forwarding `DECAPOD_VALIDATE_ACTOR`), `DECAPOD_KERNEL_SUBCOMMAND=1`, and `__project-check-worker` dispatch (`src/main.rs`, `src/kernel_adapter.rs`) plus qualified `ProcessDecapodAdapter` parity adapter against external `decapod v0.185.0`. Retains defense-in-depth custom `fmt::Debug` redaction on `NativeDecapodAdapter` / `ProcessDecapodAdapter`, `redact_secrets_with_extra` on RPC errors, and explicit actor-isolated `validate_custody` / `workspace.status` checks.
- Session-native autonomous admission, monotonic contract reconciliation, governed spec review (`GovernanceKernel::record_spec_review` / `review_spec` tool in `src/tools.rs`, `src/kernel_adapter.rs`, `src/runtime.rs`), and 6-way outcome classification (`AutonomousOutcomeState`, `classify_autonomous_outcome`, `is_external_permission_blocker`, `verify_validation_outcome_freshness`, `reconcile_monotonic_contract_digests`). Exact Decapod validation failures are preserved verbatim, classified honestly into `AuthorityStatus`, `ProofApplicability`, and `AutonomousOutcomeState`, and verified on every readback via `reconcile_run_authority`.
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
- [x] `#28` session-native autonomous engineering without mandatory human approvals: `Cargo.toml` and `Cargo.lock` upgrade compiled-in `decapod_kernel` to `decapod = "=0.185.0"`, managed entrypoints (`AGENTS.md`, `CLAUDE.md`, `CODEX.md`, `GEMINI.md`) and `.decapod/managed/Dockerfile.decapod` align with released Decapod `v0.185.0`, ordinary in-scope runs complete unattended from one prompt (including proof-relevant contract evolution and `review_spec` recording) with zero mandatory human passkey/WebAuthn/approval workflows, and `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test` (including the 11-test `tests/session_native_autonomy.rs` suite plus all historical `#18`, `#19`, `#2294`, `#8` suites), `decapod govern artifacts verify-checkpoints --base-branch origin/main`, and `decapod validate` pass cleanly.
- [x] Strict 6-way outcome separation and authority invariants (`#28`, `#19`, `#2294`): `AutonomousOutcomeState` keeps `denied`, `pending`, `external_blocked`, `uncertain`, `autonomous_remediation`, and `completed` strictly distinct; ordinary local contract evolution never routes to human passkey/WebAuthn ceremonies (`WEBAUTHN_CEREMONY_UNSUPPORTED` on removed v2 receipts); `reconcile_monotonic_contract_digests` reconciles stale `SOURCE_CONTRACT_CHANGED` / `STALE_COMMAND_CONTRACT` digests only when strictly monotonic non-weakening (`CONTRACT_WEAKENING_DENIED` otherwise); genuine external permission denials remain `external_blocked` with zero retries or fabricated approval; competing sessions (`COMPETING_SESSION_CONFLICT`) and stale/replayed results (`verify_validation_outcome_freshness`) fail closed as `uncertain`; Cloud gates retain Propodus Portal deep links + fail-closed `CLOUD_AUTHORITY_UNVERIFIED`; and pause/cancel/optional user steering work without being prerequisites.
- [x] Native embedded Decapod `v0.185.0` runs end-to-end with zero external `decapod` binary on `PATH`, and `ProcessDecapodAdapter` + `RpcClient` emit exact pinned typed RPC schemas with strict actor-principal validation, explicit capability negotiation, follow-up `specs.refresh` on repair commits, and zero native fallback (`#18`, `#28`).
- [x] Zero failure filtering: unsupported profiles, unapproved plans, failed gates, forged/tampered/foreign receipts, dirty worktrees, moved HEAD, base drift, and expired/conflicting custody fail closed with exact `AuthorityStatus` and `ProofApplicability`.
- [x] Concrete Decapod adapter envelope conformance (`#7`): all six `DecapodControlPlane` methods (`validate_custody`, `resolve_context`, `evaluate_interlocks`, `approval_status`, `validate`, `obtain_proof`) are proven against versioned positive/negative fixtures (`fixtures/decapod_envelopes_v0_180_4/`) and live released external `decapod` vs compiled-in `decapod_kernel` parity tests (`tests/adapter_envelope_conformance.rs`), replacing stubbed interlock/approval returns with live `assurance.evaluate`/`AssuranceEngine` and `policy.grant.explain`/`evaluate_effective_grant` + `govern plan status` translation, returning typed `DecapodPortError::Incomplete` on unsupported/malformed envelopes, and proving `provider_calls == 0` on every custody, context, interlock, or approval failure.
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

- Tracked significant codebase files: 38 across `.github/` (1), `Cargo.lock/` (1), `Cargo.toml/` (1), `README.md/` (1), `examples/` (1), `src/` (25), `tests/` (8)
- Core modules: 10 | Workflows: 1 | Integration targets: 8
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `cce86ae623df89a30b96b96cba9b2a35376a55c5b5b59769624a552e526a4861`
- Significant implementation surfaces: `.github/` (1 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `src/` (25 files), `tests/` (8 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
