Verdict: implementation-ready

## Fixed

- `crates/thegn-core/src/placement/fleet_cost.rs`: `utc_day_start_ms(i64::MIN)` underflowed `now_ms - rem_euclid`, panicking in debug builds (and also triggered through `utc_month_start_ms`'s fallback and `today_usd`/`month_to_date_usd`); use `saturating_sub`. Test: `extreme_negative_timestamps_do_not_overflow_day_or_month_start`.
- `crates/thegn-core/src/placement/fleet_cost.rs`: `rate_for` skipped bundled region-specific flat rows (`size = ""`, `region = Some(...)`) whenever the row reported no size, returning the region-less rate or `None`; lookup now tries the region-specific empty-size row before the region-less one. Test: `region_specific_flat_rate_applies_when_size_is_absent`.
- `crates/thegn-core/src/placement/fleet_cost.rs`: `is_stopped_state` missed machine0's `paused`, `suspend`, and `errored` states (the provider's own `status_suspended`/`status_startable` treat them as needing `vm_start`), so a priced machine0 VM in those states counted as burning and could hit `max_hourly`; added the states. Test: `machine0_paused_suspend_and_errored_vms_do_not_burn` (plus direct assertions in `stopped_states`).

## Findings

### Tiny positive Sprites recent window overflows burn to infinity

- Severity: low
- `crates/thegn-core/src/placement/fleet_cost.rs:541-544`
- How it goes wrong: `SpritesAccountUsage { recent_cpu_hours: 1.0, recent_window_hours: f64::MIN_POSITIVE, ..Default::default() }` passes the finite/positive window guard, but `sprites_usd(...) / recent_window_hours` overflows to `inf`. That poisons `total_hourly`, projections, and `per_provider_hourly["sprites"]`; `provider_hourly` then maps the non-finite provider burn to `0.0`, so a `max_hourly` budget does not refuse and `admit_new` proceeds.
- Suggested fix: compute the account burn first and only add it when finite (treating overflow like an unread window), or reject/clamp non-finite burn before mutating `cost`.

## Checked

- Read `crates/thegn-core/src/placement/fleet_cost.rs` (all functions and tests), `crates/thegn-core/src/db_compute.rs::accrue_cost`, `crates/thegn-host/src/fleet_read.rs` callers/tests, `docs/help/cli.md`, `docs/help/configuration.md`, `docs/help/sprites.md`, `docs/help/vercel-sandbox.md`, `openspec/specs/placement/spec.md`, and provider status parsing in `thegn-svc` (`sprites`, `vercel`, `machine0`, `vps`).
- Verified `sprites_usd` sanitizes non-finite/negative inputs, `accrue_cost` widens subtraction to `i128`, `join`/`split_down`/`mark_unrecorded` preserve ordering and counts, `apply_budgets`/`admit_new` replace breaches and honor `warn_hourly`/`max_hourly`/epsilon, and `fleet_cost` accrual/projection math matches its docs and tests.
- No OpenSpec or help change was needed: these fixes restore the documented rate precedence, timestamp safety, and provider stopped-state semantics.
- Ratchet script was run: its errors are pre-existing unrelated stale ratchet entries and four unrelated violations outside `fleet_cost.rs`; nothing flags this file.
- Builds and tests were not run, as instructed.
- No deliberate skips beyond the unfixed low-severity finding above.
