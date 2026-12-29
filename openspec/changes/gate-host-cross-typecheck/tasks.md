# Tasks

- [x] Add `just check-host-cross` and run it from `just release-gate`
- [x] Add `THEGN_CROSS_STRICT` to `just check-cross`
- [x] Export the mingw cc, c++ and ar on every dev-shell system
- [x] Wire both variables into the CI jobs
- [x] Add the routine `check-host-darwin` CI job and `just check-cross-gate`
      (used by `just ci`); pass `--target aarch64-apple-darwin` explicitly
- [x] Cover the recipes in `packaging/tests/test_justfile_release_recipes.py`
- [ ] On a Mac, confirm `just check-host-cross` passes in `nix develop` and
      fails for a planted type error in each of `platform/unix.rs` and
      `platform/windows.rs`
