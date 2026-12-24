# Project the client-relevant configuration

## Why

THE-3998 (SR-32): the `config` view topic carried key bindings only. The
graphical and browser clients never learned the daemon's `[theme]` or its
presentation settings, so a person had to configure the theme twice.

## What Changes

- `ConfigView` gains `theme`, `ui`, `layout` and `generation`. The topic name
  and the key binding fields stay as they are.
- `theme` is the palette the terminal UI draws with, as `R;G;B` tokens.
- `ui` groups the existing settings a client may follow: input, toast, palette,
  density and motion.
- `layout` is a placeholder for SR-56 and carries only its version, 0.
- The graphical client follows the daemon's theme live unless its seat chose one.

## Not covered

The graphical client does not act on `ui` yet. Its own settings are plain
switches that cannot tell "off" from "not set", so there is no safe precedence
rule. OSC 52 consent is never taken from the daemon.
