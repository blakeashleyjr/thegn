Verdict: partial

## Changes

- `crates/thegn-core/src/lane_feeder.rs`: Added configured status and title-regex filters, restricted prefix matching to the issue key, treated blockers as resolved only when their identities are supplied as terminal, applied configured sort keys, used `IssuePriority`'s derived ordering, and changed default recency to descending issue number. Existing body sanitization is unchanged.
- `crates/thegn-core/src/lib.rs`: Moved `lane_feeder` before `lanes` in rustfmt order while keeping the `lanes` comment attached to `lanes`.
- `openspec/changes/lane-feeder/proposal.md`: Updated scope and design goals to reflect the complete feeder outcome and current incomplete state.
- `openspec/changes/lane-feeder/specs/lanes/spec.md`: Updated candidate and default ordering requirements and added requirements for durable feeds, single-pass rendering, dependencies, follow-ups, and bounded refill.
- `openspec/changes/lane-feeder/tasks.md`: Marked the implemented pure policy work and tracked the remaining provider, persistence, CLI, refill, control API/MCP, docs, and regression work.
- `.lane/commit-msg.txt`: Wrote the fix-up Conventional Commit message for this pass. This path is excluded from Git by the repository's `.git/info/exclude`.

## Tests added

- `only_terminal_blocker_identities_allow_a_candidate`: proves open blocker identities exclude a candidate while a known terminal blocker identity permits it.
- `candidate_filters_apply_prefix_labels_status_and_limit`: proves key prefix filtering cannot be bypassed by an opaque ID suffix, label rules apply independently, status filtering applies, and the cap is applied after selecting from multiple eligible candidates.
- `configured_order_uses_issue_number_and_accepts_nondefault_order`: proves priority is honored within a launch group, default recency follows issue number despite conflicting update timestamps, and a nondefault order is accepted.

Existing test `candidates_sort_launch_then_priority_then_newest_issue_number` now covers launch label and priority behavior with issue-number recency. Existing body sanitizer coverage remains in `issue_body_strips_terminal_controls_and_caps_characters`.

Tests and builds were not run, as required by the lane brief. `rustfmt` ran on the changed Rust files, `git diff --check` passed, and the requested ratchet script printed `ratchets-done` with no `ERROR` lines.

## Compile and correctness uncertainty

- `crates/thegn-core/src/lane_feeder.rs:44-67`: The new `Regex::new(...).transpose()` path and `Option::is_none_or` filter have not been compiled. Invalid title regexes currently yield no candidates as a fail-closed policy.
- `crates/thegn-core/src/lane_feeder.rs:104-149`: The sort-key parser is intentionally small and has not been compiled or run. Unknown keys compare equal and fall through to the issue-key tie breaker; configuration validation for supported order keys is not wired here.
- `crates/thegn-core/src/lane_feeder.rs:38-47`: Callers must supply the set of terminal blocker identities. The host/provider path that fetches and resolves those identities is not implemented in this pass.
- `crates/thegn-core/src/lane_feeder.rs:261-279`: The blocker regression exercises core policy only; it does not establish that the current Linear adapter retrieves blocker relations.

## Deliberately not implemented

- Durable `lane_attempts` and `lane_holds` tables, transactional queue coordination, branch discovery, and `fleet lanes hold|release|holds` are not implemented.
- Template rendering, the built-in/default brief, configured guard loading, `fleet lanes feed --dry-run`, real feeding, and dry-run no-mutation coverage are not implemented.
- Repo-bound paged issue fetching and the THE-2896 Linear relation pagination fix are not included. The checked-out `crates/thegn-svc/src/issue/linear.rs` currently omits blocker relation fields; the referenced `3f893d6cc2` implementation is not applied in this worktree.
- Team/key configuration integration, dependency lane bases, rejected-lane findings, follow-up passes, bounded runner refill, Lead control API, and MCP tools are not implemented.
- Help and CLI documentation for feed/hold commands are not added because those commands do not exist in this partial pass.
- The requested 450-issue fake-provider pagination regression and persistence/feed/follow-up tests are not added because their host/service integration paths are absent.
