Verdict: done

## Fixed

- `crates/thegn-host/src/mem_watch.rs`: sampler cleanup could remove a newer target for a reused pane ID after a slow `/proc` resolution of the older PID; `stale_gone_sample_does_not_remove_replacement_pid` proves cleanup preserves the replacement PID.
- `crates/thegn-host/src/media_watch.rs` and `crates/thegn-host/src/mem_watch.rs`: replaced intra-doc links to private items with plain code text to avoid doc-check failures.

## Findings

No other confirmed correctness issue found in the reviewed code.

## Checked

Read `media_watch.rs`, `mem.rs`, `mem_watch.rs`, their in-module tests, callers in `pty_drain.rs`, `panes.rs`, and `run.rs`, plus `docs/help/media.md`, `docs/help/system-monitor.md`, and the matching media/system-monitor specs; no additional confirmed issue found. `git diff --check` passed. Tests and builds were not run as required. The ratchet script ran but reported repo-wide existing errors, including unrelated ignored-result and database-open violations and stale ratchet entries; its only target-module reports were stale `mem_watch.rs` entries in `api-bypass` and `frontend-db` ratchets.

Compile uncertainty: the added test was not compiled because this lane forbids builds/tests; its `HashMap::from` usage matches existing usage in this crate. No other specific correctness uncertainty identified.

Deliberately not changed: stale entries for `mem_watch.rs` in the `api-bypass` and `frontend-db` ratchet inventories, because those are unrelated inventory cleanup rather than this issue's code behavior. No OpenSpec or help behavior change was made for the PID cleanup fix.
