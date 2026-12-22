Verdict: done

## Fixed

- `crates/thegn-host/src/monitor_pipeline.rs`: removed intra-doc links to crate-private symbols and the private `roster_dirty` helper, replacing them with plain code text. No regression test was added because this is a documentation-only correction; the relevant regression check is `just doc-check`, which was not run under the lane's no-test/no-just-command restriction.

## Findings

None. I did not confirm another correctness issue in the reviewed area.

## Checked

- Read all six target modules, their nearby test modules, the `run.rs` mouse-filter and roster-sampling call sites, `FramePool`, thermal input policy helpers, and the system monitor help and OpenSpec.
- Checked mouse residue transitions and deadline handling, monitor sampler lifecycle and frame ownership, pipeline ordering and generation fencing, thermal row/history bounds and painting bounds, and container action dispatch/error handling. No additional concrete defect was established.
- `git diff --check` passed.
- The requested lint ratchet command completed and printed many `ERROR` lines for repository-wide conditions unrelated to the changed file, including stale ratchet entries and existing ignored-result/database-open findings. The command's final marker printed `ratchets-done`; the ratchets did not pass. I left unrelated files and allowlists unchanged.

## Tests added

None. The source behavior is unchanged. The doc-link check was not run because the lane prohibits running `just` or test/build commands.

## Uncertainty

- `crates/thegn-host/src/monitor_pipeline.rs`: I could not verify the `doc-check` result because it was prohibited by the lane. The edit only changes rustdoc link syntax to ordinary code formatting; it does not change Rust names or executable code.
- The ratchet output was repository-wide and heavily truncated in the tool response; the visible errors included stale entries across multiple unrelated ratchet files. No failure was attributed to `monitor_pipeline.rs` in the visible output.

## Deliberately not done

- No other code or tests were changed because no second concrete bug was confirmed.
- No OpenSpec or help text was changed because this documentation-link correction does not change user-visible behavior.
- No build or tests were run, as required by the lane constraints.
