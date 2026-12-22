Verdict: implementation-ready

## Changes
- `crates/thegn-core/src/db_notification.rs`: new inherent `impl Db` block with `mark_notifications_read_many(&[i64])` and `ack_attention_many(&[(String, String, Option<i64>, Episode)])`. Both use `Db::transaction`, which joins an existing transaction.
- `crates/thegn-host/src/actions.rs`: `mutate_notifications_many` and `ack_attention_many` call the batch methods once, results still ignored (best-effort cache writes).
- `crates/thegn-core/src/db_tests.rs`: two tests.

## Tests
- `ack_attention_many_acks_and_retires_every_target_in_one_call`: two acks stored, the targeted worktrees' rows read, the third left unread.
- `mark_notifications_read_many_marks_only_the_given_ids`: only the given id is marked read.

## Uncertain
- Behaviour change: a failing statement now rolls back the whole batch, where before each statement failed alone. Acceptable for a cache.
- db_tests.rs: assumes `db()` and `put_notification(kind, issue, msg, path)` as used by the neighbouring test; `Episode` is `u64`, so `1u64` is right.
- Not compiled. The lint ratchet command was blocked by the sandbox's permission check, so it was NOT run; the primary should run it.

## Not done
- No new trait methods on `NotificationStore`; inherent methods avoid touching other implementors.
