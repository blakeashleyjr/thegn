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
- Any other state root, and a dev-channel build on the stable roots, keep the
  `THEGN_CHANNEL` override.
- "How to enable" messages name the config key where the variable is ignored.

## Non-goals

- Operator-side lane units and the `stg.sh` wrapper, which live outside this
  repository.
- Recognising installed instances on Windows, where the state root does not
  follow the layout file.
