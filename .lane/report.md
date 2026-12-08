# THE-2912 build gate repair

## Clippy errors

- `crates/thegn-host/src/cmd/env.rs`: `ssh` was bound by the SSH placement guard but no longer used after `down_ssh` switched to the `SshTarget` from `GitLoc::Remote`. Changed the pattern to `Placement::Ssh(_)`, preserving the SSH-only branch while removing the unused binding.

## Failing tests

- The provided gate output contains no failing test names or panic messages, so there was no test failure to diagnose or change.

## Verification and open questions

- Did not run cargo, just, nix, rustc, build, or test commands, as requested.
- No known open questions.
