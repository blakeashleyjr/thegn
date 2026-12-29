# The release channel follows the installed instance

Linear: THE-4039

## Why

`THEGN_CHANNEL` was the first source of the release channel. A value inherited
from a dev pane or a lane script therefore turned on dev features in a stable
binary running on stable data.

## What Changes

- An installed instance (the stable or dev state root of `instance-layout.txt`)
  runs in its own channel: stable on stable, dev on dev.
- A root `channel` key in the instance's own `config.toml` opts it into the
  other channel.
- A `THEGN_CHANNEL` that disagrees with the instance is ignored with a logged
  warning and a `thegn doctor` note.
- The instance reads only its own `config.toml`, and a dev-feature build on the
  stable roots still runs stable unless that file opts in.
- Any other state root keeps the `THEGN_CHANNEL` override.
- "How to enable" messages name the config key where the variable is ignored.

## Pending external delivery

The operator side of THE-4039 is still open: lane units (`nl-*`, `codelane.sh`)
call `thegn --instance <x>`, `stg.sh` is retired, and the retirement is recorded
in SCRIPT-AUDIT.md and the Dogfood project. None of those files is tracked in
this repository, so the issue stays open until that work is delivered.

## Non-goals

- Recognising installed instances on Windows, where the state root does not
  follow the layout file.
