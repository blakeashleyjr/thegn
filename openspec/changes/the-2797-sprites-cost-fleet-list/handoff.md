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
- Added `fleet_list_hides_down_rows_unless_all_is_set` and
  `fleet_list_parses_all_flag`.
- `rustfmt` and `git diff --check` pass locally.
- Mac bridge `cargo check -p thegn-host`, clippy, and targeted nextest could not
  ship base `036af9442000e8c4fb14b10956a5682e85f60831`; SSH reported that the
  repository could not be accessed. Direct SSH also failed because the local
  SSH config has invalid ownership/mode, and `ws-mac-1` did not resolve when the
  config was bypassed. No local build or tests were run, per the issue rules.
- CodeGraph `just graph-find row_cost` could not sync because its database was
  locked; the semantic-map MCP rejected the local daemon schema mismatch.
- Linear issue lookup was unavailable because the thegn daemon was not
  reachable.

## Remaining

Run host clippy and the three focused tests through the Mac bridge once SSH
access to `ws-mac-1` is available. Confirm whether the task's Linear handoff and
AgentMemory should be updated when the thegn daemon is reachable.
