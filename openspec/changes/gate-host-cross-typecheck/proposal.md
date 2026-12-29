# Typecheck thegn-host for macOS and Windows in the integration gate

The gate that runs before land, `just release-gate`, compiled `thegn-host` only
for the machine it ran on. On a Mac no `cfg(windows)` arm was compiled, and on
Linux no `cfg(target_os = "macos")` arm was. The alpha.179 macOS release failed
on exactly such an error.

## Scope

- Add `just check-host-cross`, which typechecks `thegn-host --all-targets` for
  `aarch64-apple-darwin` (natively, on a Mac) and `x86_64-pc-windows-gnu`, and
  run it from `just release-gate`.
- Fail, rather than skip, when a target has no toolchain. A caller that checks a
  target in another job names it in `THEGN_CROSS_COVERED_ELSEWHERE`.
- Let `THEGN_CROSS_STRICT=1` turn a skipped macOS or Windows leg of
  `just check-cross` into a failure, and set it in CI.
- Export the mingw cross compilers in the macOS dev shell too.

Out of scope: compiling Linux-only `cfg` arms from a gate that runs on a Mac.

Source: Linear THE-4084.
