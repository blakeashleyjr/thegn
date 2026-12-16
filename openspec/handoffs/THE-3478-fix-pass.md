# THE-3478 reviewer fix-up handoff

Base implementation commit: `1d53aafead5a1115e7ada6f543b1ffa20ec744f7`.
The current fix-up is intentionally uncommitted under the lane instruction.

## Regression coverage added or updated

- `opening_with_cached_proxy_spend_shows_it_without_accounts` exercises `open_usage` and verifies cached spend is on its first frame with no accounts.
- `disabled_proxy_discards_a_spend_result_from_an_in_flight_poll` verifies stale spend results are discarded after proxy disable.
- `disabling_proxy_refresh_clears_spend_from_open_overlay` verifies an open overlay loses the spend block after the disabled state is applied.
- `proxy_spend_shows_even_with_no_usage_accounts` now checks rendered cost and compact input/output totals at Normal 30-column width (27-column body).
- `cache_evicts_the_least_recently_used_snapshot` deterministically promotes the entry the old HashMap-order policy would choose, then checks it survives while the actual LRU entry is evicted.
- `panel_caches_evict_the_least_recently_used_worktree` does the same for header and list caches. Both cache test modules now serialize their tests and reset shared state per test.

## Verification

- Local build/test commands were not run because the lane forbids them.
- The exact ratchet script completed with `ratchets-done` and no `ERROR` lines.
- `git diff --check` passed.
- The integration-gate `thegn-host` suite result and alpha.173 spend-test retry outcome were absent from the supplied review and local state. They remain an open evidence request; no outcome is claimed here.

## Behavior and decisions

- Spend is visible on first open with no accounts, is dropped on reload disable, and is rejected from refreshes that complete after disable.
- The block requires both `[model_proxy] enabled = true` and `[usage] enabled = true`.
- The display follows the existing seven-day aggregate rollup: total cost, requests and input/output tokens, plus at most three route costs at full width.
- No issue scope was deliberately dropped. The requested integration-gate evidence could not be supplied without its missing result.

## Handoff location

`just agent-context THE-3478` printed `/home/blake/.local/state/thegn/worktrees/399974a6d572fc465f473e947bf93322d69e7a21e3a0c4ef041b8c35bc5c3a13/pipeline/THE-3478/`, but creating it failed with `Read-only file system`. This repository handoff is the fallback.

## AgentMemory

Saved `mem_mxq2yszo_8aae4e048616` under `project=thegn`, citing base commit `1d53aafead5a1115e7ada6f543b1ffa20ec744f7` and source paths `crates/thegn-host/src/detail/usage_dash.rs`, `crates/thegn-host/src/panel/sections/usage.rs`, `crates/thegn-host/src/panel_git_cache.rs`, `crates/thegn-host/src/panel_header_cache.rs`, `crates/thegn-host/src/run.rs`, `docs/help/ai-usage.md`, and `openspec/specs/model-proxy/spec.md`. Add the fix-up commit hash to AgentMemory after the integrator commits this pass.
