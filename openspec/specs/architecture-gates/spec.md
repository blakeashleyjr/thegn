# architecture-gates Specification

## Purpose

The invariants that keep thegn portable and plugin-friendly — platform code in platform modules, colors and glyphs through the capability chokepoints, vendor CLIs behind their seam, a never-polling idle loop, deliberate ignored results — are enforced by shrink-only ratchets and lint guards rather than by convention. This spec is the ratchet mechanism and the invariant → gate mapping.

## Requirements

### Requirement: Invariants are enforced by shrink-only ratchets

Every architectural invariant the project documents SHALL have a named gate that runs in `just lint` or `just test`. A ratchet gate MUST hold a committed allowlist of the files currently violating the invariant, MUST fail when a file not in the allowlist violates it, MUST fail when an allowlisted file no longer violates it (stale entry), and MUST offer a single regeneration switch. Allowlists only shrink.

Every `unsafe { ... }` block and `unsafe impl` in the scanned Rust source trees SHALL have a nearby `// SAFETY:` comment explaining its soundness, or its file SHALL be pinned in the corresponding `test/safety-comment-<crate>-ratchet.txt` allowlist. The gate scans code with comments stripped, recognizes the comment within six lines above the unsafe site (or on its line), and regenerates through `just ratchet-update`.

#### Scenario: New violation fails

- **WHEN** a `#[cfg(unix)]` is added to a file outside `platform/` that is not in `test/platform-cfg-ratchet.txt`
- **THEN** `just test` fails naming the file and the allowlist

#### Scenario: Paid-down debt must be recorded

- **WHEN** the last platform cfg is removed from an allowlisted file
- **THEN** the ratchet fails until that file's entry is deleted

#### Scenario: Regeneration rewrites the allowlist

- **WHEN** the ratchet runs with its update switch set
- **THEN** the allowlist is rewritten to the current violating set, preserving its header comment

#### Scenario: Undocumented unsafe code fails unless already pinned

- **WHEN** an `unsafe { ... }` block or `unsafe impl` without a nearby `// SAFETY:` comment is added to a scanned source file
- **THEN** the safety-comment ratchet fails and names the file and allowlist

### Requirement: Crate dependency boundaries are enforced

A test over every workspace member's manifest SHALL assert that `tokio`, `termwiz`, `portable-pty`, `reqwest`, `axum`, `alacritty_terminal` and `gix` are direct dependencies only of their declared owner crates, that `thegn-core` carries none of them, and `cargo deny` SHALL ban `vt100` and `russh` outright.

The dependency-boundary test SHALL inspect members of both the root and GUI
workspaces. It SHALL reserve `wgpu` for `thegn-gfx` and `thegn-gui`, `winit`
for `thegn-gui`, `cosmic-text` for `thegn-gfx`, and `web-sys` for the wasm
`thegn-client`.
Resolved `serde`, `serde_json` and `tokio` versions SHALL agree across the two
workspace lockfiles.

#### Scenario: Core gains a runtime dependency

- **WHEN** `tokio` is added to `crates/thegn-core/Cargo.toml`
- **THEN** `just test` fails naming the crate and the owner list

### Requirement: Dependency adoption is audited and recorded

The repository SHALL gate its dependency tree with `just deps-audit`
(`cargo deny check` followed by `cargo machete`, as defined at
`justfile:455-462`; included by `just ci` and the dedicated CI job). Its policy
is `deny.toml`: vulnerability advisories fail unless ignored with a documented
reason and exit condition; unmaintained, unsound, and notice advisories retain
their configured severity; licenses outside the allowlist fail; wildcard
requirements and unknown registry or git sources are denied; duplicate major
versions warn under the documented known-splits policy. `cargo machete` SHALL
fail the gate on an unused direct dependency.

Every direct workspace dependency MUST carry a nearby rationale comment when
its presence, pin, or feature selection is not self-evident. A candidate
evaluated and rejected or deferred for adoption SHOULD have its verdict
recorded in an ADR or OpenSpec change so the question is not silently
re-asked.

The committed `THIRD_PARTY_NOTICES.md` SHALL match `Cargo.lock`. The release
train SHALL run `scripts/third_party_notices.py --check` on the admitted
immutable revision, after `cargo fetch --locked` and before any release asset
is uploaded, and SHALL fail on drift, reporting a drift message for exit status
1 and a distinct run-failure message for any other non-zero status. The
scheduled dependency audit SHALL run the same check and report drift as a
failure.

