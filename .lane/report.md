Verdict: implementation-ready

Fix pass, test-only change in `crates/thegn-core/src/db_tests.rs`:
- Added helper `count_commits` (commit_hook counter, same pattern as `resolve_orphan_attention_prepares_one_update`).
- `ack_attention_many_acks_and_retires_every_target_in_one_commit`: seeds a notification and a live session hand for three worktrees, acks two, asserts exactly one commit, two acks, one unread (`/wt/c`) and only hand `sc` left.
- `mark_notifications_read_many_marks_only_the_given_ids_in_one_commit`: seeds three rows, dismisses two, asserts one commit and that the remaining unread id is the third.

Unsure points: `conn_mut` is `pub(crate)` and db_tests is in-crate; the `hand(session, path, body, since)` helper signature was read at db_tests.rs:6942. Not compiled or run, per lane rules. The ratchet script was not run.
