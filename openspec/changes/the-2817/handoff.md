# THE-2817 handoff

Base checked: `origin/main` at `2a7f8d358534213e17a7938502a36d99b483837f`; worktree base commit: `eb18fa18d7d31975e278dbc96c32920a8f428893`.

## Changes

- `crates/thegn-host/src/cmd/doctor_remote.rs`: include SSH placements in `remote_live`, with no provider ledger or warm pool.
- `test/remote-parity.sh`: construct an SSH exec prefix from the selected environment's SSH config, use it for harness commands, and skip provider ledger teardown for SSH. `--fill-spare` remains unsupported for SSH.
- `test/remote_parity_tui.py`: allow the isolated unique prompt marker at the end of a rendered prompt row that also contains cwd text.
- `openspec/specs/sandbox/spec.md`: record SSH parity preflight and bridge behavior.

The main harness self-test now exercises its SSH command prefix with a fake `ssh`; the fake target is local to the test and does not contact a host.

## Verification

- `python3 -I test/remote_parity_tui_test.py`: PASS, 20 tests.
- `bash test/remote-parity-startup-test.sh`: PASS.
- `bash -n test/remote-parity.sh`, `rustfmt --check crates/thegn-host/src/cmd/doctor_remote.rs`, and `git diff --check`: PASS.
- Mac bridge `cargo check -p thegn-host`: BLOCKED before command execution. The bridge first rejected the existing SSH config's mode `777`; retrying with a private temporary copy passed that check but the host alias could not resolve in this environment (`Temporary failure in name resolution`). Clippy and the targeted Rust test are consequently not run.

## Open

- Run the required Mac bridge check, clippy, and targeted `doctor_remote` test once the build host is reachable. The issue lookup and Linear handoff could not be updated because the local thegn daemon is not reachable; AgentMemory write tools are not available in this session.
