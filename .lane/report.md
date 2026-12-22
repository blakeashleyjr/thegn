Verdict: done

## Fixed

- `crates/thegn-host/src/merge_cleanup.rs`: OCI inspect output now must contain exactly one terminated record per ID returned by `ps`; `oci_inspect_parser_rejects_container_count_mismatches` covers omitted and surplus records.

## Findings

None.

## Checked

- Read `AGENTS.md`, all of `crates/thegn-host/src/merge_cleanup.rs`, its callers in `merge_lifecycle.rs` and `merge_sweep.rs`, and the full focused parser/runtime tests in `merge_cleanup_tests.rs`.
- Read `docs/help/merge-queue.md`, `docs/help/workspaces-and-worktrees.md`, and the automatic cleanup/history requirements in `openspec/specs/merge-queue/spec.md`; added an OpenSpec scenario for incomplete OCI inspection.
- Searched every workspace call to `parse_mount_sources`; updated all call sites. The parser is private and its only production caller passes the actual requested `ids.len()`.
- `git diff --check` passed. Build and tests were not run because the lane explicitly forbids them.
- Ran the required lint ratchet command. It emitted many `ERROR` lines for repository-wide stale ratchet entries and unrelated existing conditions (including `ignored-result`, `db-open`, `api-bypass`, and other ratchets); no emitted error named files changed by this lane. The command ended with `ratchets-done`, but the ratchets did not pass cleanly.
- Static compile review found no unresolved signatures or call sites. Compilation remains unverified because build commands are prohibited.

## Deliberately not done

- Did not repair unrelated repository-wide ratchet failures; they concern numerous untouched files and stale ratchet inventories outside this issue's scope.
- Did not run tests or builds, as instructed.