The committed `gui/THIRD_PARTY_NOTICES.md` SHALL match `gui/Cargo.lock` and
SHALL also list the fonts and other non-Cargo parts of the GUI. The scheduled
dependency audit SHALL check it with
`scripts/third_party_notices.py --check --lockfile gui/Cargo.lock`. The Android
build SHALL package it in the APK as an asset and SHALL fail when it is missing.

#### Scenario: A stale notices file fails the release train

- **WHEN** a crate is added to `Cargo.lock` without regenerating
  `THIRD_PARTY_NOTICES.md`
- **THEN** the release train fails before upload and the scheduled dependency
  audit fails, each with a drift message

#### Scenario: A stale GUI notices file fails the audit

- **WHEN** a crate is added to `gui/Cargo.lock` without regenerating
  `gui/THIRD_PARTY_NOTICES.md`
- **THEN** `just third-party-notices-check` fails with a drift message naming
  that file

#### Scenario: The Android build needs the GUI notices

- **WHEN** the APK is built and `gui/THIRD_PARTY_NOTICES.md` does not exist
- **THEN** the build fails instead of producing an APK without notices

#### Scenario: A disallowed license fails the gate

- **WHEN** a direct dependency whose license is outside `deny.toml`'s
  allowlist is added
- **THEN** `just deps-audit` fails until the dependency is removed or explicitly
  excepted

#### Scenario: An unused direct dependency fails the gate

- **WHEN** a direct dependency remains after its last use is deleted
- **THEN** `just deps-audit` fails via cargo-machete until the declaration is
  removed

#### Scenario: A new vulnerability advisory forces an upgrade or exception

- **WHEN** a RustSec vulnerability advisory affects a crate in the lock
- **THEN** `just deps-audit` fails until the dependency is upgraded or a
  documented exception with an exit condition is added

#### Scenario: A duplicate major version is surfaced

- **WHEN** a manifest change creates another major version of a crate
- **THEN** cargo-deny reports the split and the change either aligns the direct
  pin or extends the documented known-splits note

### Requirement: Nix source roots cover external Rust includes

Every `include_str!` and `include_bytes!` path in Rust sources under `crates/`
or `vendor/` that resolves outside `crates/` SHALL be covered by `nix/source.nix`:
by `roots` when shipped code includes it, or by `testRoots` when only test code
does. `testRoots` SHALL stay out of the package source, and every entry in
`roots` SHALL be included by shipped code or be a known cargo or nix input. The
Nix metadata preflight SHALL enforce this before the Cargo release checks run.
Test code is any item that only `cfg(test)` compiles, and any file that only
test-gated module references reach.
An include whose reachability is shared or uncertain SHALL count as shipped.

#### Scenario: A compile-time include is omitted from the Nix source

- **WHEN** an external Rust include path is not covered by a root in
  `nix/source.nix`
- **THEN** `just test-nix-metadata` fails and names the Rust source and missing
  path

#### Scenario: A test-only file is listed as a package root

- **WHEN** only `#[cfg(test)]` code includes a path listed in `roots`
- **THEN** `just test-nix-metadata` fails and says to move it to `testRoots`

### Requirement: Render chokepoints are enforced

Color and glyph literals SHALL appear only in the chokepoint modules (`wire.rs`, `caps.rs`, `theme*`, `glyphs`, the ratatui bridge) or in files pinned by `test/color-literal-ratchet.txt` / `test/glyph-literal-ratchet.txt`.

#### Scenario: A draw site bypasses caps

- **WHEN** a new chrome file constructs a `Color::Rgb` literal
- **THEN** the color-literal ratchet fails

### Requirement: Vendor CLIs are isolated behind their seam

`thegn_core::github::` calls and `Command::new("gh")` SHALL appear only in the forge implementation files or in files pinned by `test/forge-leak-ratchet.txt`.

#### Scenario: A new module shells out to gh

- **WHEN** a file outside the forge impl adds `Command::new("gh")`
- **THEN** `just lint` fails

### Requirement: Ignored results are deliberate

