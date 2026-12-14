# Proposal — THE-3480 parity capture bounds and perf parity

Local worktree parity no longer loads unbounded untracked content into host
memory: the coherence fingerprint streams each untracked file into its hash,
and each upload artifact (commit bundle, tracked patch, untracked tar) is capped
at 512 MiB and refused with a named reason before it is read. A worktree whose
branch has no commits yet (unborn HEAD) captures its staged files as a patch
against the empty tree and its untracked files as the tar instead of failing.
The provisioning warning for a failed parity step shows the whole cause chain.

Perf accounting follows the `THEGN_LOG` directive level for `thegn::perf`
(`thegn::perf=off` keeps it off), runtime worker identity is recorded whenever
a worker parks, and the thread census CPU rate is user plus system time.

Owner: THE-3480 (HUNT-host-144 follow-ups).
