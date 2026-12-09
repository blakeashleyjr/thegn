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

The thegn worktree resolves `gix-filter 0.37.0` with checksum
`3e0be902515f7d8039eda97acc917c9080065ba57b385291a949df68d66b6c71` in
`Cargo.lock`. The published crate archive identifies upstream commit
[`541b4db0a59644b617a8b706b83af23e0b17f7f3`](https://github.com/GitoxideLabs/gitoxide/tree/541b4db0a59644b617a8b706b83af23e0b17f7f3)
in `.cargo_vcs_info.json`; this is the source to use for the released version
([published crate](https://docs.rs/crate/gix-filter/0.37.0)). The GitHub
`v0.37.0` tag points at different source and is not a reliable citation for
what crates.io published.

The published 0.37.0 source already contains both fixes from #2946: the
lifecycle docs say to call `shutdown()` to wait for processes and describe
best-effort waiting when the state is dropped
([published lifecycle docs](https://github.com/GitoxideLabs/gitoxide/blob/541b4db0a59644b617a8b706b83af23e0b17f7f3/gix-filter/src/driver/mod.rs#L61-L70)),
and `ProcessMap::drop` waits for the child handles it still owns
([published drop reaper](https://github.com/GitoxideLabs/gitoxide/blob/541b4db0a59644b617a8b706b83af23e0b17f7f3/gix-filter/src/driver/mod.rs#L137-L143)).
However, `handle_io_err` in that same published source still removes the
client for `BrokenPipe` and `UnexpectedEof` and drops it without waiting
([published cleanup branch](https://github.com/GitoxideLabs/gitoxide/blob/541b4db0a59644b617a8b706b83af23e0b17f7f3/gix-filter/src/driver/apply.rs#L329-L336)).
The same cleanup branch is present at the separately inspected upstream commit
[`4236362454a4d97cc0e668d3515ec7423605c53a`](https://github.com/GitoxideLabs/gitoxide/blob/4236362454a4d97cc0e668d3515ec7423605c53a/gix-filter/src/driver/apply.rs#L329-L336).

The `Client` owns a `std::process::Child`; dropping the child handle does not
wait for it. Because the entry has already been removed, neither
`State::shutdown()` nor the `ProcessMap::drop` reaper can wait for it. On Unix,
an exited child can therefore remain an unreaped zombie. The published reaper
does not address a client removed before the map is dropped.

### Focused benign fixture

The downstream `filter.tgtest.process = cat` observation is not a reproducer
for this path: it fails during the initial handshake. Add the following focused
case next to the existing upstream
[`a_crashing_process_can_restart_it`](https://github.com/GitoxideLabs/gitoxide/blob/4236362454a4d97cc0e668d3515ec7423605c53a/gix-filter/tests/filter/driver.rs#L529-L575)
test. Reuse `driver_with_process()` and its `context_from_path("fail")` crash
path, which completes the version 2 handshake and crashes on the invocation.
Extend the test helper's `process` mode to write `std::process::id()` to a
`--pid-file <path>` argument before handshaking. Since the helper already reads
the first argument after `process` into `next_arg`, accept `--pid-file` there,
read the following argument from `args`, and write the PID before creating the
server handshake. Append the quoted flag and path to the test driver's process
command. Then the test addition can be:

```rust
#[cfg(target_os = "linux")]
#[test]
fn a_crashing_process_is_reaped_after_io_error() -> TestResult {
    if gix_testtools::run_in_isolated_process()? {
        return Ok(());
    }
    let temp = gix_testtools::tempfile::TempDir::new()?;
    let pid_file = temp.path().join("filter.pid");
    let mut state = gix_filter::driver::State::new(gix_command::Context {
        worktree_dir: Some(temp.path().to_owned()),
        ..Default::default()
    });
    let mut driver = driver_with_process();
    driver
        .process
        .as_mut()
        .expect("process driver is configured")
        .push_str(&format!(
            " --pid-file {}",
            gix_quote::single(pid_file.as_os_str().as_encoded_bytes().into()),
        ));

    let err = match state.apply(
        &driver,
        &mut std::io::empty(),
        Operation::Smudge,
        context_from_path("fail"),
    ) {
        Ok(_) => panic!("the helper crashes after its successful process handshake"),
        Err(err) => err,
    };
    let io_err = err
        .downcast_any_ref::<std::io::Error>()
        .expect("the process failure retains its pipe error");
    assert!(matches!(
        io_err.kind(),
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
    ));

    let pid = std::fs::read_to_string(&pid_file)?;
    assert!(
        !std::path::Path::new(&format!("/proc/{}/stat", pid.trim())).exists(),
        "the exact helper child owned by gix must be reaped after the I/O error"
    );
    Ok(())
}
```

The Linux-only `/proc` check distinguishes a reaped child from a zombie, unlike
`kill(pid, 0)`. The isolated-process guard and `TempDir` ensure the deliberately
failing pre-fix assertion leaves no child or fixture files behind when the test
process exits. This reuses the existing post-handshake crash path; it does not
test filtered-output truncation, whose errors happen after invocation cleanup.
The fixture has not been executed here. A separate `BrokenPipe` case is not
needed to show the shared removal path and can be added if maintainers want
coverage for both error kinds.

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
