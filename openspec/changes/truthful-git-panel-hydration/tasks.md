# Tasks — truthful Git panel hydration

- [x] Propagate merge-state and upstream read failures while preserving
      expected absence as a successful empty observation.
- [x] Keep external Git flow state on an unknown merge-state read.
- [x] Preserve the branch cache after a failed refresh and retain last-known
      header fields on transient read failures.
- [x] Render dim stale or unavailable markers for failed header and stash
      reads.
- [x] Cover absent versus failed reads, cache retention, and unknown-flow
      behavior with regression tests.
- [ ] Keep bridged glyph reads within the five-command `exec.batch` limit by
      sharing one porcelain-v2 status observation for branch, counts, and rows
      (lane THE-375 version not integrated: base reworked bridged glyph reads).
- [ ] Validate porcelain-v2 branch headers and paired upstream/count records;
      reject malformed or unavailable observations.
- [x] Reject dangling or non-regular local `.gitmodules` entries and require
      a valid selected worktree before reporting absence.
- [ ] Add real bridge-protocol coverage for minimum and maximum glyph batches,
      per-command failures, and preservation of successful sibling fields.
- [ ] Preserve probe failures from `glyph_base` separately from a confirmed
      absent base, and inject direct CLI upstream config execution failures.
- [ ] Exercise staged `.gitmodules` and gitlinks, genuine absence, and execution
      or protocol failures on bridge, SSH, and provider backends.
- [ ] Preserve typed ancestor/log failures through preview and submodule-state
      enrichment; show a stale/unavailable state while retaining known rows.
- [ ] Fence the entire panel fan-out with worktree identity plus HEAD, index,
      and sequencer generations for local and remote worktrees; retry within a
      budget or publish stale data with age and sanitized diagnostics.
- [ ] Add deterministic fan-out mutation and per-read fault coverage, including
      an active editor and a large-worktree budget case.
- [ ] Probe all sequencer candidates with typed outcomes, including inaccessible
      bridge markers, before selecting a displayed kind.
- [ ] Verify mutation preflight integration from THE-372 and THE-374. Existing
      evidence: `failed_branch_fetch_does_not_poison_shared_cache`,
      `external_flow_mirror_skips_unknown_merge_state`, and
      `unreadable_bisect_log_is_an_error_not_absence`.
- [ ] Complete live bridge/SSH/provider verification on supported runners.
- [ ] Run the remote Rust verification gates.

## Remaining acceptance scenarios

- An upstream configured in porcelain-v2 without a `branch.ab` count is
  unavailable, while an absent upstream and zero counts remain distinct valid
  observations. Invalid configuration and failed command execution stay errors.
- A staged `.gitmodules` and staged gitlink are visible before commit; genuine
  absence is empty only after the selected worktree is verified. Dangling links,
  missing checkouts, and remote protocol failures remain errors.
- Failed ancestor, log, or enrichment reads retain prior rows and render an
  uncertainty marker. A successful non-ancestor result remains a valid summary.
- A worktree, HEAD, index, or sequencer mutation during fan-out cannot publish
  a fresh coherent snapshot or drive external flow synchronization from mixed
  generations.
- Each bridge batch stays within five commands for both absent-base/no-submodule
  and resolved-base/recursive-submodule combinations, while an upstream command
  failure does not erase sibling results.
