# Honour client query modes and narrow home renderer binds

## Why

The HUNT-host-161 bug hunt found three host defects (THE-3517):

- A kitty graphics probe sent with `q=2` (suppress error replies) still got an
  `ENOTSUPPORTED` error reply written into the PTY, where it surfaced as stray
  input such as text in a shell prompt.
- The cursor position report (`CSI 6 n`) ignored DECOM origin mode, so a
  full-screen app using DECSTBM plus DECOM was told an absolute row and
  misplaced its cursor.
- A PDF renderer installed under HOME (for example `~/.local/bin/pdftoppm`)
  made the bwrap sandbox read-only bind its whole install prefix
  (`~/.local`), exposing `~/.local/share` (keyrings, app data) to a renderer a
  hostile PDF might exploit.

## Scope

- The pane query responder skips the kitty probe error reply when the
  control keys carry `q=2` or higher.
- The responder mirrors DECOM and the DECSTBM region top (the emulator keeps
  its region private) and reports CPR rows relative to the region top while
  DECOM is set, following the emulator's own reset rules (RIS, either kind of
  resize, DECCOLM, invalid regions ignored).
- The renderer sandbox binds only the binary's own directory plus the
  prefix's `lib`, `lib64` and `share/poppler` directories that exist and
  resolve within those intended subtrees.
