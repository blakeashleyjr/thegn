# THE-2387 build gate report

## Gate findings

- **Clippy:** No errors were included in the supplied output.
- **Rust tests, panic messages, and new smoke failures:** None were included in the supplied output.
- **macOS typecheck, `sample.rs`:** sysinfo 0.40 exposes per-core CPU usage as `Cpu::usage()`, not `Cpu::cpu_usage()`. Updated the call to the current method.
- **macOS typecheck, `sample.rs`:** network interface names are `OsString`, so they do not have `as_str()`. Convert names with `to_string_lossy().into_owned()` before passing borrowed names to the aggregator.
- **macOS typecheck, `battery.rs`:** `starship-battery` 0.12 added `State::Paused`, documented as a battery stopped at its charge limit. Handle it as AC-present and cover it in the existing non-Linux state mapping test.
- **Cargo warning:** The supplied typecheck also reported the unused workspace dependency `thegn-plugin-sdk`; it was a warning, not one of the reported compile errors.

The metrics source was already present on `tg/lanes-trial` and was not part of this lane's earlier documentation-only diff. These fixes address the supplied integration gate errors.

## Verification

- Did not run build, test, `cargo`, `just`, `nix`, `rustc`, or other build-tool commands, as requested.
- Inspected the locked dependency sources locally to confirm the sysinfo and battery APIs and the meaning of `State::Paused`.
- Added coverage by extending the existing `a_charge_capped_mac_still_reads_as_on_ac` test. It was not run.

## Uncertainty

- The supplied gate excerpt listed no Clippy errors, failing tests, panic messages, or new smoke failures; no details were available to investigate in those sections.