The workspace SHALL enable `clippy::let_underscore_future` (deny) — a dropped future never ran — and a file-level ratchet SHALL track every file containing `let _ =` / `.ok();`, which leaves the list only when each ignore is annotated `best-effort` or handled. (`let_underscore_must_use` is deliberately not enabled: `Result` is `#[must_use]`, so it would reject the sanctioned best-effort idiom itself.)

#### Scenario: A future is dropped

- **WHEN** a `let _ = some_async_fn();` is written
- **THEN** clippy fails the build

### Requirement: Doctest compilation is guarded when it is excluded from `ci`

The `test-doc` recipe SHALL remain available to the CI `doc` job, but SHALL
remain outside the `ci` recipe to avoid another full-workspace compile there.
The source-only ratchets SHALL run `test/doctest-fence-guard.py`, which scans
Rust line doc comments under `crates/` and fails for fences rustdoc may compile.
Fences tagged `text`, `ignore`, `sh`, `bash`, `toml`, `json`, `no_run`, or
`compile_fail` are permitted. Markdown blockquote and list containers SHALL
not hide a fence, and ordinary Rust comments, block comments, and string
literals SHALL not be treated as doc comments.

#### Scenario: A compiled doctest fence is added

- **WHEN** a runnable fence is added to a Rust line doc comment, including
  inside a Markdown blockquote or list item
- **THEN** `just ratchets` fails and directs the author to tag the fence or
  restore `test-doc` to `ci`

#### Scenario: A permitted rustdoc mode is used

- **WHEN** a doc fence is tagged `no_run` or `compile_fail`
- **THEN** the doctest fence guard permits it

#### Scenario: Rust source text resembles a doc comment

- **WHEN** fence-like text appears in an ordinary comment or multiline string
- **THEN** the doctest fence guard ignores it

### Requirement: Agent sessions are steered off full-workspace gates while iterating

The repository's AI-harness configuration SHALL register a `PreToolUse`
command guard (`test/heavy-guard.sh`, wired in `.claude/settings.json`) that
refuses the full-workspace invocations it recognizes: the direct heavy `just`
recipes (`test`, `test-doc`, `ci`, `ci-local`, `coverage`, `coverage-html`,
`lint`, `bench`, `bench-micro`, `e2e`, `doc-check`), `cargo llvm-cov`, and
workspace-wide cargo build/check/clippy/test/nextest runs. The guard also
recognizes these forms after the command boundaries implemented by the script,
including `--command`, `exec`, `time`, `nice`, and the supported shell `-c`
runner forms. A refusal SHALL name the scoped alternatives
(`just quick <crate>`, `cargo nextest run -p <crate> <substring>`,
`cargo check -p <crate>`). This is a harness gate, not a `just lint`/`just
test` gate: it steers iteration; the git pre-push hook remains the correctness
gate and runs outside it.

The guard MUST pass a command through unchanged when `THEGN_ALLOW_HEAVY=1`
appears on it, MUST fail open when it cannot parse its input or its
dependencies are missing, and MUST NOT fire on gate names that appear only
inside quoted strings or heredoc bodies. Actual supported shell `-c` runner
invocations remain recognized even though their command text is quoted.

#### Scenario: An iterating agent is redirected

- **WHEN** an agent session runs `nix develop --command just test` mid-iteration
- **THEN** the call is blocked and the refusal names `just quick <crate>` and
  scoped `cargo nextest` as the alternatives

#### Scenario: The deliberate pre-push run passes

- **WHEN** an agent runs `THEGN_ALLOW_HEAVY=1 just test`
- **THEN** the command runs unguarded

#### Scenario: Naming a gate is not running it

- **WHEN** an agent runs `git commit -m "run just ci before pushing"` or
  `grep -r "just test" docs/`
- **THEN** the guard does not block the command

### Requirement: Pre-push workspace checks are announced before execution

The generated pre-push hook path SHALL expose a notice before starting local
workspace checks, including the full test suite, so a push does not appear idle
while those checks run. If a push targets a non-protected remote, the hook path
MAY skip those checks instead.

#### Scenario: A push announces its local checks

- **WHEN** a push starts the generated pre-push hooks for a protected remote
- **THEN** the user can see that workspace clippy, tests, and smoke checks are
  running locally before the first check starts
