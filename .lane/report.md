# THE-239 gate follow-up

## Gate diagnostics

The supplied run reported no Clippy diagnostics, failing tests, panic messages,
or new smoke failures. It reported three Rust errors during the macOS typecheck.

| Diagnostic | Cause and disposition |
| --- | --- |
| `sample.rs:373`: `Cpu::cpu_usage` not found | The non-Linux sampler calls a method absent from the `Cpu` API resolved by the integration build. `sample.rs` is identical on `tg/lanes-trial` and is not changed by this lane. No lane-side fix applies. |
| `sample.rs:444`: `as_str` not found for `&OsString` | The non-Linux network iterator yields an `OsString` name, but this call uses a string method that `OsString` does not provide. This code is unchanged by THE-239 and matches `tg/lanes-trial`; no lane-side fix applies. |
| `battery.rs:261`: `State::Paused` is not covered | The current `starship-battery` state enum includes `Paused`, while the unchanged match is non-exhaustive. This file is identical on `tg/lanes-trial`; no lane-side fix applies. |

These errors are in `thegn-metrics`, outside this lane's changed paths, and are
present on the integration branch itself. The lane changes neither that crate
nor its dependency declarations, so changing those files here would address
pre-existing integration issues rather than regressions caused by THE-239.
They remain to be fixed by the owner of the metrics changes.

## Lane changes and verification

The lane changes pipeline retry evidence handling in `thegn-core` and
`thegn-host`, plus its OpenSpec notes. None of the supplied gate diagnostics
references those files. No source fix was needed for this lane based on the
provided output.

No `cargo`, `just`, `nix`, `rustc`, build, or test command was run, as
instructed. `thegn info` failed before returning worktree context because
stored hosts are unavailable, so `thegn agent-context THE-239` could not be
queried through that command.

## Open questions

- The specific replacement API for the missing `Cpu::cpu_usage` call should
  be confirmed by the metrics owner against the locked `sysinfo` version.
- The intended policy for `State::Paused` should be decided by the metrics
  owner; this report does not infer whether it should be treated as charging,
  discharging, or unknown.
