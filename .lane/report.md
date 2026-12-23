Verdict: partial

## Changed files

- `test/ratchet.sh`: scans complete const declarations, including qualified Duration types, declarations split across lines, and multiple declarations on one line. It resumes after test-only items/modules and reports git/awk scan errors before checking or rewriting pins.
- `test/policy-floors.sh`: generates floor rows from complete declarations with inline, leading, and trailing multiline tags. Scan errors abort before the docs fragment is rewritten.
- `test/ratchet-count-test.sh`: adds regression cases for test-only declarations followed by production declarations, qualified and multiline types, `CAPTURE_LEN`, multiple declarations, empty tags, full floor values, docs roots outside policy count roots, failed scanners, and inherited Git selectors.
- `justfile`: extends the matcher to `core::time::Duration` and scans `crates` plus `gui` for floor documentation while keeping policy count roots scoped.
- `test/policy-const-ratchet.txt`: reseeded the per-file baseline using the corrected declaration scanner.
- `docs/help/configuration.md`: regenerated the floors fragment.
- `delivery/index.json` and `delivery/issues.json`: registered `add-policy-const-ratchet` and THE-3963 as delivered-awaiting-archive, consistent with the completed OpenSpec tasks.
- `.lane/commit-msg.txt`: replaced the stale deleted commit message with the fix-up message for this pass.

## Tests added

- `ratchet-count-test.sh` self-test cases: prove test-only static items and test modules do not hide subsequent production consts; qualified and multiline types and same-line declarations count; `CAPTURE_LEN` does not match the CAP token; an empty tag alone does not exempt a constant; multiline trailing floor tags and changed initializer values appear in generated docs; a floor in `crates/thegn-core/src` is included; failed scanners preserve both pin and docs files; inherited Git selectors do not alter the caller repository/index.

No Cargo build or test command was run. The required lightweight lint ratchet script was run, but it printed many `ERROR` lines from existing unrelated gates (ignored-result, stale API/frontend ratchets, tracked-ignore checks, and other entries). The scoped policy count ratchet reported clean. `bash -n` passed for the three changed shell scripts.

`python3 -B scripts/delivery_state.py validate` still reports pre-existing repository-wide delivery failures, including missing active change entries, unknown project ownership, expired archive windows, and unrelated issue/change mismatches. It did not report the new add-policy-const-ratchet entry.

## Uncertainty

- `test/ratchet.sh`: the awk scanner handles test modules by brace depth and cfg(test) items by skipping the next item. This is deliberately a lightweight source scanner; unusual Rust item syntax with braces inside strings/macros could confuse the test-module depth calculation.
- `test/policy-floors.sh`: floor rows cover the complete declaration text and trailing tags. Multiple floor-tagged declarations on a single physical line are scanned by the count scanner; the docs generator has not been exercised against that unusual layout in a runnable fixture environment.
- `test/ratchet-count-test.sh`: fixtures were added but the self-test could not be separately inspected because the required full ratchet command pipes output through `grep '^ERROR'`; no dedicated test command was run.

## Deliberately not done

- Did not repair unrelated lint ratchets or delivery ledger failures because they are outside THE-3963's scope.
- Did not run Cargo, `just`, Nix, rustc, or standalone test commands, per the lane constraint.
