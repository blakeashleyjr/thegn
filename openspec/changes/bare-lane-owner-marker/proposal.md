## Why

`target/lanes/` held about 129 GiB across 17 bare Cargo target directories. Each lane has no `.git` and no `Cargo.toml`, so `wt disk --lanes` classifies every one `unknown`, `--apply` reclaims nothing, and whole-lane removal stays disabled because nothing proves who owns a lane.

## What Changes

- A bare build lane may carry an owner marker, `.thegn-lane-owner`, at its root: JSON with `creator_path`, `worktree_id`, `created_at` and `last_used_at`. `thegn-core` reads and writes it (`disk::read_lane_owner`, `disk::write_lane_owner`).
- `wt disk --lanes` proves ownership of a marked bare lane only when all of these hold: the creator path no longer exists, the marker shows no use inside the recent-activity window, the lane holds no `.git`, `Cargo.toml`, `src/` or `.rs` file, and the lane is idle with its Cargo locks free.
- `--apply` removes a proven bare lane whole, holding its Cargo locks across the removal and re-proving every check first.
- A bare lane without a marker, with an unreadable marker, or whose owner still exists stays `unknown` or `held`.
- No config key, default, or schema change. No job writes a marker yet (follow-up).

## Impact

- Specs: disk-lifecycle (delta).
- Docs: cli help page.
- Code: `crates/thegn-core/src/disk.rs`, `crates/thegn-host/src/cmd/disk.rs`.
