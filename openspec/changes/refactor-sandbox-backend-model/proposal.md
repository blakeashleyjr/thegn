# Proposal: Refactor the sandbox backend model

## Why

WS02 moves sandbox backend decisions into a shared data model in W2. The move needs a reviewed behavioural contract first so that the split of `sandbox.rs`, `OciDialect`, and `EnforcementManifest` preserves existing golden-recorded behavior while making backend claims auditable.

## What Changes

- Describe each backend through one `BackendProfile` and its dialect and enforcement manifest.
- Specify the exhaustive manifest columns, including the separation between stable backend declarations and host-dependent probe overlays.
- Record the `sandbox.rs` module split and the W2 freeze window.
- Clarify that `HomeView::Denied` satisfies the sealed-home requirement.

This change records the contract only. It does not move code or change golden-recorded output.

## Impact

Roadmap: `tasks.md`, group **BB. Sandbox + remote programme**, items **763, 767, 768, 769, 770**. Programme plan: `plan/v2/WS02-sandbox-seam.md` (§§3.1, 3.2, 3.10 and WS02-P1-01), especially §§3.1, 3.2, 3.10 and WS02-P1-01.

Binding decisions: **B6** sync and archive each change at the end of the wave that completes it, rebasing MODIFIED blocks on the current spec at archive time; **B7** the WS02-only sandbox source freeze window; **B21** code-computed argv uses a `Backend` variant and vendor-CLI argv uses `Backend::Named`; **B22** the enforcement manifest has a fixed column set, with host-dependent state represented as an overlay; **B23** `HomeView::Denied` satisfies sealed-home semantics.

Affected capability: sandbox backend contract. Implementation is tracked by WS02-P1-02a through WS02-P2-08. No code, release-channel delta, or archive is part of this change.
