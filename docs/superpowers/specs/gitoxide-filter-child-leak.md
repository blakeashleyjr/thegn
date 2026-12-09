# Upstream follow-up draft — `handle_io_err` still drops a filter child

**Status:** drafted, not submitted. Blake owns posting it.

The existing issue [#2947](https://github.com/GitoxideLabs/gitoxide/issues/2947)
was closed with [PR #2946](https://github.com/GitoxideLabs/gitoxide/pull/2946),
which addressed the general state-drop path. This follow-up can be posted on
the closed issue or opened separately at maintainer discretion.

---

## Suggested title

`gix-filter`: wait for process-filter child removed by `handle_io_err`

## Suggested body

The thegn worktree resolves `gix-filter 0.37.0`. In that release,
`driver::apply::handle_io_err` removes the process client from `running` for
`BrokenPipe` and `UnexpectedEof`, then drops the removed value without waiting
([source at v0.37.0](https://github.com/GitoxideLabs/gitoxide/blob/v0.37.0/gix-filter/src/driver/apply.rs#L200-L206)).
The same removal is still present on upstream `main`
([source](https://github.com/GitoxideLabs/gitoxide/blob/main/gix-filter/src/driver/apply.rs#L307-L314)).

The `Client` owns a `std::process::Child`; dropping the child handle does not
wait for it. Because the entry has already been removed, neither
`State::shutdown()` nor the best-effort state-drop reaper added in #2946 can
wait for it. On Unix, an exited child can therefore remain an unreaped zombie.
The current `main` state-drop fallback does not address a client removed before
the map is dropped.

The state lifecycle comment is also still misleading in the released 0.37.0
source: it says closing stdin/stdout means nothing else is needed after drop
([source](https://github.com/GitoxideLabs/gitoxide/blob/v0.37.0/gix-filter/src/driver/mod.rs#L61-L74)).
The updated lifecycle documentation on `main` correctly says callers should
call `shutdown()` to wait for processes
([source](https://github.com/GitoxideLabs/gitoxide/blob/main/gix-filter/src/driver/mod.rs#L56-L65)).

### Focused benign fixture

The downstream `filter.tgtest.process = cat` observation is not a reproducer
for this path: it fails during the initial handshake. A focused regression
fixture should launch a small helper process that completes the version 2
filter-process handshake, advertises `clean`, and accepts one invocation. On
that invocation, have it write an incomplete packet-line length to stdout and
exit. The resulting `UnexpectedEof` reaches `handle_io_err` after a successful
handshake. A companion case can close stdin before consuming a sufficiently
large input to exercise `BrokenPipe`.

The test should verify that the removed child's PID has been reaped after the
error. Keep the helper short-lived and local; no network or external service is
needed. Cover both error kinds if the test harness can trigger them reliably.

### Requested change

Wait for the removed client's child (after closing its protocol pipes), or
transfer the child to a reaper, instead of dropping it. Add a regression test
for the post-handshake I/O-error cleanup. Please also keep the state lifecycle
comment clear that closing pipes makes the child exit but does not itself wait
for it.

---

## Downstream follow-up

After a gix release includes a fix for this I/O-error path, revisit
`prefer_oneshot_filters` in `crates/thegn-svc/src/git/native_diff.rs`. It is a
behavior choice because it gives up `delay` batching; the thegn workaround was
added to avoid filter-child leaks. Preserve or remove it based on the released
gix behavior and diff semantics.
