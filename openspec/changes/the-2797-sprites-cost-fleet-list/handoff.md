# THE-2797 handoff

## Finding

Base `main` is `f6728200`. At base commit `036af944` (the issue worktree HEAD),
`env status` priced a row only from the bundled table and `[placement.price]`;
Sprites usage fallback was absent. `fleet list` rendered all `view.down` records.

## Change

`env status` now falls back to that sprite's usage API and applies the published
CPU and memory rates when the row has no explicit/static price. Fleet list now
applies the shared Sprites account usage estimate, hides down rows by default,
reports the hidden count, and accepts `--all` to show those rows. JSON reports
also omit down rows by default and expose `hidden_down` when nonzero. The
placement OpenSpec, CLI contract, and help text describe the behavior.

## Validation

- Added `sprites_usage_prices_a_warm_sprite_from_published_rates`.
- Review found and fixed the usage-error/404 fallback: an early `?` discarded
  the listed cost before `.or(listed)` could preserve it. Added
  `missing_sprites_usage_keeps_the_listed_cost`.
- Added `fleet_list_hides_down_rows_unless_all_is_set` and
  `fleet_list_parses_all_flag`.
- `rustfmt --edition 2024` and `git diff --check` pass locally.
- Mac bridge `cargo check -p thegn-host`, host clippy, and both focused nextest
  filters were attempted after the review fix. Each failed before execution:
  `macrun: could not ship base b14905a31111386b53eee7203926143309124e68 to the
Mac` (SSH says the repository could not be accessed). No local build or tests
  were run, per the issue rules.
- CodeGraph `just graph-find row_cost` could not sync because its database was
  locked; the semantic-map MCP rejected the local daemon schema mismatch.
- Linear issue lookup was unavailable because the thegn daemon was not
  reachable.

## Review

- No additional callers or match arms need updates for `fleet list --all`.
- Base `main` at `f6728200f2590cba98feee5c3c72ab0c8dedf121` does not include the
  env-status Sprites usage fallback or down-row filtering.
- The thegn daemon is unavailable, so Linear handoff and AgentMemory could not
  be updated from this session.

## Remaining

Run host clippy and the three focused tests through the Mac bridge once SSH
access to the Mac build host is available. Confirm whether the task's Linear handoff and
AgentMemory should be updated when the thegn daemon is reachable.
