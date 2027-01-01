# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.6](https://github.com/DecapodLabs/pincher/compare/v0.7.5...v0.7.6) - 2027-01-01

### Other

- release v0.7.5

## [0.7.5](https://github.com/DecapodLabs/pincher/compare/v0.7.4...v0.7.5) - 2027-01-01

### Fixed

- *(runtime)* resolve the Decapod core before Studio publication

### Other

- use the reviewed shell environment and reconcile Pincher 0.7.5 inventory

## [0.7.4](https://github.com/DecapodLabs/pincher/compare/v0.7.3...v0.7.4) - 2027-01-01

### Fixed

- *(runtime)* Prevent overlapping corrections from forking run history. Pause a pending inference and continue on the same task and worktree after interruption is confirmed.
- *(runtime)* Keep retired runs closed to follow-ups and let a replacement reuse the original task in a local Decapod sidecar.
- *(runtime)* Renew the original worktree binding after claiming a task again on either transport. Keep pending edits and the current revision intact.
- *(server)* Preserve the reviewed commit and its normalized validation receipt when requesting a pull request through Decapod.
- *(runtime)* Reject a replaced process executor when the same actor reclaims the task. Keep older runs available for inspection without transferring the new lease.

## [0.7.3](https://github.com/DecapodLabs/pincher/compare/v0.7.2...v0.7.3) - 2027-01-01

### Added

- *(server)* publish the reviewed run through Decapod

### Changed

- Align the embedded Decapod kernel with 0.208.0 and its Memoria 0.6.0 state backend. Existing context requests keep their default output.

### Other

- *(governance)* bind wire parity review to the accepted publication base
- Merge accepted Studio publication and preserve the full context parity check
- verify the full bounded context request across kernel upgrades
- *(governance)* reconcile accepted Pincher 0.7.2 inventory
- *(governance)* use accepted Decapod release for Pincher projections
- *(governance)* bind review to publication denial tests

## [0.7.2](https://github.com/DecapodLabs/pincher/compare/v0.7.1...v0.7.2) - 2027-01-01

### Added

