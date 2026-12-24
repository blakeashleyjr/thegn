# Tasks

- [x] Merge `overlay.toml` over the shared config in admission capture, the
      tolerant loader, `config explain` and the theme loader.
- [x] Redirect `Config::path()` to the overlay for a second instance.
- [x] Key the keyring service on the instance.
- [x] Migrate an old dev `config.toml` in `scripts/devel-launch.sh` and report
      what was dropped.
- [x] Update `docs/help/two-instances.md`.
- [ ] Run the central gate (compile, `config_capture` and `secret` tests,
      `just test-devel-launch`).
