# Local termwiz 0.23.3 patch (THE-618)

Source: crates.io termwiz 0.23.3, upstream repository
https://github.com/wezterm/wezterm, copied from the existing Cargo registry cache.
Published package SHA-256:
`4676b37242ccbd1aabf56edb093a4827dc49086c0ffd764a5705899e0f35f8f7`.
The upstream MIT license is retained in `LICENSE.md`.

`src/terminal/unix.rs` and `src/terminal/windows.rs` production code differ for
destructor cleanup: individual I/O/mode errors are ignored while restoration and
signal cleanup continue. `src/terminal/unix_drop_tests.rs` adds real PTY tests;
the Unix module includes it only in test builds. This fixes the observed Unix
`write.flush().unwrap()` EIO panic and the equivalent unchecked Windows
destructor operations. Windows runtime behavior requires Windows CI; Linux PTY
evidence is not a Windows compatibility claim. Other local production edits are
listed in the changelog below.

`Cargo.toml` additionally carries a `[lints.rust]` table allowing
`mismatched_lifetime_syntaxes`. Cargo applies `--cap-lints allow` to registry
and git dependencies but not to path dependencies, so vendoring this crate at
`vendor/termwiz` makes rustc lint upstream's sources as if they were
first-party. That lint became warn-by-default after 0.23.3 was published and
fires 13 times, all on `Foo` versus `Foo<'_>` in return position — no behavior
is involved. The allow is at the manifest so every `.rs` file stays
byte-identical to the published package; applying the compiler's `cargo fix`
suggestion would edit 13 source sites instead. Drop the table if a later
upstream release fixes the signatures.

THE-2753b and THE-3702: `src/input.rs` gains an opt-in partial CSI hold. The Unix
terminal keeps an ambiguous ESC/CSI introducer for 40 ms, holds a structurally valid
split SGR mouse report through a five-second safety cap, and discards it if still
incomplete at that cap. A late poll reads ready tty bytes before resolving an expired
ambiguous introducer. A lone ESC is held for the short disambiguation deadline so a
following `[` can complete the report; a standalone ESC is then emitted. Default
parser behaviour is unchanged. The normal `thegn-host` test target now exercises the
production Unix polling path with a PTY across a 100 ms gap; vendored parser unit tests
cover lone ESC, safety-cap discard, and split reads.

THE-2753c: the hold also applies when `maybe_more` is true. `unix.rs` reads 64 bytes
at a time and passes `maybe_more = n == 64`, so during a trackpad wheel burst every
full read ended mid-report and the keymap (which has no `ESC [ <` node) resolved the
cut as Alt+`[` plus the body as typed text. Tests:
`held_partial_csi_waits_across_a_full_read`,
`wheel_burst_split_at_the_read_boundary_stays_mouse_input`.

Upstream source, examples, benches, README, changelog and license are otherwise
unchanged, and the manifest differs only by that table. Cargo registry
bookkeeping, the package's independent lockfile, original unnormalized manifest
and release tooling are omitted.

## Ownership decision (THE-681)

**Decision:** keep termwiz vendored. thegn owns this copy deliberately.

Upstream evidence (checked 2026-11-16): the wezterm git repository has termwiz
commits through 2026-09-12 (ClearLine, winapi to windows-sys, and a
`mismatched_lifetime_syntaxes` fix on 2026-09-06), while crates.io is still at
0.23.3 (2025-03-20). Upstream is active but unpublished.

Exit/upgrade condition (replaces "remove when upstream fixes"):

- Re-evaluate at the first crates.io termwiz release after 0.23.3.
- Then diff upstream's destructor cleanup against this patch, and drop the
  `[lints.rust]` table if the lint fix is included.
- If a termwiz bug needs a fix beyond the destructor patch before then, fork
  properly: add a changelog section to this file listing each patch with its
  THE issue and test.

Do not replace the patch with `catch_unwind` or intentionally leaked terminal
handles in application code.

Alternatives considered:

- **alacritty_terminal** is a different layer (an emulator grid, versus
  termwiz's outer-terminal Surface/input), so it is not a drop-in replacement
  for termwiz's roles.
- **portable-pty** is explicitly deferred. Its surface is about 8 files
  (`pane_pty.rs`, `pane.rs`, `daemon/session.rs`, `platform/*`) and it has no
  local patch. Re-evaluate it together with termwiz.

## Changelog

- THE-2689: `src/input.rs` bracketed-paste end handling advanced the read buffer by
  the length of the lossily decoded string rather than the raw byte count. A paste
  containing invalid UTF-8 (each bad byte becomes a 3-byte U+FFFD) consumed bytes
  past the end marker, dropping or corrupting following input (and could underflow
  the buffer length). It now advances by the raw index. Tests:
  `bracketed_paste_with_invalid_utf8_keeps_following_input`,
  `bracketed_paste_markers_split_across_reads`.
- THE-3702: `src/input.rs` retains opted-in structurally valid SGR mouse prefixes,
  including lone ESC, through split reads; `src/terminal/unix.rs` uses a short
  ambiguity deadline and a five-second discard cap. The host's normal PTY test
  exercises production polling. Parser tests cover split boundaries, standalone
  Escape expiry, and cap discard.
- THE-4084: `src/input.rs` `decode_mouse_record` (Windows only) used `buttons`
  after moving it into `last_mouse_buttons`, so the crate did not compile for
  Windows. It now clones the value. Test: the windows-gnu typecheck in
  `just check-host-cross`.
