Verdict: partial

## Changes

- `crates/thegn-proto/src/capability.rs`: Added `GRAMMAR_PLURAL_RESOURCES` as the reviewed vocabulary used by `grammar_violation`. Added a valid plural-resource case and invalid `status.get`, `process.list`, `address.create`, and `session.list` cases. The shrink-only allowlist remains unchanged and is still checked against all catalog violations.
- `openspec/specs/capability-catalog/spec.md`: Documented the vocabulary location and deliberate extension process. Changed grammar-gate wording from “fails the build” to “fails the catalog test.”
- `.lane/commit-msg.txt`: Replaced the stale THE-3816 message with a THE-3964 fix-pass message.

## Tests

- `grammar_accepts_and_rejects_as_specified`: Covers a plural resource with a valid verb and rejects three singular resources ending in `s` plus the singular `session` resource.
- `capability_ids_follow_the_grammar` (existing): Continues to reject new catalog violations and stale or duplicate allowlist entries under the corrected predicate.

No build or tests were run, as required by the lane brief.

## Uncertainty

- `crates/thegn-proto/src/capability.rs`: The new `GRAMMAR_PLURAL_RESOURCES.contains(&resource)` call was checked against the slice `contains` signature and should type-check for `&[&str]` and `&str`, but could not be compiled under the no-build rule.
- The resource names in the reviewed vocabulary were judged by their English plurality. No runtime or surface behavior changed.

## Ratchets

Ran the requested ratchet command. It printed many `ERROR` lines unrelated to this change, including the global tracked/ignored check, ignored-result and db-open violations, and stale entries across api-bypass, frontend-git, gui-direct-io, gui-route-literal, cli-direct-connect, and shared-frontend-io. The shared-frontend-io ratchet reports `crates/thegn-proto/src/capability.rs` as stale. I left these unrelated ratchets untouched rather than widening or rewriting their allowlists. `git diff --check` was clean.

## Scope

I deliberately left the unrelated workspace-wide ratchet errors untouched. The pre-existing grammar allowlist was not edited; the test validates it against the stricter predicate.
