# Semantics

## State Machines
- **Governed Run Engine (`src/governed_run.rs`):** `Prepared -> ContextResolved -> [AwaitingApproval -> Blocked] | Executing -> Verifying -> Ready | Failed -> HandedOff`.
- **Runtime Host States (`HostRunState` in `src/host_contract.rs`):** `Prepared`, `ContextResolved`, `Executing`, `AwaitingApproval`, `Blocked`, `Verifying`, `Interrupted`, `Ready`, `Failed`, `HandedOff`.

## Invariants
- **Pre-Inference Governance Invariant:** Prompt admission, task custody, isolated worktree creation, and context resolution MUST succeed before any provider call.
- **Confinement Invariant:** Every mutating file/command action is confined to the isolated worktree and gated by admission policy before execution.
- **Authoritative Readiness Invariant:** `Ready` requires actual Decapod validation + proof evidence matching the exact current worktree `HEAD` SHA; runtime events alone never grant readiness.
- **Secret Isolation Invariant:** No provider API key or Decapod session secret ever enters `HostEvent`, `RunDetail`, HTTP responses, or child tool environments.
- **Zero-Plaintext Secret Reference & Extension Sandbox Invariant (`#41`):** Delivery action parameters and `decapod.secret.ref.v1` locators reject raw plaintext secrets (`INV_ZERO_PLAINTEXT_SECRETS_VIOLATION`); local extension sidecars run under `scrub_inherited_environment` with isolated `HOME`, `THIRD_PARTY_AUTH_PATHS` blocking, default-deny egress/SSRF/IMDS denial, secret canary detection, and `grants_readiness == false`.
- **Tri-Mode Delivery & Non-Self-Approval Invariant (`#41`):** `DeliveryPolicy` defaults to `ObserveOnly` (`DELIVERY_EXECUTION_DISABLED`), requires commit-anchored unexpired `decapod validate` proof and independent post-action readback for execution, and remediation profiles never self-approve rollbacks or completion.
- **Anti-Runaway Maintenance & Zero-Fabrication Verification Invariant (`#43`, `#44`):** Maintenance fleet candidates require commit-anchored `decapod validate` proof and non-breaking counterfactual `inquisition.simulate` checks within canonical path allowlists, blast-radius, budget, and circuit-breaker limits; formal CEGIS outcomes never conflate `SolverTimeout`, `SolverUnavailable`, or `Unproven` with `ProofObligationDischarged`; and comparative benchmarks use strictly exact integer `ExactRatio` denominators while rejecting fabricated claims (`FalseClaimDetected`).
- **Action Identity, Uncertain-Effect Reconciliation & Evidence-Directed Continuation Invariant (`#48`):** Tool invocations keep `permission`, `attempted`, `actual_effect`, and `observed_outcome` strictly distinct; partial/timeout outputs and post-effect cancellations never claim rollback or authorize blind retry; cached idempotent replays never establish a fresh proof; required governance tools remain discoverable under bounded context while discovery descriptions never grant execution authority; relevant working-state edits, intermediate `A -> B -> A` mutations, and changed check requirements invalidate current applicability even while `HEAD` is unchanged; and repeat checks, read-only investigation without edits, and raw tool counts never claim completion, failure, or progress.
- **Turn-Limit Preservation & Non-Failure Invariant (`#100`):** Reaching the authorized turn allowance with unfinished work persists `HostRunState::Blocked` (`disposition = "turn_limit_reached"`, `outcome_state = AutonomousOutcomeState::Pending`) with zero extra inference/tool calls, consumes zero failure quota so repeated ordinary stops never quarantine a healthy worker while preserving any real failures that preceded the limit, reuses `#60` resource receipts and zero-transcript `HandoffEnvelopeV2` aligned across persisted run, user-visible status, and handoff after restart, never grants a fresh turn budget on implicit restart (`TURN_LIMIT_EXHAUSTED`), requires revalidation of ownership and current revision on newly authorized continuation (`continue_run_with_additional_turns`), and never masks stronger stop reasons (completion on the last turn, cancellation, lost ownership, or failed final checkpoint persistence).

## Corrections during an active turn

`HostRunState::Active` may describe a run between turns. Actual writer ownership determines admission. `PincherRuntime::load_loop_state` rejects mutation if retained event sequence numbers repeat, decrease or reach the checkpoint’s next allocation. Read-only observation remains available for reconciliation. A late interruption preserves a terminal outcome, and a confirmed pause records `run.paused` before the next accepted correction emits `run.resumed`. An accepted handoff retires the old run. A follow-up on a resume request retains the same writer throughout context renewal and provider execution.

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

- State/schema/migration modules (3): `src/decapod/broker.rs`, `src/decapod/workunit.rs`, `tests/estate_routing_53.rs`
<!-- decapod:codebase-contract:end -->

<!-- decapod:codebase-attestation:start -->

## Codebase Attestation

- Repository signal fingerprint: `14b37ca6ca9337a4a2b872442e0b73177bda121b919d6f84a6d9a148627b5a09`
- Significant implementation surfaces: `.github/` (3 files), `Cargo.lock/` (1 files), `Cargo.toml/` (1 files), `README.md/` (1 files), `examples/` (1 files), `scripts/` (2 files), `src/` (36 files), `tests/` (29 files)
- Refreshed from the current codebase by `decapod rpc --op specs.refresh`
<!-- decapod:codebase-attestation:end -->
