# Upstream follow-up draft — `handle_io_err` still drops a filter child

**Status:** drafted, not submitted. Intended as a follow-up to
[gitoxide issue #2947](https://github.com/GitoxideLabs/gitoxide/issues/2947),
which was closed by [PR #2946](https://github.com/GitoxideLabs/gitoxide/pull/2946).
Blake owns posting it.

Posting to another project's tracker is an external action. The text below is
ready to paste as a comment on #2947, or as a new issue if maintainers prefer a
separate report.

---

## Suggested title

`gix-filter`: `handle_io_err` still drops a process-filter child without waiting

## Suggested body

Thanks for fixing the general `State` drop path in #2946. I checked upstream
`main` at [`2ec2b38`](https://github.com/GitoxideLabs/gitoxide/commit/2ec2b38e55a8d3b9a422616c80ad5b550139d9e5):
the `State` lifecycle docs now describe best-effort waiting on drop, but
`driver::apply::handle_io_err` still removes and drops a process entry directly
([source](https://github.com/GitoxideLabs/gitoxide/blob/2ec2b38e55a8d3b9a422616c80ad5b550139d9e5/gix-filter/src/driver/apply.rs#L307)):

```rust
pub(super) fn handle_io_err(err: &std::io::Error, running: &mut ProcessMap, process: &BStr) {
    if matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
    ) {
        running.remove(process).expect("present or we wouldn't be here");
    }
}
```

`Client` owns a `std::process::Child`, and `Child` does not wait on drop. Since
the entry is removed before it is dropped, it is no longer present for the
process-map drop fallback added in #2946 or for `State::shutdown()`. On Unix,
the failed filter can therefore remain as an unreaped zombie. This path is
particularly relevant for drivers that implement only `process`, or whose
`process` is used instead of a non-required one-shot filter.

This is separate from the general state-drop leak fixed by #2946. The thegn
worktree observed five zombies after five worktree diffs with a `cat` process
filter and `gix-filter` 0.31.0, but that fixture fails during the initial
process handshake. It does **not** isolate `handle_io_err`, which is reached
only after a client has handshaken and a later invocation hits `BrokenPipe` or
`UnexpectedEof`. A cache shutdown reaped zero of the handshake-failure
children. The same ownership bug is present at `handle_io_err`, but that path
needs its own regression test.

### Related downstream observation (not a reproducer for this path)

In a disposable repository, configure a process-only filter:

```sh
printf 'tracked content\n' > tracked.txt
git add tracked.txt
git commit -m seed
git config filter.tgtest.process cat
printf 'tracked.txt filter=tgtest\n' > .gitattributes
printf 'changed content\n' > tracked.txt
```

This downstream fixture demonstrates that handshake failure also leaves an
unreaped child, but it does not exercise the reported `handle_io_err` path. To
test that path in gix-filter, use a helper process that completes the filter
handshake, then closes its output or exits during an invocation; assert that
the removed child's process is waited on. Cover both `BrokenPipe` and
`UnexpectedEof` with focused tests of the error cleanup.

### Requested change

Please retire the client's protocol pipes and wait on its child, or transfer it
to a reaper that will do both, instead of dropping the removed client. A
regression test should exercise both `BrokenPipe` and `UnexpectedEof` cleanup
and verify that the removed child is eventually waited on.

The broader leak from dropping a populated state and its misleading lifecycle
comment appear addressed by #2946; this report is only for the still-untracked
client removed on the I/O-error path.

---

## Downstream follow-up

After a gix release includes a fix for this I/O-error path, revisit
`prefer_oneshot_filters` in `crates/thegn-svc/src/git/native_diff.rs`. It is a
real behavior choice because it gives up `delay` batching; the thegn workaround
was added to avoid the filter-child leaks. Preserve or remove it based on the
released gix behavior and diff semantics.
