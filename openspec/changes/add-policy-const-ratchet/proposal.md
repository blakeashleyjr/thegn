# Ratchet hardcoded timing and limit constants

Hundreds of named `const X: Duration` and limit-named integer constants sit in
render, daemon, GUI and control code with no gate, so new ones land without
anyone deciding whether they should be configurable. The colour, glyph and
text literal ratchets do not cover timing or limits.

## Scope

- Add a per-file count mode to `test/ratchet.sh` (`--count`), with an exempt
  tag regex, and use it for a `policy-const` ratchet over
  `crates/thegn-host/src`, `gui/thegn-gui/src` and
  `crates/thegn-svc/src/control`, outside tests. Seed
  `test/policy-const-ratchet.txt` from the current tree.
- A const is exempt when it carries `// policy: <config key>`,
  `// mechanism: <why>` or `// floor: <why>` on its line or in the comment
  block directly above it.
- `just ratchet-update` lowers counts and refuses to raise one.
- Generate the list of `// floor:` constants into
  `docs/help/configuration.md` (`test/policy-floors.sh`) and drift-check it in
  `just ratchets`.

Source: Linear THE-3963.
