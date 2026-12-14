# Proposal — THE-3480 parity capture bounds and perf parity

Local worktree parity no longer loads unbounded untracked content or tracked
diff output into host memory. Fingerprints stream untracked files and spool the
tracked diff to disk; accepted patches are loaded once. Each upload artifact is
capped at 256 MiB to fit the provider file-write limit, with a named refusal
before loading an oversized artifact. A worktree with an unborn HEAD captures
staged files as a patch against the empty tree and untracked files as a tar.
Replay requires provisioning to have prepared a repository checkout through an
origin clone or bundle seed. The provisioning warning for a failed parity step
shows the whole cause chain.

Perf accounting follows the `THEGN_LOG` directive level for `thegn::perf`
(`thegn::perf=off` keeps it off), runtime worker identity is recorded whenever
a worker parks, and the thread census CPU rate is user plus system time.

Owner: THE-3480 (HUNT-host-144 follow-ups).
