Verdict: done

## Fixed

- `crates/thegn-core/src/placement/fleet_cost.rs`: `utc_day_start_ms(i64::MIN)` underflowed `now_ms - rem_euclid`, panicking in debug builds (and also triggered through `utc_month_start_ms`'s fallback and `today_usd`/`month_to_date_usd`); use `saturating_sub`. Test: `extreme_negative_timestamps_do_not_overflow_day_or_month_start`.
- `crates/thegn-core/src/placement/fleet_cost.rs`: `rate_for` skipped bundled region-specific flat rows (`size = ""`, `region = Some(...)`) whenever the row reported no size, returning the region-less rate or `None`; lookup now tries the region-specific empty-size row before the region-less one. Test: `region_specific_flat_rate_applies_when_size_is_absent`.
- `crates/thegn-core/src/placement/fleet_cost.rs`: `is_stopped_state` missed machine0's `paused`, `suspend`, and `errored` states (the provider's own `status_suspended`/`status_startable` treat them as needing `vm_start`), so a priced machine0 VM in those states counted as burning and could hit `max_hourly`; added the states. Test: `machine0_paused_suspend_and_errored_vms_do_not_burn` (plus direct assertions in `stopped_states`).
- `crates/thegn-host/src/remote_health_sampler.rs`: adding `errored` to the shared stopped predicate made a running machine0 VM observed as `errored` skip its probe while marking it cold, so the next running sample with a new boot ID was misreported as an idle sleep; `visit` now treats `errored` like the terminated failure states `failed` and `aborted` and does not set the idle-sleep clue. Test: `machine0_errored_vm_is_skipped_without_becoming_an_idle_sleep_clue` (samples running -> errored -> running with a changed boot ID, expects `Skipped` without a probe and a `RestartCause::Unknown` restart).
- `openspec/specs/placement/spec.md`: added the machine0 fleet-cost billing-state requirement: `paused`, `suspend`, and `errored` report zero compute burn, do not count as running, and do not block `max_hourly` admission, while transitional `stopping` and `suspending` continue to count as burn and toward admission, with scenarios mirroring the Vercel requirement.

## Findings

### Sprites recent-window burn can overflow to infinity on a subnormal window

- Severity: low
- `crates/thegn-core/src/placement/fleet_cost.rs:541-544`
- How it goes wrong: This is a pure core API input edge case; the production caller (`crates/thegn-host/src/fleet_read.rs:64-96`) computes a two-to-three-hour window from real usage, so it is not reachable from that path today. With `SpritesAccountUsage { recent_cpu_hours: 1.0, recent_window_hours: f64::from_bits(1), ..Default::default() }` the positive subnormal window passes the finite/positive guard, and `sprites_usd(...) / recent_window_hours` overflows to `inf`. (One CPU-hour divided by `f64::MIN_POSITIVE` is about `1.73e306`, finite.) That poisons `total_hourly` and projections with `inf`, while `per_provider_hourly["sprites"]` becomes `inf`; `provider_hourly` then filters the non-finite burn to `0.0`, so a `max_hourly` budget does not refuse and `admit_new` proceeds as if capped provisioning were safe.
- Suggested fix: compute each account's recent burn before folding it in and, when the quotient is non-finite, treat that recent window as unusable/incomplete so the provisioning gate refuses (matching `openspec/specs/placement/spec.md` "Sprites fleet budgets use complete recent account usage") instead of silently contributing zero; also make capped admission fail closed on a non-finite provider burn rather than `provider_hourly` mapping it to `0.0`.

## Checked

Read `fleet_cost.rs` (all functions and tests), `db_compute.rs::accrue_cost`, `fleet_read.rs` callers/tests, `remote_health_sampler.rs` `visit`/schedule and tests, `remote_health.rs::refine`, `remote_table.rs::RowState::from_provider`, machine0 status helpers, `docs/help/{cli,configuration,sprites,vercel-sandbox}.md`, and the placement/sandbox specs; found rate precedence, timestamp clamping, stopped-state classification, budget comparisons, accrual/projection math, and the Vercel/machine0 billing contracts sound, with no other in-scope issues; no deliberate skips beyond the unfixed low-severity finding, and builds/tests were not run per lane rules.
