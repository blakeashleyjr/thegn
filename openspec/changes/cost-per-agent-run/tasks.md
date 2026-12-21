# Tasks

This change is the design parent for the following implementation slices.
Keep the slices in separate issue worktrees when they are assigned.

## 1. Run identity and model accounting

- [ ] 1.1 Define a stable run identity across agent launch, proxy attribution,
      harness usage updates, retries, and completion.
- [ ] 1.2 Extend proxy and harness accounting with run identity and reconcile
      duplicate usage while preserving source, token categories, and estimates.
- [ ] 1.3 Add a durable idempotent cost-event ledger and run/worktree/provider
      rollups; never persist model or tool content.
- [ ] 1.4 Cover retries, duplicate reports, unknown prices, subscription
      equivalents, invalid or scope-incompatible run attribution, isolation
      between runs sharing a worktree, direct-provider usage, and proxy
      unavailability with regression tests.

## 2. Remote compute attribution

- [ ] 2.1 Attribute Sprites and Vercel active run intervals using existing
      provider usage and price seams, while keeping idle run allocation at $0.
- [ ] 2.2 Preserve existing fleet/provider billing for idle environments and
      label partial, delayed, and estimated cost accurately.
- [ ] 2.3 Cover paused/idle/running/stopping/failed transitions and overlapping
      runs without double allocation; cover account-wide readings shared by
      multiple runs or hosts, unrelated usage, and measured versus estimated or
      unknown allocation.

## 3. Budget policy and enforcement

- [ ] 3.1 Add validated per-run, per-worktree, and per-provider caps for token,
      metered model, compute, and combined metered cost dimensions.
- [ ] 3.2 Add durable reservations and settlement so concurrent dispatch cannot
      overrun a hard cap; release reservations on dispatch failure.
- [ ] 3.3 Emit a deduplicated 80% notification and rearm it only after recovery
      below threshold.
- [ ] 3.4 Implement opt-in 100% `pause_run` and `refuse_remote_jobs` behavior at
      their safe control boundaries; warn-only remains the default.
- [ ] 3.5 Cover unknown-price hard-cap behavior and scope/window isolation.
- [ ] 3.6 Cover an active run crossing a hard cap before final settlement,
      refusal of new remote jobs while admitted jobs continue, time-based
      reservation bounds, warning rearming, and refusal when a harness-only
      path cannot enforce its configured hard cap.

## 4. Reporting and user surfaces

- [ ] 4.1 Show per-run, worktree, and provider token/model/compute totals with
      measured, estimated, unknown, and subscription-equivalent provenance.
- [ ] 4.2 Include a completed-run cost summary in the existing run receipt and
      usage/cost surfaces without blocking the event loop.
- [ ] 4.3 Publish or update the linked issue and PR summary idempotently; cover
      missing links, unsupported write seams, and retry/failure behavior.
- [ ] 4.4 Update user help and configuration docs; update config/help ratchets
      for any new keys or surfaces.

## 5. Compatibility and verification

- [ ] 5.1 Add additive schema migration and restart/older-row compatibility
      coverage; integration assigns the migration version.
- [ ] 5.2 Run focused crate checks, regression tests, OpenSpec validation,
      delivery validation, and lint ratchets in the implementation worktrees.
- [ ] 5.3 Finish with `just ci`.
