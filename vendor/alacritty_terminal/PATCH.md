# Local alacritty_terminal 0.26.0 patch (add-native-client task 3.1)

Source: crates.io alacritty_terminal 0.26.0, upstream repository
https://github.com/alacritty/alacritty (`path_in_vcs = "alacritty_terminal"`,
commit `94e7c8874e526b1e67b349d9ba30ddf81669119e` per the package's
`.cargo_vcs_info.json`), copied from the existing Cargo registry cache.
Published package SHA-256:
`bda177466b9524d59f1b12f0dd30b68696788e9992a7e959021c4a0ed96fcf59`.
The upstream Apache-2.0 license is retained in `LICENSE-APACHE`.

## Why

`thegn-term` only drives `Term` with bytes the daemon already read from the
PTY; it never opens a PTY itself. But 0.26.0 compiles its `tty`, `event_loop`
and `thread` modules unconditionally, and they pull `polling` (whose `lib.rs`
`compile_error!`s on `wasm32-unknown-unknown`), `rustix-openpty`,
`signal-hook`, `libc` and `home`. So the emulator could not build for the
browser client. 0.26.0 is the newest crates.io release (checked 2026-11-18)
and has no feature for this.

## The diff (exhaustive)

- `src/lib.rs`: `pub mod event_loop;`, `pub mod thread;` and `pub mod tty;`
  each gain `#[cfg(feature = "pty")]`. No other `.rs` file is touched; every
  other source file is byte-identical to the published package. Nothing outside
  those three modules referenced them or their dependencies (checked by grep
  and by building with the feature off).
- `Cargo.toml` (the published, normalized manifest):
  - new feature `pty = ["dep:home", "dep:libc", "dep:polling", "dep:rustix",
    "dep:rustix-openpty", "dep:signal-hook", "dep:miow", "dep:piper",
    "dep:windows-sys"]`, and `default = ["serde", "pty"]`, so a default build
    is exactly upstream's;
  - those nine dependencies gain `optional = true`;
  - the `[[test]] ref` target is removed because `tests/` (46 MiB of recorded
    reference sessions) is not vendored.
- Omitted: `tests/`, Cargo registry bookkeeping (`.cargo-ok`,
  `.cargo_vcs_info.json`), the package's independent `Cargo.lock` and the
  unnormalized `Cargo.toml.orig`. `src/`, `README.md`, `CHANGELOG.md` and
  `LICENSE-APACHE` are otherwise unchanged.

Verified: with default features the crate's 132 unit tests pass; with
`--no-default-features` it checks for `wasm32-unknown-unknown` and its 130
non-PTY unit tests pass.

## Who uses which half

`thegn-term` depends on it with `default-features = false` (no `pty`, no
`serde`) and is the only crate allowed to depend on `alacritty_terminal`
(`crates/thegn-core/tests/crate_boundaries.rs`). Both the root workspace and
the `gui/` workspace carry the same `[patch.crates-io]` entry, and
`nix/source.nix` allowlists this directory.

## Exit condition

Drop this vendor copy (and both `[patch.crates-io]` entries and the
`nix/source.nix` root) when a crates.io alacritty_terminal release lets a
consumer build without the PTY layer — an upstream feature equivalent to `pty`,
or a split crate. Re-evaluate at every alacritty_terminal release after 0.26.0;
upgrading means re-copying the release and re-applying the three `cfg`
attributes and the manifest feature, then re-running `cargo check --target
wasm32-unknown-unknown -p thegn-term` and `cargo nextest run -p thegn-term`.