- *(runtime)* preserve unfinished work at turn limit without charging a runtime failure ([#100](https://github.com/DecapodLabs/pincher/pull/100))

### Fixed

- *(runtime)* check stronger stop reasons after loop exhaustion without cutting multi-turn loops short ([#100](https://github.com/DecapodLabs/pincher/pull/100))

### Other

- *(govern)* approve plan, reconcile sources digest, and bind #100 governance artifacts

## [0.7.1](https://github.com/DecapodLabs/pincher/compare/v0.7.0...v0.7.1) - 2026-12-30

### Other

- *(release)* degrade gracefully when cascade GitHub App installation returns 404

## [0.7.0](https://github.com/DecapodLabs/pincher/compare/v0.6.8...v0.7.0) - 2026-12-29

### Added

- *(harnesses)* separate local harness discovery facets and enforce launch-time selection binding ([#88](https://github.com/DecapodLabs/pincher/pull/88))

### Other

- *(governance)* re-bind spec reviews to post-merge diff ([#88](https://github.com/DecapodLabs/pincher/pull/88))
- *(merge)* reconcile origin/main (de70f41) into #88 harness selection branch
- *(governance)* record spec reviews and checkpoint ([#88](https://github.com/DecapodLabs/pincher/pull/88))
- keep README human-facing commands Decapod-CLI-free and reconcile v0.6.8 proof digest ([#88](https://github.com/DecapodLabs/pincher/pull/88))
- add The right to leave operator example to README ([#88](https://github.com/DecapodLabs/pincher/pull/88))

## [0.6.8](https://github.com/DecapodLabs/pincher/compare/v0.6.7...v0.6.8) - 2026-12-28

### Other

- Test worker isolation and custody across unavailable launches ([#89](https://github.com/DecapodLabs/pincher/pull/89))
- Reconcile reflection with worker launch and routing contracts
- Propagate configured worker failures during actor-isolated status and validation
- Reconcile reflection with reviewed capacity contracts
- Preserve SDK steering while separating provider quota and account selection

## [0.6.7](https://github.com/DecapodLabs/pincher/compare/v0.6.6...v0.6.7) - 2026-12-27

### Fixed

- *(deps)* upgrade embedded decapod_kernel to =0.205.0

## [0.6.6](https://github.com/DecapodLabs/pincher/compare/v0.6.5...v0.6.6) - 2026-12-27

### Other

- Merge remote-tracking branch 'origin/main' into agent/readme-disclosure/docs_01maw5p6ntbb9t3x-public-readme-scope
- *(readme)* align v0.6.4 / Decapod v0.204.2 versions and document v1 scope boundaries

## [0.6.5](https://github.com/DecapodLabs/pincher/compare/v0.6.4...v0.6.5) - 2026-12-27

### Other

- *(decapod)* cut over pincher state to Memoria sidecar (pincher.decapod) ([#68](https://github.com/DecapodLabs/pincher/pull/68))

## [0.6.4](https://github.com/DecapodLabs/pincher/compare/v0.6.3...v0.6.4) - 2026-12-27

### Fixed

- *(deps)* upgrade embedded decapod_kernel to =0.204.2 ([#80](https://github.com/DecapodLabs/pincher/pull/80))

## [0.6.3](https://github.com/DecapodLabs/pincher/compare/v0.6.2...v0.6.3) - 2026-12-27

### Fixed

- *(deps)* upgrade embedded decapod_kernel to =0.204.1

## [0.6.2](https://github.com/DecapodLabs/pincher/compare/v0.6.1...v0.6.2) - 2026-12-27

### Fixed

- *(deps)* upgrade embedded decapod_kernel to =0.204.0 ([#76](https://github.com/DecapodLabs/pincher/pull/76))

## [0.6.1](https://github.com/DecapodLabs/pincher/compare/v0.6.0...v0.6.1) - 2026-12-26

### Fixed

- *(deps)* upgrade embedded decapod_kernel to =0.203.5 ([#72](https://github.com/DecapodLabs/pincher/pull/72))
- *(ci)* classify cascade/deps-upgrade pin-only PR diffs fail-closed
- *(release)* raise macos-15 asset timeout to 60m and add rust-cache

### Other

- release v0.6.0

## [0.6.0](https://github.com/DecapodLabs/pincher/compare/v0.5.0...v0.6.0) - 2026-12-26

### Added

- *(cli)* elevate direct human-facing CLI with Celestial Atelier presentation
- *(release,ci)* automate release-plz cuts, macOS assets, and cross-repo dependency cascade
- *(observation,metering)* portable bounded session observation, truthful resource receipts, and opt-in GenAI OTLP adapter ([#60](https://github.com/DecapodLabs/pincher/pull/60))
- *(ui,kernel)* unmistakable active dispatch target ([#58](https://github.com/DecapodLabs/pincher/pull/58)) and decapod 0.199.0 upgrade ([#56](https://github.com/DecapodLabs/pincher/pull/56)) ([#59](https://github.com/DecapodLabs/pincher/pull/59))

### Fixed

- *(ci)* gate release-only PRs cleanly without CHANGE_EVENT push spoof
- *(release)* remove tracked Cargo.lock from .gitignore for release-plz
- *(serve)* install SIGTERM handler before emitting readiness banner
- *(test)* send SIGTERM via sh builtin and reap serve child via RAII guard
- *(kernel)* anchor SESSION_REQUIRED recovery to repo_root for Decapod 0.201.2
- *(kernel,orchestration,release)* resolve remote base ref, upgrade decapod_kernel 0.201.2, refresh model catalog, prep v0.6.0
- *(clippy)* resolve clippy -D warnings in session observation and metering ([#60](https://github.com/DecapodLabs/pincher/pull/60))

### Other

- *(governance)* bind post-merge spec reviews to 371b1d9 diff fingerprint
- *(merge)* reconcile with origin/main (PR #66) and refresh release-cascade governance
- *(governance)* bind final spec reviews and test proof to reconciled diff
- *(specs)* refresh managed manifest after proof contract digest reconciliation
- *(governance)* reconcile proof contract digests for release and cascade workflows
- *(kernel)* upgrade embedded decapod_kernel to =0.203.0 for v0.6.0 release
- *(bounded_intent)* pin -b main on bare origin init and clone for Linux CI
- *(proof)* monotonically raise cargo-test timeout_seconds to 3600 for Decapod 0.201.2 suite
- *(readme)* soften confinement wording, reconcile crate pin vs repo governance version, and add Quick Start build step
- Rewrite Pincher README front door, fix adapter status, and sync v0.201.0 badge
- *(validate)* pin Decapod release install from AGENTS.md with sha256 verification ([#60](https://github.com/DecapodLabs/pincher/pull/60))
