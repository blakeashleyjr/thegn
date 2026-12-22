Verdict: done

## Fixed

- `crates/thegn-host/src/merge_cleanup.rs`: encoded each inspected mount source as hex and decode it before ownership checks, preventing record-ending CR trimming from changing a source path; `oci_inspect_parser_preserves_carriage_return_in_mount_source` proves a CR-suffixed target is retained and recognized as owned.
- `openspec/specs/merge-queue/spec.md`: specified refusal when OCI inspection has a record count mismatch or an undecodable mount source.
- `.lane/commit-msg.txt`: replaced the unrelated THE-111 reference with the supplied `HUNT2-bug-host-111` lane identifier.

## Findings

None.

## Checked

- Read the parser and all workspace call sites and test fixtures for `parse_mount_sources`. The production template emits hex source bytes and the parser validates even-length hexadecimal data before creating a UTF-8 path.
- Updated the existing single-record, batched, Docker separator, and runtime-probe fixtures to use the new format. The new Unix regression test creates ordinary and CR-suffixed sibling directories and verifies that the CR-suffixed target remains the parsed mount source and is reported as potentially owned.
- Build and tests were not run, as required by the lane instructions. No specific compile uncertainty identified by static inspection.
- The requested lint ratchet command was run after the changes. It emitted many repository-wide `ERROR` lines for unrelated pre-existing conditions, including stale ratchet inventories, ignored results, and database-open violations; it emitted no errors naming files changed in this pass. As the lane notes, the shell command ended with `ratchets-done`, but the ratchets did not pass cleanly.

## Deliberately not done

- Did not address unrelated repository-wide ratchet failures; they involve untouched files and inventories outside this fix pass.
