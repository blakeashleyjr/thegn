# THE-596 follow-up handoff

Date: 2026-11-30
Worktree head reviewed: `58cfb657700299b2711337cb7449f6921f82e65b`

## Decision

Keep automatic branch deletion disabled. The existing `CleanupHold::BranchRetained`
behavior preserves the source ref and landed queue evidence after physical
worktree removal. This follow-up makes the sweep message identify the reason:
automatic cleanup cannot atomically prove direct source and target ref identity.
Explicit cleanup and security defaults are unchanged.

Do not implement the interactive `update-ref` prepare/ack proposal yet. The
official [`git update-ref` documentation](https://git-scm.com/docs/git-update-ref)
states that `prepare` creates lock files for queued updates and that an
uncommitted transaction aborts when its session ends; it does not by itself
establish that locked observations prove direct-ref identity across all
supported Git versions and ref backends. The current Git `files` backend source
shows `lock_raw_ref()` locking the named ref without following symrefs, and the
`update-ref` command source reports prepare success only after
`ref_transaction_prepare()` returns. This is useful evidence for a protocol
prototype, but it does not settle other backends or supported versions. The
private canary path referenced by the issue was not present in this environment,
so that canary was not rerun.

Sources reviewed: [Git `update-ref` parser](https://github.com/git/git/blob/master/builtin/update-ref.c)
and [Git files ref backend](https://github.com/git/git/blob/master/refs/files-backend.c).

## Validation

- `git diff --check`: passed.
- `rustfmt --check crates/thegn-host/src/merge_sweep.rs`: passed.
- Review follow-up: `git diff --check` passed after removing trailing
  whitespace from this handoff; the branch hold message and its output test
  agree with the retained-hold path in `crates/thegn-host/src/merge_sweep.rs`.
- `cargo check -p thegn-host`, host clippy, and the targeted
  `report_lines_keep_every_existing_message_text` nextest run were each
  attempted through `lanes/macrun.sh`. All three stopped before shipping
  because SSH rejected `/home/blake/.ssh/config` permissions.

## Remaining

- Review Git source and supported-version/backend semantics for prepare/ack and
  direct-ref identity observation.
- Run private canaries for same-OID source/target symref replacement, missing
  and changed refs, repository replacement, lock refusal, premature EOF,
  process/pipe failure, and commit failure. Confirm failures preserve refs and
  queue evidence, and that a direct success deletes only the expected source.
- If proof succeeds, implement a bounded child/pipe lifetime, safe abort/reaper
  behavior, and tests without live branch deletion. Until then, retained source
  branches and holds are the safe behavior.
