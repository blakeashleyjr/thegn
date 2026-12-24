# Tasks

- [x] Share the instance environment variable contract and pure resolver in
      `thegn-core`.
- [x] Resolve stable and dev paths and bind config/state roots in the host.
- [x] Separate selected-binary execution from `instance exec` command argv.
- [x] Apply credential cleanup and safe no-shell handoff.
- [x] Update CLI and hook documentation.
- [ ] Add and run public entry-point subprocess coverage for routing, launch
      failures, and schema mismatch.
- [ ] Add root marker, mixed-pair, UUID, legacy adoption, profile and socket
      identity coverage; keep refusal paths free of DB and crash-report writes.
- [ ] Exercise doctor coherence output for agreeing and refused roots without
      opening an incoherent database.
- [ ] Verify selector re-exec and isolated smoke entry points with explicit
      instance identity and platform-correct roots.
- [x] THE-4033: build pane, agent, Lead and hook environments from the
      allowlist plus the selected instance, scrubbing every routing variable
      from inherited and overlay inputs.
- [x] THE-4033: restore the instance after rc files at the shell entry point
      (wrapped shells, `-c` scripts, bash, zsh, fish) without exporting host
      authority to remote or confining launchers.
- [ ] THE-4033: verify with a daemon-launched dev pane whose rc resets state
      and `PATH` (`thegn doctor --json`, `command -v thegn`), and with the
      agent-spawn child environment under stable and dev.
