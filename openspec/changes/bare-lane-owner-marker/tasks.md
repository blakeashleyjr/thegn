# Tasks

## 1. Ownership marker

- [x] 1.1 `LaneOwner` record, `LANE_OWNER_FILE`, `read_lane_owner` and `write_lane_owner` in `thegn-core` disk
- [x] 1.2 Bare-lane proof in `wt disk --lanes`: owner gone, idle past the window, no sources, locks free
- [x] 1.3 `--apply` removes a proven bare lane whole with the Cargo locks held across removal
- [x] 1.4 Tests: orphaned marker, live owner, missing marker, source-bearing and `.git` lanes, recent use, invalid creator paths
- [x] 1.5 Docs and spec delta

## 2. Follow-up (not in this change)

- [ ] 2.1 Lane creators write the marker (job or worktree id, creator path, creation and last-used times)
- [x] 2.2 Verify `worktree_id` against the worktree store, not only the creator path
- [ ] 2.3 Measure rebuild cost of a reclaimed lane (manual operator step, as before)
- [ ] 2.4 Add a production writer at the actual bare-lane directory creation path; no such creator exists in this branch yet
