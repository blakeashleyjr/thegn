# THE-2739 handoff

## Decisions

- Track unfinished drafts from daemon attach keystrokes only; injected input does not update the tracker.
- Hold `DaemonService::send_input` and `send_input_confined` so HTTP, Lead, and in-process producers share the same behavior. Typed attach input uses the unheld write path after recording its state.
- Keep the cap at 240 seconds maximum so the CLI's five-minute request deadline has room to complete.
- Escape/Ctrl-C draft clearing and compositor-local input tracking remain follow-up work.

## Verification

- `RUSTC_WRAPPER= XDG_RUNTIME_DIR=/tmp TMPDIR=/tmp just quick thegn-core` passed.
- `python3 scripts/delivery_state.py validate`, `git diff --check`, and targeted `rustfmt --check` passed.
- Focused `cargo nextest` runs for core and the host service test started compiling but were stopped after several minutes without producing a result in this environment. The host `just quick` attempt also remained silent during host compilation. `nix develop` could not start because the Nix fetcher lock is read-only here.

## Open questions

- Should Escape or Ctrl-C clear the tracked draft, and should local compositor keystrokes feed the daemon tracker in a later slice?
- Run `cargo nextest run -p thegn-core input_hold` and `cargo nextest run -p thegn-host direct_injected_send_waits_for_draft_quiet` in the normal development environment.
